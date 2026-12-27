//! The site's one event log (idn-site-manager.md §SM.6.2, §SM.7.5): every event the Site
//! Manager tells, kept in its store and read from there by everyone.
//!
//! What goes in: the link's events (joins, links, revocations, dead letters, requests,
//! versions), the site authority's (join requests, approvals, refusals, join codes,
//! relayed pairings), site monitoring's conditions and roll-up problems, the trust
//! connection's online and offline, and the machines' own alerts and typed events as their
//! Nodes pass them on (idn-node.md §N.41, [`Journal::machine_alert`]).
//!
//! One name for each thing that happens, and one entry for one outage: a machine is
//! `online` with its first connection and `offline` with its last, on the LAN or the link
//! ([`Journal::connected`]), across a restart of the Site Manager too ([`Journal::not_back`]);
//! what the Site Manager and a machine both see is kept from the first to tell it
//! ([`Journal::outage`]).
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

use idn_common::compat;
use idn_common::sync::LockOk as _;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

mod entry;
mod known;
mod late;
mod machines;
mod read;

use entry::bounded;
pub(crate) use entry::{complete, machine_event, without_payload};
use known::{COMPAT_RANGE, range_of};
use late::left_waiting;

/// The journal: a sequence number → one JSON record, the newest [`Journal::kept`] kept.
pub(crate) const STREAM_EVENTS: idn_store::Table<u64, [u8]> =
    idn_store::Table::new("stream_events");
/// The journal's own values: `stream_id` (a new one in every snapshot and restore, so a
/// restored Site Manager is told apart from the one before); `outage/<event>/<fingerprint>`
/// (when an outage not over yet was told, [`Journal::outage`]), `version/<fingerprint>`
/// ([`Journal::machine_version`]), `here/<fingerprint>` (when a machine connected now was
/// told `online`, [`Journal::connected`]) and `compat_range` (the machine versions the Site
/// Manager worked with when it last ran, [`Journal::range_before`]).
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
/// The largest event kept ([`bounded`]).
const EVENT_MOST: usize = 256 << 10;
/// Bytes of events kept at most: past it the oldest go, as past the number kept.
const KEPT_BYTES: u64 = 1 << 30;
/// The counter in [`COUNTS`] of the bytes of the events kept.
const EVENTS_BYTES: &str = "stream_events_bytes";
/// The most bytes of events a reader is given at once (one event at least); it goes on from
/// the last. (Read by number alone, large ones took the memory.)
const PAGE_BYTES: usize = 8 << 20;
/// Events read from the store at a time.
const ROWS: usize = 32;

/// How long after a start the machines connected before it have to come back by default,
/// seconds (`IDN_EVENTS_BACK_S`): one that hasn't by then is `offline`.
pub const BACK_WITHIN_DEFAULT_S: u64 = 60;

/// How long a machine that goes on asking to join while it is denied stays one entry, seconds
/// ([`Journal::refused`]): after it, its next refusal is told again.
pub(crate) const REFUSED_AGAIN_S: u64 = 24 * 3600;

/// The most entries kept in memory while the store doesn't take them ([`Journal::keep`]):
/// past it the oldest are lost (said in the log).
const LATE_MOST: usize = 10_000;

/// Those entries in the Site Manager's folder, for a program that ends before the store takes
/// them ([`Inner::spill`]); there only while some wait.
pub(crate) const LATE_FILE: &str = "events-late.json";

/// A denied machine's join refused.
pub(crate) const JOIN_REFUSED: &str = "join_refused";

/// The clock's outage, told by the machine and by site monitoring.
pub(crate) const CLOCK_UNLOCKED: &str = "clock_unlocked";

/// How a machine is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// The trust connection on the LAN.
    Trust,
    /// The machine link.
    Link,
}

/// The ways a machine is connected now.
#[derive(Debug, Clone, Copy, Default)]
struct Connected {
    trust: bool,
    link: bool,
    /// Told `online` before this start and not seen since ([`Journal::not_back`]).
    before: bool,
}

impl Connected {
    /// Whether the last thing told of it is its `online`.
    fn told(self) -> bool {
        self.trust || self.link || self.before
    }
}

/// What the journal knows of the machines from what was told, as the store keeps it.
#[derive(Default)]
struct Known {
    /// The outages not over yet, and the denied machines whose refusal was told:
    /// `<event>/<fingerprint>` → when they were told (seconds).
    outages: BTreeMap<String, u64>,
    /// Each machine's version as last seen, by fingerprint.
    versions: BTreeMap<String, String>,
    /// The machine versions the Site Manager works with, as last kept
    /// ([`Journal::range_seen`]).
    range: Option<compat::Range>,
}

/// A change of the journal's own values ([`STREAM_META`]): a key with its new value, or
/// `None` to remove it.
type Change = (String, Option<String>);

/// One write of the journal: an event made whole ([`complete`]), and the journal's own values
/// that change with it. Without an event: the values alone.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Entry {
    ev: Option<Value>,
    also: Vec<Change>,
}

/// The entries the store didn't take, oldest first, until it does.
#[derive(Default)]
struct Late {
    waiting: VecDeque<Entry>,
    /// A thread tries them again ([`Journal::retry_late`]).
    retrying: bool,
    /// They aren't as [`LATE_FILE`] has them.
    unsaved: bool,
}

impl Late {
    fn push(&mut self, e: Entry) {
        self.waiting.push_back(e);
        self.unsaved = true;
    }
}

/// A read of the events after a place ([`Journal::since`]): the events with their numbers,
/// the place to ask from next, and whether some were missed.
pub type Page = (Vec<(u64, Value)>, u64, bool);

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
    /// The machines connected now, by fingerprint ([`Journal::connected`]), kept in the
    /// store too; held while their `online` or `offline` is written, so the entries are in
    /// the order of what happened. Locked before `known` where both are.
    here: Mutex<BTreeMap<String, Connected>>,
    known: Mutex<Known>,
    /// What the store didn't take ([`Journal::keep`]). Locked for a moment only, never
    /// while the store is asked.
    late: Mutex<Late>,
    /// Held by the one who writes what is in `late`.
    late_writing: Mutex<()>,
    /// Where `late` is kept for the next start ([`LATE_FILE`]); `None`: nowhere.
    late_file: Option<PathBuf>,
    /// Whether that failed the last time (said once); held by the one who writes it.
    late_file_failed: Mutex<bool>,
    /// The store's next answers to a test, one for each write or read: whether it fails.
    #[cfg(test)]
    failing: Mutex<VecDeque<bool>>,
    /// The name of an event the store refuses each time, for a test.
    #[cfg(test)]
    refusing: Mutex<Option<&'static str>>,
    kept: u64,
    page: usize,
    /// When it was opened, and how long from then the machines connected before have to
    /// come back ([`Journal::not_back`]).
    opened: Instant,
    back_within: Duration,
    /// The name its log lines start with (the link server's `Config::log_name`), when it
    /// has one.
    log_name: Option<String>,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Journal({})", self.last())
    }
}

impl Inner {
    /// One line of the journal's in the log.
    fn say(&self, what: &str) {
        crate::link::server::log_as(
            self.log_name.as_deref(),
            &format!("site manager: event journal: {what}"),
        );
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
    /// environment (`IDN_EVENTS_KEPT`, `IDN_EVENTS_PAGE`), and how long the machines
    /// connected before have to come back (`IDN_EVENTS_BACK_S`); its log lines start with
    /// `log_name` when there is one (the link server's `Config::log_name`). What the store
    /// doesn't take is kept in the Site Manager's folder `dir` too ([`LATE_FILE`]), and what
    /// lies there from the last run is written now.
    pub fn open(
        store: &idn_store::Store,
        dir: &Path,
        log_name: Option<String>,
    ) -> io::Result<Journal> {
        Journal::open_at(
            store,
            count_setting("IDN_EVENTS_KEPT", KEPT_DEFAULT, 1000),
            count_setting("IDN_EVENTS_PAGE", PAGE_DEFAULT as u64, 1) as usize,
            Duration::from_secs(count_setting("IDN_EVENTS_BACK_S", BACK_WITHIN_DEFAULT_S, 1)),
            log_name,
            Some(dir.join(LATE_FILE)),
        )
    }

    /// [`open`](Self::open) keeping `kept` events, giving readers `page` at once and the
    /// machines connected before `back_within` to come back; what the store doesn't take is
    /// held in memory only.
    #[cfg(test)]
    fn open_with(
        store: &idn_store::Store,
        kept: u64,
        page: usize,
        back_within: Duration,
        log_name: Option<String>,
    ) -> io::Result<Journal> {
        Journal::open_at(store, kept, page, back_within, log_name, None)
    }

    fn open_at(
        store: &idn_store::Store,
        kept: u64,
        page: usize,
        back_within: Duration,
        log_name: Option<String>,
        late_file: Option<PathBuf>,
    ) -> io::Result<Journal> {
        store.write(|w| {
            w.create_table(STREAM_EVENTS)?;
            w.create_table(STREAM_META)?;
            w.create_table(COUNTS)
        })?;
        let mut known = Known::default();
        let mut here = BTreeMap::new();
        let mut own: BTreeMap<String, String> = BTreeMap::new();
        let last = store.read(|r| {
            r.scan(STREAM_META, .., false, |k, v| {
                own.insert(k, v);
                Ok(true)
            })?;
            Ok(r.get(COUNTS, EVENTS_COUNT)?.unwrap_or(0))
        })?;
        let waiting = match &late_file {
            Some(file) => left_waiting(store, file, log_name.as_deref())?,
            None => VecDeque::new(),
        };
        // (With what still waits, as the last run knew it.)
        for (k, v) in waiting.iter().flat_map(|e| &e.also) {
            match v {
                Some(v) => own.insert(k.clone(), v.clone()),
                None => own.remove(k),
            };
        }
        for (k, v) in own {
            if let Some(k) = k.strip_prefix("outage/") {
                known.outages.insert(k.to_owned(), v.parse().unwrap_or(0));
            } else if let Some(fp) = k.strip_prefix("version/") {
                known.versions.insert(fp.to_owned(), v);
            } else if let Some(fp) = k.strip_prefix("here/") {
                let before = Connected {
                    before: true,
                    ..Connected::default()
                };
                here.insert(fp.to_owned(), before);
            } else if k == COMPAT_RANGE {
                known.range = range_of(&v);
            }
        }
        let left = !waiting.is_empty();
        let journal = Journal(Arc::new(Inner {
            store: store.clone(),
            newest: tokio::sync::watch::Sender::new(last),
            newest_now: Mutex::new(last),
            added: Condvar::new(),
            broker: Mutex::new(None),
            here: Mutex::new(here),
            known: Mutex::new(known),
            late: Mutex::new(Late {
                waiting,
                ..Late::default()
            }),
            late_writing: Mutex::new(()),
            late_file,
            late_file_failed: Mutex::new(false),
            #[cfg(test)]
            failing: Mutex::default(),
            #[cfg(test)]
            refusing: Mutex::default(),
            kept,
            page: page.max(1),
            opened: Instant::now(),
            back_within,
            log_name,
        }));
        if left {
            journal.logged(journal.write_late(None));
            journal.retry_late();
        }
        Ok(journal)
    }

    /// The broker each event is published on (`idn/site/events`) from now on.
    pub fn set_broker(&self, b: idn_mqtt::Broker) {
        *self.0.broker.lock_ok() = Some(b);
    }

    /// The broker let go of: the one who set it doesn't run after all. (Held here, its store
    /// stayed open, and no other broker could open it.)
    pub(crate) fn clear_broker(&self) {
        *self.0.broker.lock_ok() = None;
    }

    /// A handle that doesn't keep the journal (nor its store) open.
    pub(crate) fn downgrade(&self) -> WeakJournal {
        WeakJournal(Arc::downgrade(&self.0))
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

    /// A typed event (`event`, `level`, `text` and its fields) into the journal. The event
    /// as kept.
    pub fn emit(&self, name: &str, level: &str, text: &str, fields: Value) -> Value {
        self.add(idn_web::problems::event(name, level, text, fields))
    }

    /// [`add`](Self::add), for one who doesn't need the event as kept.
    pub fn put(&self, ev: Value) {
        self.add(ev);
    }

    /// The journal's own values `keys` removed.
    fn forget(&self, keys: Vec<String>) {
        if keys.is_empty() {
            return;
        }
        self.keep(Entry {
            ev: None,
            also: keys.into_iter().map(|k| (k, None)).collect(),
        });
    }

    /// The journal's own value `key` is `value` now, without an event: written as one is, once
    /// the store takes it. (Written past the events that waited, and lost when it failed: what
    /// it had been said of was said again after a restart.)
    fn remember(&self, key: String, value: String) {
        self.keep(Entry {
            ev: None,
            also: vec![(key, Some(value))],
        });
    }

    /// Adds an event (`event` names it) and publishes it on `idn/site/events` as it was
    /// kept: its number, id, times and typed fields completed ([`complete`]). One the store
    /// doesn't take now is logged, published without a number, and written once the store
    /// takes it ([`keep`](Self::keep)): an event is never worth stopping for.
    pub fn add(&self, ev: Value) -> Value {
        self.add_with(ev, Vec::new())
    }

    /// [`add`](Self::add), with the journal's own values that change in the same write.
    fn add_with(&self, ev: Value, also: Vec<Change>) -> Value {
        let ev = Some(bounded(complete(ev)));
        let ev = self.keep(Entry { ev, also }).ev.unwrap_or_default();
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

    /// Writes `e`, after what the store didn't take before it: as it was kept, its event with
    /// its number. One the store doesn't take is held in memory ([`LATE_MOST`] at most) and
    /// tried again, before the next one and by itself: whoever tells it goes by its having
    /// been told, and never tells it again. (A machine that went offline while the database
    /// was away stayed online for the application.) It keeps its `id`: one written by a try
    /// whose answer was lost is told apart by it.
    fn keep(&self, mut e: Entry) -> Entry {
        let behind = {
            let mut late = self.0.late.lock_ok();
            let behind = !late.waiting.is_empty();
            if behind {
                late.push(e.clone());
            }
            behind
        };
        if behind {
            self.logged(self.write_late(Some(&mut e)));
        } else {
            let r = self.write(std::slice::from_mut(&mut e));
            if self.logged(r).is_none() {
                self.0.late.lock_ok().push(e.clone());
            }
        }
        self.retry_late();
        e
    }

    /// Writes `list` in one transaction, each event given its number. Failed: none is
    /// written, and none has a number.
    fn write(&self, list: &mut [Entry]) -> io::Result<()> {
        let kept = self.0.kept;
        let r = self.store_answers().and_then(|()| {
            self.0.store.write(|w| {
                let before = w.get(COUNTS, EVENTS_COUNT)?.unwrap_or(0);
                let mut n = before;
                let held = w.get(COUNTS, EVENTS_BYTES)?.unwrap_or(0);
                let mut bytes_held = held;
                for e in list.iter_mut() {
                    for (k, v) in &e.also {
                        match v {
                            Some(v) => w.insert(STREAM_META, k.as_str(), v.as_str())?,
                            None => drop(w.remove(STREAM_META, k.as_str())?),
                        }
                    }
                    let Some(ev) = &mut e.ev else {
                        continue;
                    };
                    self.takes(ev)?;
                    n += 1;
                    ev["n"] = n.into();
                    let bytes = serde_json::to_vec(ev).map_err(idn_common::err::other)?;
                    w.insert(STREAM_EVENTS, &n, bytes.as_slice())?;
                    bytes_held += bytes.len() as u64;
                    if (n % 1000 == 0 && n > kept) || bytes_held > KEPT_BYTES {
                        bytes_held = trim(w, n, bytes_held, kept, KEPT_BYTES)?;
                    }
                }
                if bytes_held != held {
                    w.insert(COUNTS, EVENTS_BYTES, &bytes_held)?;
                }
                if n > before {
                    w.insert(COUNTS, EVENTS_COUNT, &n)?;
                }
                Ok((n > before).then_some(n))
            })
        });
        match r {
            Ok(newest) => {
                if let Some(n) = newest {
                    self.told(n);
                }
                Ok(())
            }
            Err(e) => {
                for one in list {
                    if let Some(o) = one.ev.as_mut().and_then(Value::as_object_mut) {
                        o.remove("n");
                    }
                }
                Err(e)
            }
        }
    }

    /// Whether the store is asked at all: a test has it fail.
    #[cfg(test)]
    fn store_answers(&self) -> io::Result<()> {
        match self.0.failing.lock_ok().pop_front() {
            Some(true) => Err(io::Error::other("the database is away")),
            _ => Ok(()),
        }
    }

    #[cfg(not(test))]
    fn store_answers(&self) -> io::Result<()> {
        Ok(())
    }

    /// Whether the store takes the event `ev`: a test has it refuse one.
    #[cfg(test)]
    fn takes(&self, ev: &Value) -> io::Result<()> {
        match *self.0.refusing.lock_ok() {
            Some(name) if ev["event"] == name => Err(io::Error::other("the event is refused")),
            _ => Ok(()),
        }
    }

    #[cfg(not(test))]
    fn takes(&self, _ev: &Value) -> io::Result<()> {
        Ok(())
    }

    /// One line of the journal's in the log.
    fn say(&self, what: &str) {
        self.0.say(what);
    }

    /// What a write gave; one that failed is said in the log.
    fn logged<T>(&self, r: io::Result<T>) -> Option<T> {
        r.map_err(|e| self.say(&e.to_string())).ok()
    }

    /// Number `n` is the newest now: the readers waiting told.
    fn told(&self, n: u64) {
        self.0.newest.send_replace(n);
        let mut g = self.0.newest_now.lock_ok();
        *g = (*g).max(n);
        drop(g);
        self.0.added.notify_all();
    }
}

/// A [`Journal`] that isn't kept open by this.
#[derive(Clone)]
pub(crate) struct WeakJournal(Weak<Inner>);

impl WeakJournal {
    /// The journal, while it is open.
    pub(crate) fn upgrade(&self) -> Option<Journal> {
        self.0.upgrade().map(Journal)
    }
}

/// The oldest events gone, in the write `w`: those before the newest `kept`, and as many more
/// as leave `most` bytes at most of the `held` there are (a little under, so that not every
/// write trims). The bytes left; the newest, `newest`, always stays.
fn trim(w: &idn_store::Write<'_>, newest: u64, held: u64, kept: u64, most: u64) -> io::Result<u64> {
    let by_number = newest.saturating_sub(kept);
    let aim = if held > most { most - most / 16 } else { most };
    let (mut left, mut upto) = (held, 0);
    'rows: loop {
        let rows = w.range(STREAM_EVENTS, upto + 1..newest, ROWS)?;
        if rows.is_empty() {
            break;
        }
        for (n, v) in rows {
            if n > by_number && left <= aim {
                break 'rows;
            }
            left = left.saturating_sub(v.len() as u64);
            upto = n;
        }
    }
    if upto > 0 {
        w.remove_range(STREAM_EVENTS, ..=upto)?;
    }
    Ok(left)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(super) const BACK_WITHIN: Duration = Duration::from_secs(BACK_WITHIN_DEFAULT_S);

    pub(super) fn journal(kept: u64, page: usize) -> (idn_common::testing::TempDir, Journal) {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        (
            dir,
            Journal::open_with(&store, kept, page, BACK_WITHIN, None).unwrap(),
        )
    }

    /// The oldest events go past the bytes kept, as past the number; the newest stays.
    #[test]
    fn events_are_kept_by_bytes_too() {
        let (_d, j) = journal(1000, 500);
        for i in 0..100 {
            j.add(json!({"event": "note", "i": i, "value": "x".repeat(1000)}));
        }
        let store = &j.0.store;
        let held = || {
            let rows = store.read(|r| r.range(STREAM_EVENTS, .., 1000)).unwrap();
            let bytes: usize = rows.iter().map(|(_, v)| v.len()).sum();
            (rows.len(), bytes as u64)
        };
        let counted = store.read(|r| r.get(COUNTS, EVENTS_BYTES)).unwrap();
        assert_eq!(counted, Some(held().1), "counted as they are");
        let before = held().1;
        let left = store.write(|w| trim(w, 100, before, 1000, 32_000)).unwrap();
        let (rows, bytes) = held();
        assert!(left == bytes && bytes <= 32_000 && rows > 10, "{rows}");
        let left = store.write(|w| trim(w, 100, bytes, 5, 32_000)).unwrap();
        assert_eq!((held().0, held().1), (5, left));
        store.write(|w| trim(w, 100, left, 5, 1)).unwrap();
        assert_eq!(held().0, 1, "the newest");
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

    /// The next answers of the store: whether each write or read fails.
    pub(super) fn fails(j: &Journal, next: &[bool]) {
        *j.0.failing.lock_ok() = next.iter().copied().collect();
    }

    /// The number goes on across a reopen (the events are on the store).
    #[test]
    fn numbers_survive_a_reopen() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-reopen");
        let path = dir.join("site.redb");
        {
            let store = idn_store::Store::open_redb(&path).unwrap();
            let j =
                Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
            j.put(json!({"event": "a"}));
        }
        let store = idn_store::Store::open_redb(&path).unwrap();
        let j = Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        assert_eq!(j.last(), 1);
        assert_eq!(j.add(json!({"event": "b"}))["n"], 2);
    }

    /// The names of the journal's events, oldest first.
    pub(super) fn names(j: &Journal) -> Vec<String> {
        j.after(0, 1000)
            .unwrap()
            .iter()
            .map(|e| e["event"].as_str().unwrap_or("").to_owned())
            .collect()
    }
}
