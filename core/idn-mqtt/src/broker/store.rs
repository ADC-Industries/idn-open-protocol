//! What the broker keeps on disk: clients' sessions, messages queued for them, retained messages.

use super::*;

impl Broker {
    /// Saves `client`'s session as the broker holds it now, or forgets it (with its
    /// queue) when none is held or it ends with the connection; `forget` first drops what
    /// was kept (a clean start). The record is copied inside the write transaction:
    /// writes go one at a time, so the copy saved last is the newest. A failure is logged,
    /// once an outage.
    pub(super) fn save_session(&self, client: &str, forget: bool) -> io::Result<()> {
        let saved = self.db_write(|w| {
            let from = queue_key(client, 0);
            let to = queue_key(client, u64::MAX);
            let forget =
                forget || matches!(self.0.state.lock_ok().sessions.get(client), Some(s) if s.fresh);
            if forget {
                w.remove(SESSIONS, client)?;
                w.remove_range(QUEUE, from.as_slice()..=to.as_slice())?;
            }
            let rec = match self.0.state.lock_ok().sessions.get(client) {
                Some(s) if s.expiry_s > 0 => Some(serde_json::to_vec(s).map_err(err)?),
                _ => None,
            };
            match rec {
                Some(rec) => w.insert(SESSIONS, client, rec.as_slice()),
                None if forget => Ok(()),
                None => {
                    w.remove(SESSIONS, client)?;
                    w.remove_range(QUEUE, from.as_slice()..=to.as_slice())?;
                    Ok(())
                }
            }
        });
        let failed = saved.is_err();
        if !failed && let Some(s) = self.0.state.lock_ok().sessions.get_mut(client) {
            s.fresh = false;
        }
        let was = self
            .0
            .sessions_unsaved
            .swap(failed, std::sync::atomic::Ordering::Relaxed);
        match &saved {
            Err(e) if !was => idn_open_protocol::log::log(&format!(
                "mqtt: the sessions can't be saved ({client:?}: {e}); a subscription to keep \
                 is refused until they can"
            )),
            Ok(()) if was => idn_open_protocol::log::log("mqtt: the sessions are saved again"),
            _ => {}
        }
        saved
    }

    /// Publishes `msg` as [`Broker::publish`]; when nothing takes it (no persistent
    /// session stores it, no connected client gets it, and it isn't retained), keeps it
    /// to go when a session subscribes ([`Broker::release_held`]): a Node's `to/` message
    /// for a device that hasn't subscribed yet (idn-site-manager.md §SM.6.4). One whose
    /// topic has messages held already is held behind them, in order. Whether it was held.
    pub fn publish_or_hold(&self, msg: &Msg) -> io::Result<bool> {
        msg.check_length()?;
        let mut g = self.0.held.lock_ok();
        let held = self.held_state(&mut g)?;
        if msg.retain || !held.topics.contains_key(&msg.topic) {
            let (stored, sent) = self.route(msg, None, Take::Whole)?;
            if stored + sent > 0 || msg.retain {
                return Ok(false);
            }
        }
        let mut v = now_ms().to_be_bytes().to_vec();
        v.extend_from_slice(&msg.encode());
        let (count0, bytes0) = (held.count, held.bytes);
        let (dropped, count, bytes) = self.db_write(|w| {
            let next = w.last(HELD)?.map_or(1, |(k, _)| k + 1);
            w.insert(HELD, &next, v.as_slice())?;
            let (mut count, mut bytes) = (count0 + 1, bytes0 + v.len() as u64);
            // The oldest go past the most kept, in messages or in bytes, by the rows
            // there are (not their numbers); the one just held stays.
            let mut dropped = Vec::new();
            while count > 1 && (count > MAX_HELD || bytes > MAX_HELD_BYTES) {
                let Some((_, old)) = w.pop_first(HELD)? else {
                    break;
                };
                count -= 1;
                bytes = bytes.saturating_sub(old.len() as u64);
                if let Some(m) = old.get(8..).and_then(Msg::decode) {
                    dropped.push(m.topic);
                }
            }
            Ok((dropped, count, bytes))
        })?;
        held.count = count;
        held.bytes = bytes;
        *held.topics.entry(msg.topic.clone()).or_default() += 1;
        for t in dropped {
            forget_topic(&mut held.topics, &t);
        }
        Ok(true)
    }

    /// Publishes the held messages again, in the order they were held (a session
    /// subscribed); those taken now (stored or delivered), and those held longer than
    /// `max_age_ms`, are forgotten. A topic's later ones wait while an earlier one isn't
    /// taken. Read a part at a time ([`RELEASE_ROWS`]); those that went are forgotten
    /// even when a later publish fails (never sent twice). How many went.
    pub fn release_held(&self, max_age_ms: Option<i64>) -> io::Result<usize> {
        let mut g = self.0.held.lock_ok();
        let held = self.held_state(&mut g)?;
        if held.topics.is_empty() {
            return Ok(0);
        }
        let now = now_ms();
        let mut went = 0;
        let mut waiting: HashSet<String> = HashSet::new();
        let mut from = 0u64;
        loop {
            let mut rows: Vec<(u64, Vec<u8>)> = Vec::new();
            let mut size = 0usize;
            self.db_read(|r| {
                r.scan(HELD, from.., false, |k, v| {
                    size += v.len();
                    rows.push((k, v));
                    Ok(rows.len() < RELEASE_ROWS && size < RELEASE_BYTES)
                })
            })?;
            let Some(&(last, _)) = rows.last() else {
                break;
            };
            // (key, topic when readable, bytes) of those to forget.
            let mut gone: Vec<(u64, Option<String>, usize)> = Vec::new();
            let mut failed: io::Result<()> = Ok(());
            for (k, v) in rows {
                let at = v
                    .get(..8)
                    .and_then(|b| b.try_into().ok())
                    .map(i64::from_be_bytes);
                let m = v.get(8..).and_then(Msg::decode);
                let (Some(at), Some(m)) = (at, m) else {
                    gone.push((k, None, v.len()));
                    continue;
                };
                if max_age_ms.is_some_and(|a| now - at > a) {
                    gone.push((k, Some(m.topic), v.len()));
                    continue;
                }
                if waiting.contains(&m.topic) {
                    continue;
                }
                match self.route(&m, None, Take::Whole) {
                    Ok((stored, sent)) if stored + sent > 0 => {
                        gone.push((k, Some(m.topic), v.len()));
                        went += 1;
                    }
                    Ok(_) => {
                        waiting.insert(m.topic);
                    }
                    Err(e) => {
                        failed = Err(e);
                        break;
                    }
                }
            }
            // Those that went forgotten before a failure is returned.
            let forgot = self.forget_held(held, &gone);
            failed?;
            forgot?;
            if last == u64::MAX {
                break;
            }
            from = last + 1;
        }
        if held.topics.values().sum::<usize>() == 0 {
            held.topics.clear();
        }
        Ok(went)
    }

    /// The held messages `gone` (key, topic, bytes) removed from the store and from
    /// `held`.
    fn forget_held(
        &self,
        held: &mut Held,
        gone: &[(u64, Option<String>, usize)],
    ) -> io::Result<()> {
        if gone.is_empty() {
            return Ok(());
        }
        self.db_write(|w| {
            for (k, _, _) in gone {
                w.remove(HELD, k)?;
            }
            Ok(())
        })?;
        for (_, t, n) in gone {
            held.count = held.count.saturating_sub(1);
            held.bytes = held.bytes.saturating_sub(*n as u64);
            if let Some(t) = t {
                forget_topic(&mut held.topics, t);
            }
        }
        Ok(())
    }

    /// What is held, read from the store the first time.
    fn held_state<'a>(&self, g: &'a mut Option<Held>) -> io::Result<&'a mut Held> {
        if g.is_none() {
            let mut h = Held::default();
            self.db_read(|r| {
                r.scan(HELD, .., false, |_, v| {
                    h.count += 1;
                    h.bytes += v.len() as u64;
                    if let Some(m) = v.get(8..).and_then(Msg::decode) {
                        *h.topics.entry(m.topic).or_default() += 1;
                    }
                    Ok(true)
                })
            })?;
            *g = Some(h);
        }
        Ok(g.as_mut().expect("just read"))
    }

    /// How many messages are held for want of a subscriber.
    pub fn held(&self) -> usize {
        self.db_read(|r| r.len(HELD)).map_or(0, |n| n as usize)
    }

    pub(super) fn expire(&self) -> io::Result<()> {
        // (Sessions that can't be forgotten don't keep the retained ones, nor these them.)
        let retained = self.expire_retained();
        self.clock_put_right();
        let now = now_ms();
        let expired = |st: &State, c: &str| {
            !st.live.contains_key(c)
                && st
                    .sessions
                    .get(c)
                    .and_then(|s| s.gone_ms.map(|g| now - g > s.expiry_s as i64 * 1000))
                    .unwrap_or(false)
        };
        let gone: Vec<String> = {
            let st = self.0.state.lock_ok();
            st.sessions
                .keys()
                .filter(|c| expired(&st, c.as_str()))
                .cloned()
                .collect()
        };
        for c in gone {
            // Looked at again under the lock: a client that came back since the list was
            // made has been told its session is there, and keeps it.
            {
                let mut st = self.0.state.lock_ok();
                if !expired(&st, c.as_str()) {
                    continue;
                }
                st.sessions.remove(&c);
            }
            self.save_session(&c, false)?;
        }
        retained
    }

    /// Up to `n` stored messages for `client` after `after`: (sequence, message).
    pub(super) fn queued(&self, client: &str, after: u64, n: usize) -> io::Result<Vec<(u64, Msg)>> {
        let from = queue_key(client, after + 1);
        let to = queue_key(client, u64::MAX);
        let mut out = Vec::new();
        self.db_read(|r| {
            r.scan(QUEUE, from.as_slice()..=to.as_slice(), false, |k, v| {
                let seq = seq_of(&k);
                if let Some(m) = Msg::decode(&v) {
                    out.push((seq, m));
                }
                Ok(out.len() < n)
            })
        })?;
        Ok(out)
    }

    /// Takes the messages `seqs` out of `client`'s stored queue, in one write: done with by
    /// its connection `conn`. Nothing when that connection was taken over: a clean start's
    /// new session counts from 1 again, and its messages aren't this one's.
    pub(super) fn unqueue(&self, client: &str, conn: u64, seqs: &[u64]) -> io::Result<()> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.db_write(|w| {
            let mine = {
                let st = self.0.state.lock_ok();
                st.live.get(client).is_some_and(|l| l.conn == conn)
            };
            if mine {
                for seq in seqs {
                    w.remove(QUEUE, queue_key(client, *seq).as_slice())?;
                }
            }
            Ok(())
        })
    }

    /// Retained messages matching `filter` (a machine's latest values for the web UI).
    /// None when they can't be read (said in the log).
    pub fn retained_matching(&self, filter: &str) -> Vec<Msg> {
        let read = self.retained(filter, usize::MAX);
        self.say_unread(read.as_ref().err());
        read.unwrap_or_default()
    }

    /// The retained messages that can't be read said, once an outage.
    fn say_unread(&self, e: Option<&io::Error>) {
        const READING: &str = "reading retained messages";
        let troubles = &self.0.troubles;
        match e {
            Some(e) if troubles.is_new(READING, &e.to_string()) => idn_open_protocol::log::log(
                &format!("mqtt: the retained messages can't be read: {e}"),
            ),
            None if troubles.over(READING) => {
                idn_open_protocol::log::log("mqtt: the retained messages are read again");
            }
            _ => {}
        }
    }

    /// Retained messages whose topics start with one of `prefixes`, each a key range of
    /// the table, all in one read (a few machines' values, not the whole site's).
    pub fn retained_under(&self, prefixes: &[String]) -> Vec<Msg> {
        let mut out = Vec::new();
        let read = self.db_read(|r| {
            for p in prefixes {
                // (Every topic starting with `p` sorts before `p` + U+10FFFF.)
                let end = format!("{p}\u{10FFFF}");
                r.scan(RETAINED, p.as_str()..end.as_str(), false, |k, v| {
                    if k.starts_with(p.as_str())
                        && let Some(m) = Msg::decode(&v)
                        && !m.expired()
                    {
                        out.push(m);
                    }
                    Ok(true)
                })?;
            }
            Ok(())
        });
        self.say_unread(read.as_ref().err());
        out
    }

    /// Retained messages matching `filter`, read no further than the one that takes them
    /// past `max` ([`Msg::cost`]): a subscriber's limit is checked on what is read, not
    /// after the whole retained store was in memory. One the store hasn't taken yet stands
    /// for its topic's.
    pub(super) fn retained(&self, filter: &str, max: usize) -> io::Result<Vec<Msg>> {
        let mut out = self.0.unstored.lock_ok().matching(filter);
        let newer: HashSet<String> = out.iter().map(|m| m.topic.clone()).collect();
        out.retain(|m| !m.payload.is_empty() && !m.expired());
        let mut cost = out.iter().map(Msg::cost).sum::<usize>();
        self.db_read(|r| {
            r.scan(RETAINED, .., false, |k, v| {
                if mb::matches(&k, filter)
                    && !newer.contains(&k)
                    && let Some(m) = Msg::decode(&v)
                    && !m.expired()
                {
                    cost = cost.saturating_add(m.cost());
                    out.push(m);
                }
                Ok(cost <= max)
            })
        })?;
        Ok(out)
    }

    /// A clock put right since the last look (a machine without a clock battery starts in
    /// the past) isn't time gone by: the sessions left since are gone from now on, not
    /// for years.
    fn clock_put_right(&self) {
        let mut clock = self.0.clock.lock_ok();
        let ahead = clock.ahead();
        if ahead < CLOCK_JUMP_MS {
            return;
        }
        idn_open_protocol::log::log(&format!(
            "mqtt: the clock went {} days ahead at once: the sessions' ages count from now",
            ahead / CLOCK_JUMP_MS
        ));
        for s in self.0.state.lock_ok().sessions.values_mut() {
            if let Some(gone) = s.gone_ms.as_mut().filter(|g| **g >= clock.since) {
                *gone = now_ms();
            }
        }
        *clock = Clock::now();
    }
}

/// How far ahead the clock must go at once to count as put right: a day.
const CLOCK_JUMP_MS: i64 = 24 * 3600 * 1000;

/// The clock as last looked at: the time that has gone by since tells a clock put right.
pub(super) struct Clock {
    /// What it said when this began: times from then on were taken from it.
    since: i64,
    last: (std::time::Instant, i64),
}

impl Clock {
    pub(super) fn now() -> Clock {
        let now = now_ms();
        Clock {
            since: now,
            last: (std::time::Instant::now(), now),
        }
    }

    /// How much further it went since the last look than time did (ms; below 0: it went
    /// back).
    fn ahead(&mut self) -> i64 {
        let was = std::mem::replace(&mut self.last, (std::time::Instant::now(), now_ms()));
        let went = self.last.0.duration_since(was.0).as_millis() as i64;
        self.last.1 - was.1 - went
    }

    /// As if it had been looked at first when it said `at`.
    #[cfg(test)]
    pub(super) fn from(at: i64) -> Clock {
        Clock {
            since: at,
            last: (std::time::Instant::now(), at),
        }
    }
}

/// One held message of `topic` gone.
fn forget_topic(topics: &mut HashMap<String, usize>, topic: &str) {
    if let Some(n) = topics.get_mut(topic) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            topics.remove(topic);
        }
    }
}
