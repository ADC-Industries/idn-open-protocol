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
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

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

/// The most of them written in one transaction.
const LATE_BATCH: usize = 200;

/// How long the store is left alone before what it didn't take is tried again.
const LATE_RETRY: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });

/// The longest [`Journal::wait`] pauses after a read that failed, before it answers.
const READ_PAUSE: Duration = Duration::from_millis(250);

/// The events of a machine that the Site Manager tells itself: the machine's own word of
/// the same thing stays on the machine.
const TOLD_BY_THE_SITE: &[&str] = &[
    "join_denied",
    "join_code_expired",
    "join_code_burned",
    "join_code_wrong",
    "join_passphrase_wrong",
];

/// The events of a machine whose fields are kept exactly as the machine gave them.
const AS_GIVEN: &[&str] = &["site_switched", "too_many_sites", "site_revoked"];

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

/// Where [`STREAM_META`] keeps the machine versions the Site Manager works with: the oldest
/// version and the newest series, `0.4.0 0.4`.
const COMPAT_RANGE: &str = "compat_range";

/// The range as [`COMPAT_RANGE`] keeps it.
fn range_text(r: &compat::Range) -> String {
    format!(
        "{} {}.{}",
        r.min_text(),
        r.newest_series.0,
        r.newest_series.1
    )
}

/// The range [`range_text`] wrote; `None`: not one.
fn range_of(text: &str) -> Option<compat::Range> {
    let (min, newest) = text.split_once(' ')?;
    let (major, minor, _) = compat::parse(newest)?;
    Some(compat::Range {
        min: compat::parse(min)?,
        newest_series: (major, minor),
    })
}

/// Where [`STREAM_META`] keeps that the machine `fp` was told `online`.
fn here_key(fp: &str) -> String {
    format!("here/{fp}")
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

/// The entries a program left in `file` as it ended ([`LATE_FILE`]), without those `store` has
/// after all (it ended between their write and the file's): they are written in order, so all
/// up to the last one there. A file that can't be read is said, and none.
fn left_waiting(
    store: &idn_store::Store,
    file: &Path,
    log_name: Option<&str>,
) -> io::Result<VecDeque<Entry>> {
    let mut left: VecDeque<Entry> = match idn_common::fsutil::load_json(file) {
        Ok(l) => l.unwrap_or_default(),
        Err(e) => {
            crate::link::server::log_as(
                log_name,
                &format!("site manager: event journal: events kept as the store was away: {e}"),
            );
            return Ok(VecDeque::new());
        }
    };
    if left.is_empty() {
        return Ok(left);
    }
    let ids: BTreeSet<String> = store
        .read(|r| r.range_rev(STREAM_EVENTS, .., LATE_MOST))?
        .iter()
        .filter_map(|(_, v)| serde_json::from_slice::<Value>(v).ok())
        .filter_map(|v| v["id"].as_str().map(str::to_owned))
        .collect();
    let there = |e: &Entry| {
        let id = e.ev.as_ref().and_then(|v| v["id"].as_str());
        id.is_some_and(|id| ids.contains(id))
    };
    if let Some(last) = left.iter().rposition(there) {
        left.drain(..=last);
    }
    if left.is_empty() {
        let _ = std::fs::remove_file(file);
    }
    Ok(left)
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

impl Drop for Inner {
    fn drop(&mut self) {
        self.spill();
    }
}

impl Inner {
    /// What waits for the store written to [`LATE_FILE`], when it isn't there as it is; with
    /// nothing waiting the file goes. A request's payload isn't written there: the sender's
    /// own words, which may be secret (its event says `payload_hidden`).
    fn spill(&self) {
        let Some(file) = &self.late_file else {
            return;
        };
        let mut failed = self.late_file_failed.lock_ok();
        let mut list: Vec<Entry> = {
            let mut late = self.late.lock_ok();
            if !std::mem::take(&mut late.unsaved) {
                return;
            }
            let over = late.waiting.len().saturating_sub(LATE_MOST);
            late.waiting.iter().skip(over).cloned().collect()
        };
        let r = if list.is_empty() {
            match std::fs::remove_file(file) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        } else {
            for ev in list.iter_mut().filter_map(|e| e.ev.as_mut()) {
                without_payload(ev);
            }
            serde_json::to_vec(&list)
                .map_err(idn_common::err::other)
                .and_then(|b| idn_common::fsutil::write_private(file, &b))
        };
        if let Err(e) = &r {
            self.late.lock_ok().unsaved = true;
            if !*failed {
                self.say(&format!("{LATE_FILE}: {e}"));
            }
        }
        *failed = r.is_err();
    }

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

    /// The machine `fp` is connected (`now`) or not on its `way`: `ev`, its `online` or
    /// `offline`, is written with its first connection and when its last is gone, whatever
    /// the way; one told `online` before a restart isn't again. Whether it was.
    ///
    /// Nothing is written of a machine no longer `on_site`, asked while the machines are
    /// held: what marks one gone (its certificate, its record) is done before
    /// [`gone`](Self::gone), so however late this is told, the machine isn't put back
    /// after its `revoked` or `left`.
    pub(crate) fn connected(
        &self,
        fp: &str,
        way: Way,
        now: bool,
        on_site: impl FnOnce() -> bool,
        ev: impl FnOnce() -> Value,
    ) -> bool {
        let mut here = self.0.here.lock_ok();
        let mut c = here.get(fp).copied().unwrap_or_default();
        let was = c.told();
        match way {
            Way::Trust => c.trust = now,
            Way::Link => c.link = now,
        }
        c.before &= !now;
        let is = c.told();
        if was == is {
            if is {
                here.insert(fp.to_owned(), c);
            }
            return false;
        }
        let kept_as = here_key(fp);
        if !on_site() {
            if here.remove(fp).is_some() {
                self.forget(vec![kept_as]);
            }
            return false;
        }
        if is {
            here.insert(fp.to_owned(), c);
            let at = idn_common::epoch::secs().to_string();
            self.add_with(ev(), vec![(kept_as, Some(at))]);
        } else {
            here.remove(fp);
            self.add_with(ev(), vec![(kept_as, None)]);
        }
        true
    }

    /// How long until the machines connected before this start should be back; zero: past.
    pub(crate) fn back_in(&self) -> Duration {
        self.0.back_within.saturating_sub(self.0.opened.elapsed())
    }

    /// The machines told `online` before this start that haven't come back in the time they
    /// have: each told by its `offline` (`ev`, of its fingerprint) once, one no longer
    /// `on_site` let go without. Those told, by fingerprint; none before that time.
    pub(crate) fn not_back(
        &self,
        on_site: impl Fn(&str) -> bool,
        ev: impl Fn(&str) -> Value,
    ) -> Vec<String> {
        if !self.back_in().is_zero() {
            return Vec::new();
        }
        let mut here = self.0.here.lock_ok();
        let mut away: Vec<String> = here
            .iter()
            .filter(|(_, c)| c.before)
            .map(|(fp, _)| fp.clone())
            .collect();
        away.retain(|fp| {
            here.remove(fp);
            let kept_as = here_key(fp);
            if !on_site(fp) {
                self.forget(vec![kept_as]);
                return false;
            }
            self.add_with(ev(fp), vec![(kept_as, None)]);
            true
        });
        away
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

    /// The trust connections of the machines `member` doesn't know (gone from the site) let
    /// go of, without an event: their `left` or `revoked` says it.
    pub(crate) fn only_members(&self, member: impl Fn(&str) -> bool) {
        let mut let_go = Vec::new();
        let mut here = self.0.here.lock_ok();
        here.retain(|fp, c| {
            if (c.trust || c.before) && !member(fp) {
                (c.trust, c.before) = (false, false);
            }
            if !c.told() {
                let_go.push(here_key(fp));
            }
            c.told()
        });
        self.forget(let_go);
    }

    /// The machine `fp` is gone from the site (revoked, left): its connections, outages and
    /// version are forgotten, without an event.
    pub(crate) fn gone(&self, fp: &str) {
        let mut here = self.0.here.lock_ok();
        let was_here = here.remove(fp).is_some();
        let of_it = format!("/{fp}");
        let mut known = self.0.known.lock_ok();
        let mut keys: Vec<String> = known
            .outages
            .keys()
            .filter(|k| k.ends_with(&of_it))
            .map(|k| format!("outage/{k}"))
            .collect();
        if known.versions.contains_key(fp) {
            keys.push(format!("version/{fp}"));
        }
        if was_here {
            keys.push(here_key(fp));
        }
        known.outages.retain(|k, _| !k.ends_with(&of_it));
        known.versions.remove(fp);
        self.forget(keys);
    }

    /// The start of an outage, or its end (`over: true`), that more than one side tells
    /// (the machine and site monitoring): the first start is kept, and the first end after
    /// it; the others say the same thing. Known by its `event` and `fingerprint`, across a
    /// restart too. Whether it was kept.
    pub(crate) fn outage(&self, ev: Value) -> bool {
        let over = ev["over"] == true;
        let key = format!(
            "{}/{}",
            ev["event"].as_str().unwrap_or(""),
            ev["fingerprint"].as_str().unwrap_or("")
        );
        let mut known = self.0.known.lock_ok();
        if known.outages.contains_key(&key) != over {
            return false;
        }
        let now = idn_common::epoch::secs();
        let kept_as = format!("outage/{key}");
        self.add_with(ev, vec![(kept_as, (!over).then(|| now.to_string()))]);
        if over {
            known.outages.remove(&key);
        } else {
            known.outages.insert(key, now);
        }
        true
    }

    /// `ev`, the refusal ([`JOIN_REFUSED`]) of a denied machine that asked to join: the first
    /// is kept, across a restart too, those after it aren't (a machine left switched on asks
    /// every few seconds) until it is denied no more ([`let_in`](Self::let_in)) or
    /// [`REFUSED_AGAIN_S`] passed. Whether it was kept.
    pub(crate) fn refused(&self, ev: Value) -> bool {
        let key = format!(
            "{JOIN_REFUSED}/{}",
            ev["fingerprint"].as_str().unwrap_or("")
        );
        let now = idn_common::epoch::secs();
        let mut known = self.0.known.lock_ok();
        let told = known.outages.get(&key);
        if told.is_some_and(|at| now.saturating_sub(*at) < REFUSED_AGAIN_S) {
            return false;
        }
        let kept_as = format!("outage/{key}");
        self.add_with(ev, vec![(kept_as, Some(now.to_string()))]);
        known.outages.insert(key, now);
        true
    }

    /// The machines `denied` no more (cleared, and so free to join) are let go of: a refusal
    /// after this is told again.
    pub(crate) fn let_in(&self, denied: impl Fn(&str) -> bool) {
        let mut known = self.0.known.lock_ok();
        let mut over = Vec::new();
        known.outages.retain(|k, _| {
            let of = k
                .strip_prefix(JOIN_REFUSED)
                .and_then(|k| k.strip_prefix('/'));
            let keep = of.is_none_or(&denied);
            if !keep {
                over.push(format!("outage/{k}"));
            }
            keep
        });
        self.forget(over);
    }

    /// The machines (fingerprints) whose outage `event` was told at least `secs` ago and
    /// isn't over.
    pub(crate) fn out_for(&self, event: &str, secs: u64) -> Vec<String> {
        let now = idn_common::epoch::secs();
        self.0
            .known
            .lock_ok()
            .outages
            .iter()
            .filter(|(_, at)| now.saturating_sub(**at) >= secs)
            .filter_map(|(k, _)| k.strip_prefix(event)?.strip_prefix('/'))
            .map(str::to_owned)
            .collect()
    }

    /// The machine `fp` runs `version` now: the one it had before when that is another
    /// (empty: none seen yet), else `None`. Remembered, across a restart too.
    pub(crate) fn machine_version(&self, fp: &str, version: &str) -> Option<String> {
        let mut known = self.0.known.lock_ok();
        if known.versions.get(fp).is_some_and(|v| v == version) {
            return None;
        }
        self.remember(format!("version/{fp}"), version.to_owned());
        let was = known.versions.insert(fp.to_owned(), version.to_owned());
        Some(was.unwrap_or_default())
    }

    /// The version the machine `fp` was last seen with ([`Self::machine_version`]).
    pub(crate) fn version_of(&self, fp: &str) -> Option<String> {
        self.0.known.lock_ok().versions.get(fp).cloned()
    }

    /// The machine versions the Site Manager worked with when it last ran, when they aren't
    /// `now`'s: it was updated, and a machine's compatibility may be another though the
    /// machine is as it was. `None`: the same, or none kept yet (a first start).
    pub(crate) fn range_before(&self, now: &compat::Range) -> Option<compat::Range> {
        self.0.known.lock_ok().range.filter(|r| r != now)
    }

    /// The machine versions the Site Manager works with now, remembered for its next
    /// starts: called once what changed since [`Self::range_before`] is told.
    pub(crate) fn range_seen(&self, now: &compat::Range) {
        let mut known = self.0.known.lock_ok();
        if known.range.as_ref() == Some(now) {
            return;
        }
        self.remember(COMPAT_RANGE.to_owned(), range_text(now));
        known.range = Some(*now);
    }

    /// A machine's alert as its Node passed it on: its typed event with the `fingerprint`,
    /// the `app` that raised it and the machine's `name` (unless the event has a `name` of
    /// its own, a storage location's); one without a name is a `note`.
    pub(crate) fn machine_alert(&self, a: idn_authority::MachineAlert, name: &str) {
        if TOLD_BY_THE_SITE.contains(&a.event.as_str()) {
            return;
        }
        let what = if a.event.is_empty() {
            "note"
        } else {
            a.event.as_str()
        };
        let mut f = a.detail;
        f["fingerprint"] = a.fingerprint.as_str().into();
        f["app"] = a.app.as_str().into();
        if a.at > 0 {
            f["at"] = a.at.into();
        }
        if !name.is_empty() && f.get("name").is_none() && !AS_GIVEN.contains(&what) {
            f["name"] = name.into();
        }
        let level = if a.level.is_empty() {
            "info"
        } else {
            a.level.as_str()
        };
        let ev = idn_web::problems::event(what, level, &a.text, f);
        if what == CLOCK_UNLOCKED {
            self.outage(ev);
        } else {
            self.add(ev);
        }
    }

    /// The machines' alerts that reach `a` go into this journal from now on (those that
    /// came before too), as long as it is open.
    pub(crate) fn take_alerts(&self, a: &idn_authority::Authority) {
        let (journal, site) = (self.downgrade(), a.downgrade());
        a.set_alerts(move |alert| {
            if let (Some(j), Some(a)) = (journal.upgrade(), site.upgrade()) {
                let name = crate::machines::name_on_site(&a, &alert.fingerprint, None);
                j.machine_alert(alert, &name);
            }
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

    /// Whether the store takes a write at all now: the count written as it is.
    fn takes_writes(&self) -> io::Result<()> {
        self.store_answers()?;
        self.0.store.write(|w| {
            let n = w.get(COUNTS, EVENTS_COUNT)?.unwrap_or(0);
            w.insert(COUNTS, EVENTS_COUNT, &n)
        })
    }

    /// Writes `batch`, the first of what waits, one by one, after it failed whole with `why`:
    /// those written. One the store refuses twice while it takes other writes is dropped, and
    /// said. (It held back every event after it, until the oldest were lost.) `Err`: the store
    /// takes nothing now; what isn't written waits on. For the one who holds `late_writing`.
    fn write_each(&self, batch: Vec<Entry>, why: io::Error) -> io::Result<Vec<Entry>> {
        if self.takes_writes().is_err() {
            return Err(why);
        }
        let mut written = Vec::with_capacity(batch.len());
        for mut e in batch {
            let mut r = self.write(std::slice::from_mut(&mut e));
            if r.is_err() {
                // (Once more, the store seen to answer: it may have been away for a moment.)
                self.takes_writes()?;
                r = self.write(std::slice::from_mut(&mut e));
            }
            if let Err(why) = r {
                self.takes_writes()?;
                let ev = e.ev.as_ref();
                let what = |k: &str| ev.and_then(|v| v[k].as_str()).unwrap_or("-");
                self.say(&format!(
                    "an event the store refuses is left out ({}, id {}): {why}",
                    what("event"),
                    what("id")
                ));
            } else {
                written.push(e);
            }
            let mut late = self.0.late.lock_ok();
            late.waiting.pop_front();
            late.unsaved = true;
        }
        Ok(written)
    }

    /// Writes what the store didn't take before, oldest first, as far as it takes it now
    /// (one it refuses by itself left out, [`write_each`](Self::write_each)); `mine`, when it is among them, as it was kept. Nothing while another thread does so.
    fn write_late(&self, mut mine: Option<&mut Entry>) -> io::Result<()> {
        let Some(_one) = self.0.late_writing.try_lock_ok() else {
            return Ok(());
        };
        loop {
            let (mut batch, lost) = {
                let mut late = self.0.late.lock_ok();
                let lost = late.waiting.len().saturating_sub(LATE_MOST);
                late.waiting.drain(..lost);
                late.unsaved |= lost > 0;
                let batch: Vec<Entry> = late.waiting.iter().take(LATE_BATCH).cloned().collect();
                (batch, lost)
            };
            if lost > 0 {
                self.say(&format!(
                    "{lost} events lost: the store has taken none for too long"
                ));
            }
            if batch.is_empty() {
                self.0.spill();
                return Ok(());
            }
            // (Only added to meanwhile, at the end: this thread alone takes away.)
            match self.write(&mut batch) {
                Ok(()) => {
                    let mut late = self.0.late.lock_ok();
                    late.waiting.drain(..batch.len());
                    late.unsaved = true;
                }
                Err(why) => batch = self.write_each(batch, why)?,
            }
            if !batch.is_empty() {
                self.say(&format!(
                    "the store takes events again: {} written late",
                    batch.len()
                ));
            }
            if let Some(mine) = mine.as_deref_mut()
                && let Some(ev) = &mut mine.ev
                && let Some(kept) = batch
                    .into_iter()
                    .filter_map(|e| e.ev)
                    .find(|k| k["id"] == ev["id"])
            {
                *ev = kept;
            }
        }
    }

    /// A thread that tries what the store didn't take again every [`LATE_RETRY`] until it is
    /// written: a quiet site has no next event to bring it along. Nothing when there is
    /// none, or one does so already. It doesn't keep the journal open. Before each wait what
    /// is left is put on the disk ([`Inner::spill`]).
    fn retry_late(&self) {
        {
            let mut late = self.0.late.lock_ok();
            if late.retrying || late.waiting.is_empty() {
                return;
            }
            late.retrying = true;
        }
        let weak = self.downgrade();
        let started = std::thread::Builder::new()
            .name("idn-sm-journal".into())
            .spawn(move || {
                loop {
                    let Some(j) = weak.upgrade() else {
                        return;
                    };
                    j.0.spill();
                    drop(j);
                    std::thread::sleep(LATE_RETRY);
                    let Some(j) = weak.upgrade() else {
                        return;
                    };
                    // (Its failure was said as the event came.)
                    let _ = j.write_late(None);
                    let mut late = j.0.late.lock_ok();
                    if late.waiting.is_empty() {
                        late.retrying = false;
                        return;
                    }
                }
            });
        if started.is_err() {
            // (The next event tries again.)
            self.0.late.lock_ok().retrying = false;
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

    /// The newest event's number (0: none yet).
    pub fn last(&self) -> u64 {
        *self.0.newest_now.lock_ok()
    }

    /// Changes as events are added (the newest number).
    pub fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.newest.subscribe()
    }

    /// Events after `after`, at most `n` and some MiB ([`PAGE_BYTES`]), oldest first: every
    /// one, for a reader that keeps its own place (the application's stream, `GET
    /// /api/events`) and goes on from the last while it isn't the newest.
    pub fn after(&self, after: u64, n: usize) -> io::Result<Vec<Value>> {
        let rows = self.0.store.read(|r| events_page(r, after, u64::MAX, n))?;
        Ok(rows
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect())
    }

    /// The newest `n` events, newest first (`GET /api/v1/events/recent`).
    pub fn newest(&self, n: usize) -> Vec<Value> {
        let read = self.0.store.read(|r| {
            let (mut out, mut bytes) = (Vec::new(), 0);
            let mut before = u64::MAX;
            while out.len() < n && bytes < PAGE_BYTES {
                let most = ROWS.min(n - out.len());
                let rows = r.range_rev(STREAM_EVENTS, ..before, most)?;
                let more = rows.len() == most;
                for (k, v) in rows {
                    before = k;
                    bytes += v.len();
                    out.push((k, v));
                    if bytes >= PAGE_BYTES {
                        break;
                    }
                }
                if !more {
                    break;
                }
            }
            Ok(out)
        });
        read.unwrap_or_default()
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect()
    }

    /// For a reader that follows the newest (a push channel, a host): the events after
    /// place `seq`, oldest first, each with its number; the place to ask from next; and
    /// whether some after `seq` were skipped (more than a page behind, or `seq` past the
    /// newest: a store put back): the reader then reads the whole state again. While the
    /// store can't be read: none, and `seq` to ask from again. (The place moved on to the
    /// newest, past events the reader never got.)
    pub fn since(&self, seq: u64) -> Page {
        self.read_since(seq).unwrap_or((Vec::new(), seq, false))
    }

    /// [`since`](Self::since); `Err`: the store can't be read now.
    fn read_since(&self, seq: u64) -> io::Result<Page> {
        let last = self.last();
        let page = self.0.page as u64;
        let (from, missed) = if seq > last || last - seq > page {
            (last.saturating_sub(page), true)
        } else {
            (seq, false)
        };
        self.store_answers()?;
        let rows = self
            .0
            .store
            .read(|r| events_page(r, from, last, self.0.page))?;
        // The oldest kept may be past `seq + 1` (pruned): missed too.
        let gap = rows.first().is_some_and(|(n, _)| *n > from + 1) && from < last;
        let list: Vec<(u64, Value)> = rows
            .into_iter()
            .filter_map(|(n, v)| Some((n, serde_json::from_slice(&v).ok()?)))
            .collect();
        let next = list.last().map_or(last.max(from), |(n, _)| *n);
        Ok((list, next, missed || gap))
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
        self.read_since(seq).unwrap_or_else(|_| {
            // (A moment's pause: a reader that asks again at once doesn't spin.)
            let left = end.saturating_duration_since(Instant::now());
            std::thread::sleep(left.min(READ_PAUSE));
            (Vec::new(), seq, false)
        })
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

/// A [`Journal`] that isn't kept open by this.
#[derive(Clone)]
pub(crate) struct WeakJournal(Weak<Inner>);

impl WeakJournal {
    /// The journal, while it is open.
    pub(crate) fn upgrade(&self) -> Option<Journal> {
        self.0.upgrade().map(Journal)
    }
}

/// What happened to a machine as the site tells it, whichever side saw it: `online`,
/// `offline`, `joined`, `left` or `revoked` (`what`) of the machine `fp`, with its `name`
/// for people and its level as an MQTT topic (`topic`).
pub(crate) fn machine_event(what: &str, fp: &str, name: &str, topic: Option<&str>) -> Value {
    let who = if name.is_empty() {
        fp.get(..16).unwrap_or(fp)
    } else {
        name
    };
    let (level, said) = match what {
        "online" => ("ok", "is connected"),
        "offline" => ("warning", "lost its connection"),
        "joined" => ("ok", "joined the site"),
        "left" => ("info", "left the site"),
        "revoked" => ("warning", "was removed from the site"),
        other => ("info", other),
    };
    serde_json::json!({
        "event": what, "level": level, "text": format!("{who} {said}"),
        "fingerprint": fp, "machine": topic, "name": (!name.is_empty()).then_some(name),
    })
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

/// The events after `after` up to `last`, oldest first: at most `n`, and no further than the
/// one that takes them past [`PAGE_BYTES`].
fn events_page(
    r: &idn_store::Read<'_>,
    after: u64,
    last: u64,
    n: usize,
) -> io::Result<Vec<(u64, Vec<u8>)>> {
    let (mut out, mut from, mut bytes) = (Vec::new(), after, 0);
    while out.len() < n && from < last {
        let most = ROWS.min(n - out.len());
        let rows = r.range(STREAM_EVENTS, from + 1..=last, most)?;
        let more = rows.len() == most;
        for (k, v) in rows {
            from = k;
            bytes += v.len();
            out.push((k, v));
            if bytes >= PAGE_BYTES {
                return Ok(out);
            }
        }
        if !more {
            break;
        }
    }
    Ok(out)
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

/// `ev` within [`EVENT_MOST`] as it is kept: a larger one loses its largest fields, long texts
/// cut and the rest left out, and says so (`cut: true`). (An event may carry what a machine
/// sent.)
fn bounded(mut ev: Value) -> Value {
    let size = |v: &Value| v.to_string().len();
    let mut left = size(&ev);
    if left <= EVENT_MOST {
        return ev;
    }
    if let Some(o) = ev.as_object_mut() {
        let mut fields: Vec<(usize, String)> =
            o.iter().map(|(k, v)| (size(v), k.clone())).collect();
        fields.sort();
        while left > EVENT_MOST
            && let Some((bytes, k)) = fields.pop()
        {
            left = left.saturating_sub(bytes);
            match o.get_mut(&k) {
                Some(Value::String(s)) => *s = s.chars().take(256).collect(),
                _ => drop(o.remove(&k)),
            }
        }
        o.insert("cut".into(), true.into());
    }
    ev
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

    const BACK_WITHIN: Duration = Duration::from_secs(BACK_WITHIN_DEFAULT_S);

    fn journal(kept: u64, page: usize) -> (idn_common::testing::TempDir, Journal) {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        (
            dir,
            Journal::open_with(&store, kept, page, BACK_WITHIN, None).unwrap(),
        )
    }

    /// Large events are read a few at a time, by every reader, none skipped; one too large is
    /// kept without what made it so.
    #[test]
    fn large_events_are_read_a_few_at_a_time() {
        let (_d, j) = journal(1000, 500);
        let large = "x".repeat(200 << 10);
        for i in 0..100 {
            j.add(json!({"event": "note", "i": i, "value": large}));
        }
        let (mut after, mut reads) = (0, 0);
        while after < j.last() {
            let got = j.after(after, 256).unwrap();
            assert!(!got.is_empty() && got.len() < 50, "{}", got.len());
            assert_eq!(got[0]["n"], after + 1, "none skipped");
            after = got.last().unwrap()["n"].as_u64().unwrap();
            reads += 1;
        }
        assert!(reads > 2);
        let (list, next, missed) = j.since(0);
        assert!(list.len() < 50 && next == list.len() as u64 && !missed);
        let newest = j.newest(100);
        assert!(newest.len() < 50 && newest[0]["i"] == 99);
        let huge = "x".repeat(1 << 20);
        let kept = j.add(json!({"event": "note", "name": huge, "value": [huge], "i": 1}));
        assert!(kept.to_string().len() < EVENT_MOST);
        assert!(kept["cut"] == true && kept["i"] == 1 && kept["event"] == "note");
        assert!(kept["value"].is_null() && kept["name"].as_str().unwrap().len() == 256);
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

    /// The next answers of the store: whether each write or read fails.
    fn fails(j: &Journal, next: &[bool]) {
        *j.0.failing.lock_ok() = next.iter().copied().collect();
    }

    /// An event the store doesn't take is written before the next one, in order and with the
    /// `id` it had; what the journal knows of the machine goes with it.
    #[test]
    fn an_event_the_store_didnt_take_is_written_before_the_next() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-late");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let j = open();
        let set = |on: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, "ab", "Lobby", None);
            j.connected("ab", Way::Link, on, || true, ev)
        };
        // (Its own tries kept out of the way: only the next event brings it along.)
        j.0.late.lock_ok().retrying = true;
        assert!(set(true));
        // (Not for the offline, nor for the next event, nor asked whether it takes anything.)
        fails(&j, &[true, true, true]);
        assert!(set(false));
        let lost = j.add(json!({"event": "a"}));
        assert!(lost.get("n").is_none(), "not kept yet: no number");
        assert_eq!(names(&j), ["online"]);
        assert_eq!(j.add(json!({"event": "b"}))["n"], 4);
        assert_eq!(names(&j), ["online", "offline", "a", "b"]);
        let all = j.after(0, 10).unwrap();
        assert_eq!(all[2]["id"], lost["id"]);
        assert_eq!(all[2]["n"], 3);
        assert_eq!(j.last(), 4);
        assert!(j.0.late.lock_ok().waiting.is_empty());
        // Known as offline in the store too.
        assert!(open().0.here.lock_ok().is_empty());
    }

    /// An event the store refuses each time holds back none after it: it is left out, the
    /// others written in order; a store that is away for a moment loses none.
    #[test]
    fn an_event_the_store_refuses_holds_back_no_other() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        // (Its own tries kept out of the way: only the next event brings it along.)
        j.0.late.lock_ok().retrying = true;
        *j.0.refusing.lock_ok() = Some("bad");
        assert!(j.add(json!({"event": "bad"})).get("n").is_none());
        assert_eq!(j.add(json!({"event": "a"}))["n"], 1);
        assert!(j.0.late.lock_ok().waiting.is_empty());
        // Between two others, and the last one: it has no number.
        fails(&j, &[true]);
        j.add(json!({"event": "b"}));
        assert!(j.add(json!({"event": "bad"})).get("n").is_none());
        assert_eq!(j.add(json!({"event": "c"}))["n"], 3);
        assert_eq!(names(&j), ["a", "b", "c"]);
        // Away: the write, the batch; there again; away once for the entry alone.
        fails(&j, &[true, true, false, true]);
        j.add(json!({"event": "d"}));
        assert_eq!(j.add(json!({"event": "e"}))["n"], 5);
        assert_eq!(names(&j), ["a", "b", "c", "d", "e"]);
        assert!(j.0.late.lock_ok().waiting.is_empty());
    }

    /// A machine's version and the versions this Site Manager works with wait for the store as
    /// an event does, in their place among the events.
    #[test]
    fn a_version_the_store_didnt_take_is_remembered() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-late-version");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let range = compat::Range {
            min: (0, 3, 2),
            newest_series: (0, 3),
        };
        let j = open();
        // (Its own tries kept out of the way: only the next event brings them along.)
        j.0.late.lock_ok().retrying = true;
        fails(&j, &[true, true, true]);
        assert_eq!(j.machine_version("ab", "0.4.1").as_deref(), Some(""));
        j.range_seen(&range);
        assert_eq!(j.0.late.lock_ok().waiting.len(), 2);
        assert_eq!(open().version_of("ab"), None);
        assert_eq!(j.add(json!({"event": "a"}))["n"], 1);
        assert!(j.0.late.lock_ok().waiting.is_empty());
        let j = open();
        assert_eq!(j.machine_version("ab", "0.4.1"), None);
        let other = compat::Range {
            min: (0, 4, 2),
            newest_series: (0, 4),
        };
        assert_eq!(j.range_before(&other), Some(range));
    }

    /// What the store didn't take is written by the next start, in order and once, when the
    /// program ends before: what was known of the machines with it, a request's payload left
    /// out. A file that can't be read stops nothing.
    #[test]
    fn what_waits_for_the_store_outlives_the_program() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-late-file");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let file = dir.join(LATE_FILE);
        let open = || Journal::open(&store, &dir, None).unwrap();
        let j = open();
        // (Its own tries kept out of the way.)
        j.0.late.lock_ok().retrying = true;
        let set = |j: &Journal, on: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, "ab", "Lobby", None);
            j.connected("ab", Way::Link, on, || true, ev)
        };
        assert!(set(&j, true));
        assert!(!file.exists());
        fails(&j, &[true; 16]);
        assert!(set(&j, false));
        assert_eq!(j.machine_version("ab", "0.4.1").as_deref(), Some(""));
        let late = j.add(json!({"event": "request", "payload": {"pin": "very-secret"}}));
        drop(j);
        let kept = std::fs::read(&file).expect("kept as it ends");
        assert!(!String::from_utf8_lossy(&kept).contains("very-secret"));

        let j = open();
        assert_eq!(names(&j), ["online", "offline", "request"]);
        let all = j.after(0, 10).unwrap();
        assert_eq!((&all[2]["id"], &all[2]["n"]), (&late["id"], &json!(3)));
        assert_eq!(all[2]["payload_hidden"], true);
        assert!(!file.exists(), "written: gone");
        assert!(j.0.here.lock_ok().is_empty(), "known as offline");
        assert_eq!(j.version_of("ab").as_deref(), Some("0.4.1"));
        assert!(set(&j, true));
        drop(j);

        // Ended between the write and the file's removal: written once all the same, and
        // what changed since stands.
        std::fs::write(&file, &kept).unwrap();
        let j = open();
        assert_eq!(names(&j), ["online", "offline", "request", "online"]);
        assert!(!file.exists());
        assert!(j.0.here.lock_ok().contains_key("ab"));
        drop(j);

        std::fs::write(&file, b"[{").unwrap();
        assert_eq!(open().last(), 4);
        assert!(!file.exists(), "set aside");
    }

    /// While the store stays away what waits is put on the disk by itself, not only as the
    /// program ends in order; it goes from there once written.
    #[test]
    fn what_waits_is_put_on_the_disk_at_once() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-late-disk");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let file = dir.join(LATE_FILE);
        let j = Journal::open(&store, &dir, None).unwrap();
        fails(&j, &[true; 10_000]);
        j.put(json!({"event": "a"}));
        let within = Duration::from_secs(20);
        assert!(idn_common::testing::wait_until(within, || file.exists()));
        fails(&j, &[]);
        assert!(idn_common::testing::wait_until(within, || !file.exists()));
        assert_eq!(names(&j), ["a"]);
    }

    /// With no next event, what the store didn't take is written all the same.
    #[test]
    fn a_quiet_site_writes_what_the_store_didnt_take() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        fails(&j, &[true, true]);
        let ev = json!({"event": CLOCK_UNLOCKED, "fingerprint": "ab"});
        assert!(j.outage(ev.clone()));
        assert!(!j.outage(ev), "told");
        let written = || j.last() == 1;
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(20),
            written
        ));
        assert_eq!(names(&j), [CLOCK_UNLOCKED]);
    }

    /// While the store takes nothing the entries held are bounded, the oldest let go.
    #[test]
    fn what_waits_for_the_store_is_bounded() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        {
            let mut late = j.0.late.lock_ok();
            late.retrying = true;
            late.waiting = (0..LATE_MOST + 3)
                .map(|i| Entry {
                    ev: Some(complete(json!({"event": "x", "i": i}))),
                    also: Vec::new(),
                })
                .collect();
        }
        fails(&j, &[true, true]);
        assert!(j.write_late(None).is_err());
        let late = j.0.late.lock_ok();
        assert_eq!(late.waiting.len(), LATE_MOST);
        assert_eq!(late.waiting[0].ev.as_ref().unwrap()["i"], 3);
    }

    /// A read that fails leaves the reader where it is: it gets the events at its next ask.
    #[test]
    fn a_failed_read_skips_no_events() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        for i in 0..3 {
            j.put(json!({"event": "x", "i": i}));
        }
        fails(&j, &[true]);
        assert_eq!(j.since(1), (Vec::new(), 1, false));
        assert_eq!(j.since(1).0.len(), 2);
        fails(&j, &[true]);
        assert_eq!(j.wait(1, Duration::from_millis(20)), (Vec::new(), 1, false));
        let mut seen = 1;
        fails(&j, &[true]);
        assert!(j.pushed(&mut seen, true).is_empty());
        assert_eq!(seen, 1);
        assert_eq!(j.pushed(&mut seen, true).len(), 2);
        assert_eq!(seen, 3);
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
    fn names(j: &Journal) -> Vec<String> {
        j.after(0, 1000)
            .unwrap()
            .iter()
            .map(|e| e["event"].as_str().unwrap_or("").to_owned())
            .collect()
    }

    /// A machine on the LAN and on the link: one `online` with its first connection, one
    /// `offline` when its last is gone, whichever comes and goes first.
    #[test]
    fn a_machine_connected_two_ways_comes_and_goes_once() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        let set = |way, on: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, "ab", "Lobby", Some("lobby"));
            j.connected("ab", way, on, || true, ev)
        };
        assert!(!set(Way::Trust, false), "never here: nothing");
        assert!(set(Way::Trust, true));
        assert!(!set(Way::Trust, true));
        assert!(!set(Way::Link, true));
        assert!(!set(Way::Trust, false), "still on the link");
        // The link taken over by a newer one.
        assert!(!set(Way::Link, true));
        assert!(set(Way::Link, false));
        assert!(!set(Way::Link, false));
        assert_eq!(names(&j), ["online", "offline"]);
        let all = j.after(0, 10).unwrap();
        assert_eq!(
            (&all[0]["level"], &all[1]["level"]),
            (&json!("ok"), &json!("warning"))
        );
        assert_eq!(all[0]["text"], "Lobby is connected");
        assert_eq!(
            (&all[0]["machine"], &all[0]["name"]),
            (&json!("lobby"), &json!("Lobby"))
        );
        // Gone from the site: no `offline` beside its `left`, and `online` when it is back.
        assert!(set(Way::Trust, true));
        j.only_members(|_| false);
        assert!(!set(Way::Trust, false));
        assert!(set(Way::Link, true));
        j.gone("ab");
        assert!(!set(Way::Link, false));
        assert!(set(Way::Link, true));
    }

    /// What is told of a connection once its machine is gone from the site changes nothing: no
    /// `online` puts it back, and no `offline` stands beside its `revoked`.
    #[test]
    fn a_machine_gone_from_the_site_isnt_put_back() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        let set = |on: bool, on_site: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, "ab", "Lobby", None);
            j.connected("ab", Way::Link, on, || on_site, ev)
        };
        j.gone("ab");
        assert!(!set(true, false));
        assert!(!set(false, false));
        assert!(names(&j).is_empty());
        // Marked gone, its link ending before `gone`: no `offline` either.
        assert!(set(true, true));
        assert!(!set(false, false));
        assert_eq!(names(&j), ["online"]);
        assert!(set(true, true), "back on the site: told again");
    }

    /// The machines connected are known across a restart: one that comes back isn't `online`
    /// again, one that doesn't is `offline` once its time is over, one gone from the site
    /// meanwhile is let go quietly.
    #[test]
    fn who_is_connected_survives_a_restart() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-here");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open = |back_within| {
            Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, back_within, None).unwrap()
        };
        let set = |j: &Journal, fp: &str, on: bool| {
            let what = if on { "online" } else { "offline" };
            let ev = || machine_event(what, fp, "", None);
            j.connected(fp, Way::Trust, on, || true, ev)
        };
        let away = |j: &Journal| {
            j.not_back(
                |fp| fp != "left",
                |fp| machine_event("offline", fp, "", None),
            )
        };
        let j = open(BACK_WITHIN);
        for fp in ["stays", "goes", "left", "went"] {
            assert!(set(&j, fp, true));
        }
        assert!(set(&j, "went", false));
        assert!(away(&j).is_empty());
        drop(j);

        let j = open(BACK_WITHIN);
        assert!(!set(&j, "stays", false), "not seen yet: nothing told");
        assert!(!set(&j, "stays", true), "told before the restart");
        assert!(set(&j, "went", true));
        assert!(away(&j).is_empty(), "their time isn't over");
        assert!(set(&j, "stays", false));
        assert!(set(&j, "stays", true));
        drop(j);

        let j = open(Duration::ZERO);
        assert!(!set(&j, "stays", true) && !set(&j, "went", true));
        assert_eq!(away(&j), ["goes"]);
        assert!(away(&j).is_empty(), "once");
        let last = &j.newest(1)[0];
        assert_eq!(
            (&last["event"], &last["fingerprint"]),
            (&json!("offline"), &json!("goes"))
        );
        assert!(set(&j, "goes", true), "back later: online");
        j.only_members(|fp| fp != "went");
        j.gone("goes");
        drop(j);

        let j = open(Duration::ZERO);
        assert_eq!(away(&j), ["stays"], "the others were let go");
    }

    fn alert(event: &str, detail: Value) -> idn_authority::MachineAlert {
        idn_authority::MachineAlert {
            at: 1_700_000_000,
            fingerprint: "ab".into(),
            app: "idn-node".into(),
            level: "warning".into(),
            text: "t".into(),
            event: event.into(),
            detail,
        }
    }

    /// A machine's alerts: typed ones under their name, one without a name as a `note`,
    /// each with the program and the machine; what the site tells itself not again.
    #[test]
    fn a_machines_alerts_are_events() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        j.machine_alert(alert("", json!({})), "Lobby");
        j.machine_alert(alert("lost", json!({"input": 3, "id": 7})), "Lobby");
        j.machine_alert(
            alert("storage_location_failed", json!({"name": "NAS"})),
            "Lobby",
        );
        j.machine_alert(alert("site_switched", json!({"from": "x"})), "Lobby");
        for own in TOLD_BY_THE_SITE {
            j.machine_alert(alert(own, json!({"over": true})), "Lobby");
        }
        let all = j.after(0, 100).unwrap();
        assert_eq!(
            names(&j),
            ["note", "lost", "storage_location_failed", "site_switched"]
        );
        for e in &all {
            assert_eq!(
                (&e["fingerprint"], &e["app"]),
                (&json!("ab"), &json!("idn-node"))
            );
            assert_eq!(
                (&e["at"], &e["level"]),
                (&json!(1_700_000_000u64), &json!("warning"))
            );
            assert_eq!(e["text"], "t");
        }
        assert_eq!(all[0]["name"], "Lobby");
        assert_eq!(
            (&all[1]["name"], &all[1]["ref"]),
            (&json!("Lobby"), &json!(7))
        );
        assert_eq!(all[2]["name"], "NAS", "the location's own");
        assert!(all[3].get("name").is_none(), "as the machine gave it");
    }

    /// One outage told by the machine and by site monitoring: its first start and its first
    /// end, across a restart too; a machine gone from the site has none open.
    #[test]
    fn one_outage_is_one_entry() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-outage");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let j = open();
        let mine = |over: bool| {
            let mut e = json!({"event": CLOCK_UNLOCKED, "fingerprint": "ab"});
            if over {
                e["over"] = json!(true);
            }
            e
        };
        j.machine_alert(
            alert(CLOCK_UNLOCKED, json!({"state": "listening"})),
            "Lobby",
        );
        assert!(!j.outage(mine(false)));
        assert_eq!(j.out_for(CLOCK_UNLOCKED, 0), ["ab"]);
        assert!(j.out_for(CLOCK_UNLOCKED, 3600).is_empty());
        let j = open();
        assert!(!j.outage(mine(false)), "told before the restart");
        assert!(j.outage(mine(true)));
        j.machine_alert(alert(CLOCK_UNLOCKED, json!({"over": true})), "Lobby");
        assert_eq!(names(&j), [CLOCK_UNLOCKED, CLOCK_UNLOCKED]);
        assert!(j.outage(mine(false)));
        j.gone("ab");
        assert!(j.out_for(CLOCK_UNLOCKED, 0).is_empty());
        assert!(open().out_for(CLOCK_UNLOCKED, 0).is_empty());
    }

    /// A denied machine that goes on asking to join is one entry, across a restart too, until
    /// it is cleared or a day passed; another machine has its own.
    #[test]
    fn a_denied_machine_that_keeps_asking_is_one_entry() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-refused");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let asks = |fp: &str| json!({"event": JOIN_REFUSED, "fingerprint": fp});
        let j = open();
        assert!(j.refused(asks("ab")));
        assert!(!j.refused(asks("ab")));
        assert!(j.refused(asks("cd")));
        j.let_in(|_| true);
        let j = open();
        assert!(!j.refused(asks("ab")), "told before the restart");
        assert_eq!(names(&j), [JOIN_REFUSED, JOIN_REFUSED]);
        // Cleared: told again, the other isn't.
        j.let_in(|fp| fp != "ab");
        assert!(j.refused(asks("ab")));
        assert!(!j.refused(asks("cd")));
        // A day later.
        let then = idn_common::epoch::secs() - REFUSED_AGAIN_S;
        let key = format!("{JOIN_REFUSED}/cd");
        j.0.known.lock_ok().outages.insert(key, then);
        assert!(j.refused(asks("cd")));
        assert!(!j.refused(asks("cd")));
        assert_eq!(j.last(), 4);
        // Let go of in the store too.
        j.let_in(|_| false);
        assert!(open().refused(asks("ab")));
    }

    /// A machine's version is new once, across a restart too.
    #[test]
    fn a_machines_version_is_new_once() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-version");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let j = open();
        assert_eq!(j.machine_version("ab", "0.4.1").as_deref(), Some(""));
        assert_eq!(j.machine_version("ab", "0.4.1"), None);
        let j = open();
        assert_eq!(j.machine_version("ab", "0.4.1"), None);
        assert_eq!(j.machine_version("ab", "0.5.0").as_deref(), Some("0.4.1"));
        j.gone("ab");
        assert_eq!(open().machine_version("ab", "0.5.0").as_deref(), Some(""));
    }

    /// The machine versions the Site Manager works with are remembered across a restart:
    /// told apart only when they are others, and not at a first start.
    #[test]
    fn the_range_of_the_last_run_is_remembered() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-range");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let range = |minor: u64| compat::Range {
            min: (0, minor, 2),
            newest_series: (0, minor),
        };
        let j = open();
        assert_eq!(j.range_before(&range(3)), None);
        j.range_seen(&range(3));
        assert_eq!(j.range_before(&range(3)), None);
        let j = open();
        assert_eq!(j.range_before(&range(3)), None);
        assert_eq!(j.range_before(&range(4)), Some(range(3)));
        j.range_seen(&range(4));
        assert_eq!(open().range_before(&range(4)), None);
        for bad in ["", "0.4.0", "0.4.0 x", "x 0.4"] {
            assert_eq!(range_of(bad), None, "{bad}");
        }
    }
}
