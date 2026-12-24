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
use std::collections::BTreeMap;
use std::io;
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
/// How long after a start the machines connected before it have to come back by default,
/// seconds (`IDN_EVENTS_BACK_S`): one that hasn't by then is `offline`.
pub const BACK_WITHIN_DEFAULT_S: u64 = 60;

/// How long a machine that goes on asking to join while it is denied stays one entry, seconds
/// ([`Journal::refused`]): after it, its next refusal is told again.
pub(crate) const REFUSED_AGAIN_S: u64 = 24 * 3600;

/// The events of a machine that the Site Manager tells itself: the machine's own word of
/// the same thing stays on the machine.
const TOLD_BY_THE_SITE: &[&str] = &[
    "join_denied",
    "join_code_expired",
    "join_code_burned",
    "join_code_wrong",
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
    /// `log_name` when there is one (the link server's `Config::log_name`).
    pub fn open(store: &idn_store::Store, log_name: Option<String>) -> io::Result<Journal> {
        Journal::open_with(
            store,
            count_setting("IDN_EVENTS_KEPT", KEPT_DEFAULT, 1000),
            count_setting("IDN_EVENTS_PAGE", PAGE_DEFAULT as u64, 1) as usize,
            Duration::from_secs(count_setting("IDN_EVENTS_BACK_S", BACK_WITHIN_DEFAULT_S, 1)),
            log_name,
        )
    }

    /// [`open`](Self::open) keeping `kept` events, giving readers `page` at once and the
    /// machines connected before `back_within` to come back.
    pub fn open_with(
        store: &idn_store::Store,
        kept: u64,
        page: usize,
        back_within: Duration,
        log_name: Option<String>,
    ) -> io::Result<Journal> {
        store.write(|w| {
            w.create_table(STREAM_EVENTS)?;
            w.create_table(STREAM_META)?;
            w.create_table(COUNTS)
        })?;
        let mut known = Known::default();
        let mut here = BTreeMap::new();
        let last = store.read(|r| {
            r.scan(STREAM_META, .., false, |k, v| {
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
                Ok(true)
            })?;
            Ok(r.get(COUNTS, EVENTS_COUNT)?.unwrap_or(0))
        })?;
        Ok(Journal(Arc::new(Inner {
            store: store.clone(),
            newest: tokio::sync::watch::Sender::new(last),
            newest_now: Mutex::new(last),
            added: Condvar::new(),
            broker: Mutex::new(None),
            here: Mutex::new(here),
            known: Mutex::new(known),
            kept,
            page: page.max(1),
            opened: Instant::now(),
            back_within,
            log_name,
        })))
    }

    /// The broker each event is published on (`idn/site/events`) from now on.
    pub fn set_broker(&self, b: idn_mqtt::Broker) {
        *self.0.broker.lock_ok() = Some(b);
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
                self.forget(&[kept_as]);
            }
            return false;
        }
        if is {
            here.insert(fp.to_owned(), c);
            let at = idn_common::epoch::secs().to_string();
            self.add_with(ev(), |w| {
                w.insert(STREAM_META, kept_as.as_str(), at.as_str())
            });
        } else {
            here.remove(fp);
            self.add_with(ev(), |w| {
                w.remove(STREAM_META, kept_as.as_str())?;
                Ok(())
            });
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
                self.forget(&[kept_as]);
                return false;
            }
            self.add_with(ev(fp), |w| {
                w.remove(STREAM_META, kept_as.as_str())?;
                Ok(())
            });
            true
        });
        away
    }

    /// The journal's own values `keys` removed.
    fn forget(&self, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        self.logged(self.0.store.write(|w| {
            for k in keys {
                w.remove(STREAM_META, k.as_str())?;
            }
            Ok(())
        }));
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
        self.forget(&let_go);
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
        self.forget(&keys);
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
        self.add_with(ev, |w| {
            if over {
                w.remove(STREAM_META, kept_as.as_str())?;
                Ok(())
            } else {
                w.insert(STREAM_META, kept_as.as_str(), now.to_string().as_str())
            }
        });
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
        self.add_with(ev, |w| {
            w.insert(STREAM_META, kept_as.as_str(), now.to_string().as_str())
        });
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
        self.forget(&over);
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
        self.logged(
            self.0
                .store
                .write(|w| w.insert(STREAM_META, format!("version/{fp}").as_str(), version)),
        );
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
        self.logged(
            self.0
                .store
                .write(|w| w.insert(STREAM_META, COMPAT_RANGE, range_text(now).as_str())),
        );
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
    /// kept: its number, id, times and typed fields completed ([`complete`]). Failures
    /// are logged (the event still published): an event is never worth stopping for.
    pub fn add(&self, ev: Value) -> Value {
        self.add_with(ev, |_| Ok(()))
    }

    /// [`add`](Self::add), with what `also` writes in the same write.
    fn add_with(
        &self,
        ev: Value,
        also: impl FnOnce(&idn_store::Write<'_>) -> io::Result<()>,
    ) -> Value {
        let mut ev = complete(ev);
        let kept = self.0.kept;
        let r = self.0.store.write(|w| {
            also(w)?;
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
        if let Some(n) = self.logged(r) {
            self.told(n);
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

    /// What a write gave; one that failed is said in the log.
    fn logged<T>(&self, r: io::Result<T>) -> Option<T> {
        r.map_err(|e| {
            crate::link::server::log_as(
                self.0.log_name.as_deref(),
                &format!("site manager: event journal: {e}"),
            )
        })
        .ok()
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
