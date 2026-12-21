//! The site's one event log (idn-site-manager.md §SM.6.2, §SM.7.5): every event the Site
//! Manager tells, kept in its store and read from there by everyone.
//!
//! What goes in: the link's events (joins, links, revocations, dead letters, requests,
//! versions), the site authority's (join requests, approvals, refusals, join codes,
//! relayed pairings), site monitoring's conditions and roll-up problems, the trust
//! connection's online and offline, and the machines' own typed events as their Nodes
//! pass them on (idn-node.md §N.41).
//!
//! Who reads it: `GET /api/events` and the application's stream (`/api/stream`,
//! sidecar §SC.3), the LAN API's push channel (`GET /api/v1/events`) and
//! `GET /api/v1/events/recent`, [`Handle::events`](crate::host::Handle::events), and the
//! broker's `idn/site/events`, where each event is published as it is kept.
//!
//! Every entry is one JSON object with both readers' fields: `msg: "event"`, `n` (its
//! number), `id` (its own, to tell repeats), `time_ms`; and `type: "event"`, `event`,
//! `level`, `text`, `at` (seconds) as a typed event. An event's own number (a join
//! request's, a join code's) is its `ref`: `id` is always the journal's.

use idn_common::sync::LockOk as _;
use idn_web::problems::LogForward;
use serde_json::Value;
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The journal: a sequence number → one JSON record, the newest [`Journal::kept`] kept.
pub(crate) const STREAM_EVENTS: idn_store::Table<u64, [u8]> =
    idn_store::Table::new("stream_events");
/// The journal's own values: `stream_id` (a new one in every snapshot and restore, so a
/// restored Site Manager is told apart from the one before).
pub(crate) const STREAM_META: idn_store::Table<str, str> = idn_store::Table::new("stream_meta");
/// The site store's counters (the one declaration: the link's inbox, queue and dead
/// letters count here too); the journal's newest number is [`EVENTS_COUNT`].
pub(crate) const COUNTS: idn_store::Table<str, u64> = idn_store::Table::new("counts");
/// The journal's counter in [`COUNTS`]: its newest event's number.
pub(crate) const EVENTS_COUNT: &str = "stream_events";
/// The broker topic each event is published on as it is kept (§SM.6.2).
pub(crate) const EVENTS_TOPIC: &str = idn_mqtt::topic::SITE_EVENTS;

/// Journal events kept by default (`IDN_EVENTS_KEPT`).
pub const KEPT_DEFAULT: u64 = 100_000;
/// The most events a reader that follows the newest is given at once by default
/// (`IDN_EVENTS_PAGE`): one further behind gets the newest this many and is told it
/// missed some (it reads the whole state again).
pub const PAGE_DEFAULT: usize = 500;

/// The journal. Cheap to clone; every clone is the same journal.
#[derive(Clone)]
pub struct Journal(Arc<Inner>);

struct Inner {
    store: idn_store::Store,
    /// The newest number, for async readers (the application's stream).
    newest: tokio::sync::watch::Sender<u64>,
    /// The newest number again, for threads that wait ([`Journal::wait`]).
    newest_now: Mutex<u64>,
    added: Condvar,
    /// Where each event is published as it is kept (`idn/site/events`), once there is a
    /// broker.
    broker: Mutex<Option<idn_mqtt::Broker>>,
    /// The rate limit in front of the site's log, for the events that go there too
    /// ([`Journal::emit`]).
    log: LogForward,
    kept: u64,
    page: usize,
    /// The name its log lines start with (the link server's `Config::log_name`), when it
    /// has one.
    log_name: Option<String>,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Journal({})", self.last())
    }
}

/// A count setting from the environment: `name`'s value when it is a number of at least
/// `min`, else `default` (a wrong value said in the log).
pub(crate) fn count_setting(name: &str, default: u64, min: u64) -> u64 {
    match idn_common::switches::value(name) {
        None => default,
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if n >= min => n,
            _ => {
                idn_open_protocol::log::log(&format!(
                    "site manager: {name}: {v}: a number, at least {min}; {default} used"
                ));
                default
            }
        },
    }
}

impl Journal {
    /// The journal in `store` (its tables made if missing), its sizes from the
    /// environment (`IDN_EVENTS_KEPT`, `IDN_EVENTS_PAGE`); its log lines start with
    /// `log_name` when there is one (the link server's `Config::log_name`).
    pub fn open(store: &idn_store::Store, log_name: Option<String>) -> io::Result<Journal> {
        Journal::open_with(
            store,
            count_setting("IDN_EVENTS_KEPT", KEPT_DEFAULT, 1000),
            count_setting("IDN_EVENTS_PAGE", PAGE_DEFAULT as u64, 1) as usize,
            log_name,
        )
    }

    /// [`open`](Self::open) keeping `kept` events, giving readers `page` at once.
    pub fn open_with(
        store: &idn_store::Store,
        kept: u64,
        page: usize,
        log_name: Option<String>,
    ) -> io::Result<Journal> {
        store.write(|w| {
            w.create_table(STREAM_EVENTS)?;
            w.create_table(STREAM_META)?;
            w.create_table(COUNTS)
        })?;
        let last = store.read(|r| Ok(r.get(COUNTS, EVENTS_COUNT)?.unwrap_or(0)))?;
        Ok(Journal(Arc::new(Inner {
            store: store.clone(),
            newest: tokio::sync::watch::Sender::new(last),
            newest_now: Mutex::new(last),
            added: Condvar::new(),
            broker: Mutex::new(None),
            log: LogForward::default(),
            kept,
            page: page.max(1),
            log_name,
        })))
    }

    /// The broker each event is published on (`idn/site/events`) from now on.
    pub fn set_broker(&self, b: idn_mqtt::Broker) {
        *self.0.broker.lock_ok() = Some(b);
    }

    /// The rate limit and sink in front of the site's log ([`emit`](Self::emit)).
    pub fn log(&self) -> &LogForward {
        &self.0.log
    }

    /// This store's stream id: the journal's numbers belong to it. A snapshot gets a new
    /// one, and every restore another, so after a restore a reader sees another id and
    /// reads the journal from its start (the events' `id`s tell repeats).
    pub fn stream_id(&self) -> io::Result<String> {
        if let Some(id) = self.0.store.read(|r| r.get(STREAM_META, "stream_id"))? {
            return Ok(id);
        }
        // Made in a write that looks again: two callers at once agree on one.
        self.0.store.write(|w| {
            if let Some(id) = w.get(STREAM_META, "stream_id")? {
                return Ok(id);
            }
            let id = idn_open_protocol::random::token_hex(16);
            w.insert(STREAM_META, "stream_id", id.as_str())?;
            Ok(id)
        })
    }

    /// A typed event (`event`, `level`, `text` and its fields): into the journal, and
    /// offered to the site's log (rate-limited, [`LogForward`]). The event as kept.
    pub fn emit(&self, name: &str, level: &str, text: &str, fields: Value) -> Value {
        let ev = idn_web::problems::event(name, level, text, fields);
        self.0.log.offer(&ev);
        self.add(ev)
    }

    /// A typed event into the journal only (one the log has already: a machine's own,
    /// passed on by its Node; a monitoring condition, whose alert is its log line).
    pub fn put(&self, ev: Value) {
        self.add(ev);
    }

    /// Adds an event (`event` names it) and publishes it on `idn/site/events` as it was
    /// kept: its number, id, times and typed fields completed ([`complete`]). Failures
    /// are logged (the event still published): an event is never worth stopping for.
    pub fn add(&self, ev: Value) -> Value {
        let mut ev = complete(ev);
        let kept = self.0.kept;
        let r = self.0.store.write(|w| {
            let n = w.get(COUNTS, EVENTS_COUNT)?.unwrap_or(0) + 1;
            w.insert(COUNTS, EVENTS_COUNT, &n)?;
            ev["n"] = n.into();
            let bytes = serde_json::to_vec(&ev).map_err(idn_common::err::other)?;
            w.insert(STREAM_EVENTS, &n, bytes.as_slice())?;
            if n % 1000 == 0 && n > kept {
                // Only the newest `kept` stay.
                w.remove_range(STREAM_EVENTS, ..=(n - kept))?;
            }
            Ok(n)
        });
        match r {
            Ok(n) => self.told(n),
            Err(e) => crate::link::server::log_as(
                self.0.log_name.as_deref(),
                &format!("site manager: event journal: {e}"),
            ),
        }
        if let Some(b) = self.0.broker.lock_ok().as_ref() {
            let _ = b.publish(&idn_mqtt::Msg::new(
                EVENTS_TOPIC,
                serde_json::to_vec(&ev).unwrap_or_default(),
                1,
                false,
            ));
        }
        ev
    }

    /// Number `n` is the newest now: the readers waiting told.
    fn told(&self, n: u64) {
        self.0.newest.send_replace(n);
        let mut g = self.0.newest_now.lock_ok();
        *g = (*g).max(n);
        drop(g);
        self.0.added.notify_all();
    }

    /// The newest event's number (0: none yet).
    pub fn last(&self) -> u64 {
        *self.0.newest_now.lock_ok()
    }

    /// Changes as events are added (the newest number).
    pub fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.newest.subscribe()
    }

    /// Events after `after`, at most `n`, oldest first: every one, for a reader that
    /// keeps its own place (the application's stream, `GET /api/events`).
    pub fn after(&self, after: u64, n: usize) -> io::Result<Vec<Value>> {
        let rows = self
            .0
            .store
            .read(|r| r.range(STREAM_EVENTS, after.saturating_add(1).., n))?;
        Ok(rows
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect())
    }

    /// The newest `n` events, newest first (`GET /api/v1/events/recent`).
    pub fn newest(&self, n: usize) -> Vec<Value> {
        self.0
            .store
            .read(|r| r.range_rev(STREAM_EVENTS, .., n))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect()
    }

    /// For a reader that follows the newest (a push channel, a host): the events after
    /// place `seq`, oldest first, each with its number; the place to ask from next; and
    /// whether some after `seq` were skipped (more than a page behind, or `seq` past the
    /// newest: a store put back): the reader then reads the whole state again.
    pub fn since(&self, seq: u64) -> (Vec<(u64, Value)>, u64, bool) {
        let last = self.last();
        let page = self.0.page as u64;
        let (from, missed) = if seq > last || last - seq > page {
            (last.saturating_sub(page), true)
        } else {
            (seq, false)
        };
        let rows = self
            .0
            .store
            .read(|r| r.range(STREAM_EVENTS, from.saturating_add(1)..=last, self.0.page))
            .unwrap_or_default();
        // The oldest kept may be past `seq + 1` (pruned): missed too.
        let gap = rows.first().is_some_and(|(n, _)| *n > from + 1) && from < last;
        let list: Vec<(u64, Value)> = rows
            .into_iter()
            .filter_map(|(n, v)| Some((n, serde_json::from_slice(&v).ok()?)))
            .collect();
        let next = list.last().map_or(last.max(from), |(n, _)| *n);
        (list, next, missed || gap)
    }

    /// [`since`](Self::since), waiting up to `timeout` for one when there is none after
    /// `seq` yet (a host's thread, instead of polling).
    pub fn wait(&self, seq: u64, timeout: Duration) -> (Vec<(u64, Value)>, u64, bool) {
        let end = Instant::now() + timeout;
        let mut g = self.0.newest_now.lock_ok();
        // (A place past the newest: answered at once, as missed.)
        while *g == seq {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = self
                .0
                .added
                .wait_timeout(g, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        drop(g);
        self.since(seq)
    }

    /// A push channel's new events since `seen` (each a message), `seen` moved on; for a
    /// caller below Operator (`payloads: false`) without a request's payload (§SM.3.2).
    /// A channel more than a page behind is told first (`events_missed`, §SM.7.5).
    pub fn pushed(&self, seen: &mut u64, payloads: bool) -> Vec<String> {
        if *seen == self.last() {
            return Vec::new();
        }
        let (list, next, missed) = self.since(*seen);
        *seen = next;
        let missed = missed.then(|| {
            serde_json::json!({"msg": "events_missed", "type": "events_missed"}).to_string()
        });
        missed
            .into_iter()
            .chain(list.into_iter().map(|(_, mut v)| {
                if !payloads {
                    without_payload(&mut v);
                }
                v.to_string()
            }))
            .collect()
    }
}

/// An event as a caller below Operator reads it (§SM.3.2): a request's payload left out,
/// marked `payload_hidden`; everything else, its `text` too, kept.
pub(crate) fn without_payload(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        let mut had = false;
        for k in ["payload", "payload_b64"] {
            had |= o.remove(k).is_some();
        }
        if had {
            o.insert("payload_hidden".into(), true.into());
        }
    }
}

/// An event made whole before it is kept: `msg: "event"`, its own `id` (one it came with
/// moved to `ref`), `time_ms`, and the typed fields (`type: "event"`, `level`, `text`,
/// `at`) it lacks: `info`, and a text from its name and machine. A `type` other than
/// `event` it came with moves to `item_type`.
pub(crate) fn complete(ev: Value) -> Value {
    let mut ev = match ev {
        Value::Object(m) => Value::Object(m),
        other => serde_json::json!({ "event": "note", "value": other }),
    };
    ev["msg"] = "event".into();
    // `type: "event"` on every entry (§SM.7.5): on the push channel `type` says what a
    // message is. A request's own kind is its `item_type`; one
    // still given as `type` moves there.
    if let Some(t) = ev
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| *t != "event")
        && ev.get("item_type").is_none()
    {
        ev["item_type"] = t.to_owned().into();
    }
    ev["type"] = "event".into();
    if let Some(own) = ev.as_object_mut().and_then(|o| o.remove("id")) {
        ev["ref"] = own;
    }
    ev["id"] = idn_open_protocol::random::token_hex(16).into();
    let ms = match ev.get("time_ms").and_then(Value::as_i64) {
        Some(ms) => ms,
        None => match ev.get("at").and_then(Value::as_u64) {
            Some(s) => (s as i64).saturating_mul(1000),
            None => idn_common::epoch::millis() as i64,
        },
    };
    ev["time_ms"] = ms.into();
    if ev.get("at").is_none() {
        ev["at"] = (ms.max(0) as u64 / 1000).into();
    }
    if ev.get("level").and_then(Value::as_str).is_none() {
        ev["level"] = "info".into();
    }
    if ev.get("text").and_then(Value::as_str).is_none() {
        let what = ev["event"].as_str().unwrap_or("event").to_owned();
        let who = ["name", "machine", "fingerprint"]
            .iter()
            .find_map(|k| ev[*k].as_str().filter(|s| !s.is_empty()).map(str::to_owned));
        ev["text"] = match who {
            Some(w) => format!("{w}: {what}"),
            None => what,
        }
        .into();
    }
    ev
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn journal(kept: u64, page: usize) -> (idn_common::testing::TempDir, Journal) {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        (dir, Journal::open_with(&store, kept, page, None).unwrap())
    }

    /// One entry has both readers' fields: the stream's (`msg`, `n`, `id`, `time_ms`) and
    /// a typed event's (`type`, `level`, `text`, `at`); an event's own id is its `ref`.
    #[test]
    fn an_entry_has_both_readers_fields() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        let link = j.add(json!({"event": "online", "fingerprint": "ab", "name": "Lobby"}));
        assert_eq!(link["msg"], "event");
        assert_eq!(link["type"], "event");
        assert_eq!(link["n"], 1);
        assert_eq!(link["level"], "info");
        assert_eq!(link["text"], "Lobby: online");
        assert!(link["at"].as_u64().is_some() && link["time_ms"].as_i64().is_some());
        let typed = j.emit("join_code_used", "info", "used", json!({"id": 7}));
        assert_eq!(typed["ref"], 7);
        assert_eq!(typed["id"].as_str().map(str::len), Some(32));
        assert_eq!(typed["n"], 2);
        assert_eq!(j.last(), 2);
    }

    /// The application's reader (every event, its own place) and the push channel's (the
    /// newest, a page at most) read the same entries.
    #[test]
    fn both_readers_read_one_store() {
        let (_d, j) = journal(KEPT_DEFAULT, 3);
        for i in 0..5 {
            j.put(json!({"event": "x", "i": i}));
        }
        let all = j.after(0, 100).unwrap();
        assert_eq!(all.len(), 5);
        // Behind by more than a page: the newest page, missed.
        let (list, next, missed) = j.since(0);
        assert!(missed);
        assert_eq!(list.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [3, 4, 5]);
        assert_eq!(next, 5);
        assert_eq!(list[2].1, all[4]);
        // Within a page: each after the place, none missed.
        let (list, next, missed) = j.since(3);
        assert!(!missed);
        assert_eq!(list.len(), 2);
        assert_eq!(next, 5);
        // A place past the newest (a store put back): the newest, missed.
        let (_, _, missed) = j.since(99);
        assert!(missed);
        let mut seen = 4;
        assert_eq!(j.pushed(&mut seen, true).len(), 1);
        assert_eq!(seen, 5);
        assert!(j.pushed(&mut seen, true).is_empty());
        assert_eq!(j.newest(2)[0]["i"], 4);
    }

    /// A waiting reader is woken by an event added from another thread.
    #[test]
    fn a_waiting_reader_is_woken() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        let j2 = j.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            j2.put(json!({"event": "late"}));
        });
        let (list, next, _) = j.wait(0, Duration::from_secs(5));
        t.join().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(next, 1);
    }

    /// The number goes on across a reopen (the events are on the store).
    #[test]
    fn numbers_survive_a_reopen() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-reopen");
        let path = dir.join("site.redb");
        {
            let store = idn_store::Store::open_redb(&path).unwrap();
            let j = Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, None).unwrap();
            j.put(json!({"event": "a"}));
        }
        let store = idn_store::Store::open_redb(&path).unwrap();
        let j = Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, None).unwrap();
        assert_eq!(j.last(), 1);
        assert_eq!(j.add(json!({"event": "b"}))["n"], 2);
    }
}
