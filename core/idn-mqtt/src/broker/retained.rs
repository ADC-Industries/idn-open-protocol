//! How much is retained: its limits, its count and bytes, and the expired ones deleted.

use super::*;

/// How much the broker retains at most, all topics together. A client's message that goes
/// past it is refused (Quota exceeded): a client that kept using new topics could fill the
/// disk. What only the Site Manager writes ([`reserved`]: its own topics, what it hands on
/// from machines) doesn't count on the site's broker: it limits that itself, and one
/// machine's values never take the clients' room. What the program publishes elsewhere
/// ([`Broker::publish`]) counts, and is never refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetainedLimits {
    /// Messages (one a topic).
    pub count: u64,
    /// Bytes as stored: topic, properties and payload.
    pub bytes: u64,
}

impl Default for RetainedLimits {
    fn default() -> Self {
        RetainedLimits {
            count: 100_000,
            bytes: 256 << 20,
        }
    }
}

impl RetainedLimits {
    /// `IDN_MQTT_RETAINED_MAX` and `IDN_MQTT_RETAINED_MB`, each at least 1; one not set, or
    /// not such a number, is the default.
    pub fn from_env() -> RetainedLimits {
        let number = |name: &str| {
            idn_common::switches::value(name)
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|n| *n > 0)
        };
        let d = RetainedLimits::default();
        RetainedLimits {
            count: number("IDN_MQTT_RETAINED_MAX").unwrap_or(d.count),
            bytes: number("IDN_MQTT_RETAINED_MB").map_or(d.bytes, |mb| mb.saturating_mul(1 << 20)),
        }
    }
}

/// What the retained messages that count ([`RetainedLimits`]) come to, as the store has them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RetainedSize {
    pub(super) count: u64,
    pub(super) bytes: u64,
    /// No message expires before this (ms since 1970); `None`: none expires.
    next_expiry: Option<i64>,
}

impl RetainedSize {
    /// One more, of `bytes`; `counts`: towards the limits (its expiry is known either way).
    fn add(&mut self, bytes: usize, expires_ms: Option<i64>, counts: bool) {
        if counts {
            self.count += 1;
            self.bytes += bytes as u64;
        }
        self.next_expiry = match (self.next_expiry, expires_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    /// (`next_expiry` stays: at worst one look too many.)
    fn take(&mut self, bytes: usize) {
        self.count = self.count.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(bytes as u64);
    }
}

/// A client's message to retain refused: the limit is reached.
#[derive(Debug)]
struct RetainedFull(RetainedSize);

impl std::fmt::Display for RetainedFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "mqtt: the retained messages are at their limit ({} messages, {} bytes)",
            self.0.count, self.0.bytes
        )
    }
}

impl std::error::Error for RetainedFull {}

/// Whether `e` says the limit is reached, not that the store failed (whose own error may
/// be a disk quota).
pub(super) fn is_retained_full(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|e| e.is::<RetainedFull>())
}

/// How often at most the log says a client's message was refused.
const SAY_REFUSED: Duration = Duration::from_secs(60);

/// Retained messages the store didn't take (a full disk, its database away), kept until it
/// does: the program's own and wills, which nobody publishes again. The newest of each
/// topic, at most [`UNSTORED_MOST`] and [`MAX_BEHIND`] bytes of them (the oldest go).
#[derive(Default)]
pub(super) struct Unstored {
    /// By topic: a number that grows (the lowest is the oldest), the message, and the
    /// client whose will it is.
    list: BTreeMap<String, (u64, Msg, Option<String>)>,
    next: u64,
    /// A task stores them ([`Broker::store_again`]).
    storing: bool,
}

/// Topics kept in [`Unstored`] at most.
const UNSTORED_MOST: usize = 4096;

impl Unstored {
    pub(super) fn put(&mut self, msg: &Msg, will_of: Option<&str>) {
        self.next += 1;
        let entry = (self.next, msg.clone(), will_of.map(str::to_owned));
        self.list.insert(msg.topic.clone(), entry);
        while self.list.len() > 1
            && (self.list.len() > UNSTORED_MOST
                || self.list.values().map(|e| e.1.cost()).sum::<usize>() > MAX_BEHIND)
        {
            let oldest = self.list.iter().min_by_key(|(_, e)| e.0);
            let Some(topic) = oldest.map(|(t, _)| t.clone()) else {
                break;
            };
            self.list.remove(&topic);
        }
    }

    pub(super) fn forget(&mut self, topic: &str) {
        self.list.remove(topic);
    }

    /// Those whose topics start with one of `prefixes`.
    fn forget_under(&mut self, prefixes: &[String]) {
        self.list
            .retain(|t, _| !prefixes.iter().any(|p| t.starts_with(p.as_str())));
    }

    /// `client` is back: its will no longer holds.
    pub(super) fn forget_will(&mut self, client: &str) {
        self.list.retain(|_, e| e.2.as_deref() != Some(client));
    }

    /// Those whose topics match `filter`, one that deletes its topic's (no payload) too.
    pub(super) fn matching(&self, filter: &str) -> Vec<Msg> {
        let all = self.list.values().map(|e| &e.1);
        all.filter(|m| mb::matches(&m.topic, filter))
            .cloned()
            .collect()
    }
}

impl Broker {
    /// `msg`, which nobody publishes again, wasn't stored because of `e`: handed to who is
    /// connected, and kept for the store when it is to be retained. A persistent session
    /// that is connected gets one not retained straight; it gets a retained one once that
    /// is stored. (Called with the order's lock held.)
    pub(super) fn not_stored(&self, msg: &Msg, from: Option<&str>, e: &io::Error) {
        if self.0.troubles.is_new(STORING, &e.to_string()) {
            idn_open_protocol::log::log(&format!(
                "mqtt: messages can't be stored ({e}): they go to the clients connected only, \
                 the retained ones kept in memory until they can be"
            ));
        }
        {
            let st = self.0.state.lock_ok();
            for (client, s) in &st.sessions {
                let Some(l) = st.live.get(client) else {
                    continue;
                };
                let best = s
                    .subs
                    .iter()
                    .filter(|f| !(f.nolocal && from == Some(client.as_str())))
                    .filter(|f| mb::matches(&msg.topic, &f.filter))
                    .max_by_key(|f| f.qos);
                let Some(sub) = best else { continue };
                let mut m = msg.clone();
                m.qos = msg.qos.min(sub.qos);
                m.retain = sub.rap && msg.retain;
                if msg.retain && s.expiry_s > 0 && m.qos >= 1 {
                    continue;
                }
                l.deliver(m);
            }
        }
        if msg.retain {
            self.0.unstored.lock_ok().put(msg, from);
            self.store_again();
        }
    }

    /// Has a task store what is in [`Unstored`], with a growing wait, until none is left.
    /// It holds the broker only while it stores.
    fn store_again(&self) {
        if std::mem::replace(&mut self.0.unstored.lock_ok().storing, true) {
            return;
        }
        let me = Arc::downgrade(&self.0);
        self.0.runtime.spawn(async move {
            let mut waits =
                idn_common::backoff::Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
            loop {
                tokio::time::sleep(waits.next()).await;
                let Some(inner) = me.upgrade() else {
                    break;
                };
                if off_runtime(|| Broker(inner).store_unstored()) {
                    break;
                }
            }
        });
    }

    /// Stores what is in [`Unstored`], the oldest first. False: some is left.
    pub(super) fn store_unstored(&self) -> bool {
        loop {
            // (Under the order's lock, so a newer message of the topic goes before or after
            // all of this.)
            let mut order = self.0.order.lock_ok();
            let next = {
                let mut u = self.0.unstored.lock_ok();
                let oldest = u.list.values().min_by_key(|e| e.0);
                let Some((_, msg, from)) = oldest.cloned() else {
                    u.storing = false;
                    return true;
                };
                (msg, from)
            };
            let (msg, from) = next;
            let kept = self.retained_size(&mut order).and_then(|size| {
                self.store_write(|w| self.keep(w, &msg, from.as_deref(), true, Some(size)))
            });
            match kept {
                Ok((_, _, notify, retained)) => {
                    *order = retained;
                    for n in notify {
                        let _ = n.send(Out::Queued);
                    }
                    if self.0.troubles.over(STORING) {
                        idn_open_protocol::log::log("mqtt: messages are stored again");
                    }
                }
                Err(e) if is_retained_full(&e) => self.say_refused(from.as_deref(), &e),
                // (Refused for its size it is refused every time: it kept all behind it
                // from being stored.)
                Err(e) if code_of(&e) == Code::TooLarge => idn_open_protocol::log::log(&format!(
                    "{e}: a message to retain that wasn't stored is dropped"
                )),
                Err(_) => {
                    if self.0.db.is_postgres() {
                        *order = None;
                    }
                    return false;
                }
            }
            self.0.unstored.lock_ok().forget(&msg.topic);
        }
    }

    /// How much may be retained, in place of what the environment said
    /// ([`RetainedLimits::from_env`]). What is there already stays.
    pub fn set_retained_limits(&self, limits: RetainedLimits) {
        *self.0.retained_limits.lock_ok() = limits;
    }

    /// What is retained, read from the store the first time.
    pub(super) fn retained_size(&self, g: &mut Option<RetainedSize>) -> io::Result<RetainedSize> {
        if let Some(size) = *g {
            return Ok(size);
        }
        let mut size = RetainedSize::default();
        let role = self.0.role;
        self.0.db.read(|r| {
            r.scan(RETAINED, .., false, |k, v| {
                let expires_ms = Msg::decode(&v).and_then(|m| m.props.expires_ms);
                size.add(v.len(), expires_ms, !role.reserves(&k));
                Ok(true)
            })
        })?;
        *g = Some(size);
        Ok(size)
    }

    /// `msg` retained in the write `w` (one with no payload: its topic's forgotten); what
    /// is retained then, of `size` before. `limited` (a client's): refused past the
    /// limits. One that takes no more than its topic's last did always goes in.
    pub(super) fn keep_retained(
        &self,
        w: &idn_store::Write<'_>,
        msg: &Msg,
        limited: bool,
        size: RetainedSize,
    ) -> io::Result<RetainedSize> {
        let mut after = size;
        let counts = !self.0.role.reserves(&msg.topic);
        let old = w.remove(RETAINED, msg.topic.as_str())?;
        if let Some(old) = old.as_ref().filter(|_| counts) {
            after.take(old.len());
        }
        if msg.payload.is_empty() {
            return Ok(after);
        }
        let row = msg.encode();
        after.add(row.len(), msg.props.expires_ms, counts);
        let limits = *self.0.retained_limits.lock_ok();
        if limited
            && ((after.count > limits.count && after.count > size.count)
                || (after.bytes > limits.bytes && after.bytes > size.bytes))
        {
            return Err(io::Error::other(RetainedFull(size)));
        }
        w.insert(RETAINED, msg.topic.as_str(), row.as_slice())?;
        Ok(after)
    }

    /// The retained messages whose topics start with one of `prefixes` deleted, in one write;
    /// how many. For what is gone itself (a machine revoked): nobody is told of each.
    pub fn forget_retained_under(&self, prefixes: &[String]) -> io::Result<u64> {
        off_runtime(|| {
            let mut order = self.0.order.lock_ok();
            self.0.unstored.lock_ok().forget_under(prefixes);
            let gone = self.store_write(|w| {
                let mut gone = 0;
                for p in prefixes {
                    let end = format!("{p}\u{10FFFF}");
                    gone += w.remove_range(RETAINED, p.as_str()..end.as_str())?;
                }
                Ok(gone)
            })?;
            if gone > 0 {
                // (Counted again from the store at the next message to retain.)
                *order = None;
            }
            Ok(gone)
        })
    }

    /// Says in the log that a client's message was refused, now and then.
    pub(super) fn say_refused(&self, from: Option<&str>, e: &io::Error) {
        let mut said = self.0.said_refused.lock_ok();
        if said.is_none_or(|t| t.elapsed() >= SAY_REFUSED) {
            *said = Some(std::time::Instant::now());
            let limits = match is_retained_full(e) {
                true => " (IDN_MQTT_RETAINED_MAX, IDN_MQTT_RETAINED_MB)",
                false => "",
            };
            idn_open_protocol::log::log(&format!(
                "{e}: one from {:?} refused{limits}",
                from.unwrap_or_default()
            ));
        }
    }

    /// Retained messages whose expiry passed, deleted. The table is read only when one is
    /// due.
    pub(super) fn expire_retained(&self) -> io::Result<()> {
        off_runtime(|| {
            let mut order = self.0.order.lock_ok();
            self.retained_size(&mut order)?;
            let now = now_ms();
            let due = |size: &RetainedSize| size.next_expiry.is_some_and(|t| now > t);
            if !order.as_ref().is_some_and(due) {
                return Ok(());
            }
            let mut left = RetainedSize::default();
            let mut gone: Vec<String> = Vec::new();
            let role = self.0.role;
            self.0.db.read(|r| {
                r.scan(RETAINED, .., false, |k, v| {
                    match Msg::decode(&v).and_then(|m| m.props.expires_ms) {
                        Some(t) if now > t => gone.push(k),
                        t => left.add(v.len(), t, !role.reserves(&k)),
                    }
                    Ok(true)
                })
            })?;
            // (Read again after a failure: what was deleted isn't known then.)
            *order = None;
            self.store_write(|w| {
                for k in &gone {
                    w.remove(RETAINED, k.as_str())?;
                }
                Ok(())
            })?;
            *order = Some(left);
            Ok(())
        })
    }
}
