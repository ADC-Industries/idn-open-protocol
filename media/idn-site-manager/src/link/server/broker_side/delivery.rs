//! The inbox handed to the broker, in order: a batch at a time, what waits for a session to
//! take it (and when it is read again), and what is let go of.

use super::*;
use idn_common::code::Code;

impl SiteManager {
    /// Hands the inbox to the broker, in order. A message (or file) no persistent
    /// session took stays (the site's hold, 7 days unless set; 0: until taken) and goes to
    /// the first that subscribes; values are retained, so they go at once.
    pub(in crate::link::server) async fn deliver(self) {
        let mut ev = self.events();
        let mut cursor = 0u64;
        // Items at or below this were published to everyone once already.
        let mut published_upto = 0u64;
        // Items at or below this are published again in the reading under way, to the
        // persistent sessions: set when a session subscribed (one that may take what is
        // held), cleared once that reading is through. Only then is a held item published
        // again: a fallback reading lets go of the items past the hold and publishes
        // nothing again.
        let mut again_upto = 0u64;
        // The held items are read again from the start when a session subscribes; and, as
        // a fallback, every [`RESCAN_EVERY`] while a persistent session exists, else every
        // [`RESCAN_IDLE`] (items past the hold let go). The fallback's deadline is kept
        // across passes, so traffic doesn't push it back.
        let mut fallback = Fallback::new(std::time::Instant::now());
        // The store or the broker's didn't work at the last pass, and it was said.
        let mut unread = false;
        // The item the broker's store didn't take, until it does.
        let mut stuck: Option<Stuck> = None;
        // Items handed over whose going from the inbox couldn't be written yet: nothing else
        // is handed over until it is.
        let mut owed: Vec<u64> = Vec::new();
        loop {
            // A session that subscribed while every pass found new items: its reading
            // starts now, not once the inbox runs dry.
            let subscribed = tokio::select! {
                biased;
                _ = self.0.rescan.notified() => true,
                _ = std::future::ready(()) => false,
            };
            if subscribed {
                cursor = 0;
                again_upto = published_upto;
                // (The new session has none of that item's messages.)
                stuck = None;
                fallback.read_all(std::time::Instant::now());
            }
            if !owed.is_empty() {
                let (me, done) = (self.clone(), owed.clone());
                match tokio::task::spawn_blocking(move || me.inbox_done_all(&done)).await {
                    Ok(Ok(())) => owed.clear(),
                    Ok(Err(e)) => {
                        self.delivery_waits(&mut unread, &e);
                        tokio::time::sleep(READ_AGAIN_AFTER).await;
                        continue;
                    }
                    Err(e) => {
                        self.log(&format!("site manager: inbox delivery: {e}"));
                        return;
                    }
                }
            }
            if fallback.due(std::time::Instant::now()) {
                // Reached here too, not only while waiting, so a site that never runs
                // out of new items still lets go of the held ones past the hold.
                if self.fallback_fires(&mut fallback) {
                    cursor = 0;
                }
            }
            let me = self.clone();
            let read = tokio::task::spawn_blocking(move || me.inbox(cursor, 256)).await;
            let batch = match read {
                Ok(Ok(batch)) => batch,
                // (Not an empty inbox: read again soon, from the same place.)
                Ok(Err(e)) => {
                    self.delivery_waits(&mut unread, &e);
                    tokio::time::sleep(READ_AGAIN_AFTER).await;
                    continue;
                }
                Err(_) => Vec::new(),
            };
            if batch.is_empty() {
                unread = false;
                // Every held item read: the reading for a subscription is through.
                again_upto = 0;
                let deadline = tokio::time::Instant::from_std(fallback.next);
                tokio::select! {
                    _ = ev.recv() => {}
                    _ = self.0.rescan.notified() => {
                        cursor = 0;
                        again_upto = published_upto;
                        stuck = None;
                        fallback.read_all(std::time::Instant::now());
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        if self.fallback_fires(&mut fallback) {
                            cursor = 0;
                        }
                    }
                }
                continue;
            }
            // The batch handed over off the runtime's threads: its reads, the broker's
            // commits for what persistent sessions keep, and the one commit of those done
            let me = self.clone();
            let before = stuck.take();
            let handed = tokio::task::spawn_blocking(move || {
                let ways = Ways {
                    find: &|fp| me.find_machine(fp),
                    publish: &|msg, again| match again {
                        true => me.0.broker.publish_persistent(msg),
                        // (Whole or not at all: it is tried again. `Broker::publish` gives
                        // one that isn't stored to the connected clients all the same and
                        // stores a value later by itself: each try came to them, and the
                        // value a second time to the kept sessions.)
                        false => me.0.broker.publish_together(std::slice::from_ref(msg)),
                    },
                    publish_together: &|msgs| me.0.broker.publish_together(msgs),
                    done: &|seqs| me.inbox_done_all(seqs),
                };
                me.deliver_batch(batch, cursor, published_upto, again_upto, before, &ways)
            })
            .await;
            match handed {
                Ok(h) => {
                    cursor = h.cursor;
                    published_upto = h.published_upto;
                    stuck = h.stuck;
                    owed = h.owed;
                    match h.stopped {
                        None => unread = false,
                        Some(e) => {
                            self.delivery_waits(&mut unread, &e);
                            tokio::time::sleep(READ_AGAIN_AFTER).await;
                        }
                    }
                }
                Err(e) => {
                    // (As a panic here in the task itself would: delivery ends.)
                    self.log(&format!("site manager: inbox delivery: {e}"));
                    return;
                }
            }
        }
    }

    /// The inbox's delivery waits for the store or the broker's, one of which doesn't work
    /// (`e`): said once until it goes on (`said`).
    fn delivery_waits(&self, said: &mut bool, e: &io::Error) {
        if !std::mem::replace(said, true) {
            self.log(&format!(
                "site manager: inbox delivery waits: the store or the MQTT broker's \
                 doesn't work: {e}"
            ));
        }
    }

    /// One batch of the inbox ([`deliver`](Self::deliver)'s) handed to the broker, in
    /// order: each item published unless it was already and no session subscribed since
    /// ([`publish_now`]); those delivered, past the hold, or whose machine is gone marked
    /// done together in one commit after the batch (one that fails gives them back as
    /// `owed`). Each machine's record comes from `ways.find`: one that can't be read now ends
    /// the batch before that item (it and those after it are read again), a damaged one
    /// leaves its item in the inbox, as one held, and the others go on.
    ///
    /// An item the broker's store doesn't take ends the batch before it too (`stuck`), and is
    /// handed over from the message that failed at the next try. (Taken for one nobody
    /// listened to, a value was lost and a message stayed in the inbox until its hold was
    /// over.) An item of values is stored whole or not at all, in one write (each value was a
    /// write of its own), and tried again whole; after [`STUCK_TRIES`] tries, value by value.
    /// After [`STUCK_TRIES`] tries the items after it are tried: once one of them is
    /// taken it is that item alone, which is let go of (a value) or left in the inbox as one
    /// held, and said; until then it is the store, and that item is waited for.
    fn deliver_batch(
        &self,
        batch: Vec<(u64, String, i64, Item)>,
        mut cursor: u64,
        mut published_upto: u64,
        again_upto: u64,
        stuck: Option<Stuck>,
        ways: &Ways<'_>,
    ) -> HandedOver {
        let mut done = Vec::new();
        let mut stopped = None;
        let mut left_stuck = None;
        // The item passed over to see whether the next one is taken, with the places from
        // before it and why it wasn't taken.
        let mut passed: Option<(Stuck, u64, u64, io::Error)> = None;
        let hold = self.hold_days() as i64;
        let young = |at: i64| hold == 0 || wire::now_ms() - at < hold * 24 * 3600 * 1000;
        // Each machine's record read once a batch, not for each of its items;
        // one not found is looked for again at its next item, as before.
        let mut machines: HashMap<String, Machine> = HashMap::new();
        for (seq, fp, at, it) in batch {
            if !machines.contains_key(&fp) {
                match (ways.find)(&fp) {
                    Ok(Some(m)) => {
                        machines.insert(fp.clone(), m);
                    }
                    Ok(None) => {
                        cursor = seq;
                        done.push(seq);
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        cursor = seq;
                        if !young(at) {
                            done.push(seq);
                        }
                        self.say_not_delivered(seq, &e);
                        continue;
                    }
                    Err(e) => {
                        stopped = Some(e);
                        break;
                    }
                }
            }
            let m = &machines[&fp];
            let again = seq <= published_upto;
            // (Tried before: from the message that wasn't taken.)
            let mut now = match &stuck {
                Some(s) if s.seq == seq => *s,
                _ => Stuck::new(seq, at, it.op == wire::OP_VALUES),
            };
            let mut taken = false;
            let mut failed = None;
            // Longer than MQTT can carry (its topic or a property): it never goes, and isn't
            // kept for want of someone to take it.
            let mut never = false;
            if publish_now(seq, published_upto, again_upto) {
                let tags = self.inbox_tags(seq).unwrap_or_else(|| tags_text(&m.tags));
                let msgs = Self::to_mqtt(m, at, &it, &tags);
                // (Tried in vain for long: one by one, so that the others of the item are
                // kept when it is one value alone that isn't taken.)
                let together = now.values && !again && now.tries < STUCK_TRIES;
                let mut whole = Vec::new();
                for mut msg in msgs.into_iter().skip(now.sent) {
                    if let Some(what) = msg.too_long() {
                        let e = Code::TooLarge.io(format!("its {what} is too long for MQTT"));
                        self.say_not_delivered(seq, &e);
                        // (Tried again whole: passed over again then.)
                        now.sent += usize::from(!together);
                        never = true;
                        continue;
                    }
                    // (Past what is kept for the machine, or of one revoked since: to who
                    // is subscribed now, and not kept.)
                    if msg.retain && (m.revoked || !self.retained_fits(&fp, &m.topic, &msg)) {
                        msg.retain = false;
                    }
                    if together {
                        whole.push(msg);
                        continue;
                    }
                    match (ways.publish)(&msg, again) {
                        Ok(n) => {
                            now.stored += n;
                            now.sent += 1;
                            taken = true;
                        }
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    }
                }
                if !whole.is_empty() {
                    match (ways.publish_together)(&whole) {
                        Ok(n) => {
                            now.stored += n;
                            taken = true;
                        }
                        Err(e) => failed = Some(e),
                    }
                }
            }
            if let Some(e) = failed {
                now.tries += 1;
                if passed.is_none() && now.tries > STUCK_TRIES {
                    passed = Some((now, cursor, published_upto, e));
                    cursor = seq;
                    continue;
                }
                // (With one passed over already it is the store: back to that one, below.)
                if passed.is_none() {
                    left_stuck = Some(now);
                    stopped = Some(e);
                }
                break;
            }
            // The store takes others: the one passed over is given up on.
            if taken && let Some((s, _, _, e)) = passed.take() {
                self.say_not_delivered(s.seq, &e);
                if s.values || !young(s.at) {
                    done.push(s.seq);
                }
            }
            cursor = seq;
            published_upto = published_upto.max(seq);
            let keep = it.op != wire::OP_VALUES && now.stored == 0 && young(at) && !never;
            if !keep {
                done.push(seq);
            }
        }
        if let Some((s, from, upto, e)) = passed {
            (cursor, published_upto) = (from, upto);
            left_stuck = Some(s);
            stopped = Some(e);
        }
        let mut owed = Vec::new();
        if let Err(e) = (ways.done)(&done) {
            owed = done;
            stopped.get_or_insert(e);
        }
        HandedOver {
            cursor,
            published_upto,
            stopped,
            stuck: left_stuck,
            owed,
        }
    }

    /// An item of the inbox that can't be handed over while others are, and why: in the log,
    /// once a minute at most.
    fn say_not_delivered(&self, seq: u64, e: &io::Error) {
        static SAID: std::sync::Mutex<idn_open_protocol::log::Throttle> = std::sync::Mutex::new(
            idn_open_protocol::log::Throttle::new(Duration::from_secs(60)),
        );
        SAID.lock_ok().log(
            &named_line(
                self.0.cfg.log_name.as_deref(),
                &format!("site manager: inbox item {seq} not delivered: {e}"),
            ),
            "inbox items not delivered",
        );
    }

    /// Runs the due fallback: whether the held items are read again from the start now
    /// (the deadline moves on either way). Asking the broker is cheap: it reads no queue.
    fn fallback_fires(&self, fallback: &mut Fallback) -> bool {
        let persistent = self.0.broker.has_persistent_session();
        fallback.fire(std::time::Instant::now(), persistent)
    }
}

/// What a batch of the inbox handed over came to ([`SiteManager::deliver_batch`]).
struct HandedOver {
    /// The last sequence dealt with, and the newest published.
    cursor: u64,
    published_upto: u64,
    /// Why it ended before its last item, or its end couldn't be written: the store or the
    /// broker's doesn't work now.
    stopped: Option<io::Error>,
    /// The item the broker's store didn't take, to be tried again.
    stuck: Option<Stuck>,
    /// Handed over, but not taken out of the inbox yet: that commit failed.
    owed: Vec<u64>,
}

/// An item of the inbox the broker's store didn't take, and how far it got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stuck {
    seq: u64,
    /// When it arrived, and whether it is one of values (let go of when given up on).
    at: i64,
    values: bool,
    /// How many of its messages were taken, and by how many sessions.
    sent: usize,
    stored: usize,
    /// How often one wasn't.
    tries: u32,
}

impl Stuck {
    fn new(seq: u64, at: i64, values: bool) -> Stuck {
        Stuck {
            seq,
            at,
            values,
            sent: 0,
            stored: 0,
            tries: 0,
        }
    }
}

/// What a batch is handed over with ([`SiteManager::deliver_batch`]): the store and the
/// broker, or a test's own.
struct Ways<'a> {
    /// A machine's record.
    find: &'a dyn Fn(&str) -> io::Result<Option<Machine>>,
    /// A message published to everyone, or (`true`) to the persistent sessions again: how
    /// many of those keep it. An error: nobody got it, and it is not stored later.
    publish: &'a dyn Fn(&Msg, bool) -> io::Result<usize>,
    /// Messages published to everyone in one write: all of them, or none.
    publish_together: &'a dyn Fn(&[Msg]) -> io::Result<usize>,
    /// These items taken out of the inbox.
    done: &'a dyn Fn(&[u64]) -> io::Result<()>,
}

/// An item the broker's store didn't take this often (once a second) isn't waited for any
/// longer when others are taken.
const STUCK_TRIES: u32 = 30;

/// The held items' fallback reading while a persistent session exists (a session
/// subscribing reads them at once).
const RESCAN_EVERY: Duration = Duration::from_secs(300);
/// With no persistent session (nothing would take what is held), the fallback reading
/// only for letting go of items past the hold.
const RESCAN_IDLE: Duration = Duration::from_secs(3600);

/// Whether the fallback reads the held items again, [`RESCAN_EVERY`] after the last
/// fallback: with a persistent session, yes; with none, once [`RESCAN_IDLE`] passed since
/// the last reading.
fn fallback_rescan(persistent: bool, since_last: Duration) -> bool {
    persistent || since_last >= RESCAN_IDLE
}

/// Whether inbox item `seq` is published as it is read: not published yet (to everyone),
/// or published already (`published_upto`) and a session subscribed since, when
/// `again_upto` was the newest published (to the persistent sessions, again). A held item
/// a fallback reading comes to is only looked at for the hold.
fn publish_now(seq: u64, published_upto: u64, again_upto: u64) -> bool {
    seq > published_upto || seq <= again_upto
}

/// The inbox fallback's timing: when it next comes due and when the held items were last
/// read from the start. Kept outside the deliver loop, so new items arriving don't restart
/// the wait.
struct Fallback {
    next: std::time::Instant,
    read: std::time::Instant,
}

impl Fallback {
    fn new(now: std::time::Instant) -> Self {
        Self {
            next: now + RESCAN_EVERY,
            read: now,
        }
    }

    fn due(&self, now: std::time::Instant) -> bool {
        now >= self.next
    }

    /// The held items are read from the start now (a session subscribed, or the fallback).
    fn read_all(&mut self, now: std::time::Instant) {
        self.read = now;
        self.next = now + RESCAN_EVERY;
    }

    /// The fallback came due: whether to read from the start. The next one is
    /// [`RESCAN_EVERY`] on either way.
    fn fire(&mut self, now: std::time::Instant, persistent: bool) -> bool {
        if fallback_rescan(persistent, now.saturating_duration_since(self.read)) {
            self.read_all(now);
            true
        } else {
            self.next = now + RESCAN_EVERY;
            false
        }
    }
}

#[cfg(test)]
mod tests;
