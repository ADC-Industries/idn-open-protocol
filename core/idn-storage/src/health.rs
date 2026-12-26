//! Whether a location works, on this machine ([`Health`]): what its last test or use said.
//!
//! One outage is one: it begins with the first failure after the location worked, ends with
//! the next use or test that works, and is told of once at each end ([`Event`]), however
//! many features meet it and however often the program starts meanwhile. A location changed to
//! another sign-in or address is in no known state until it is used or tested again
//! ([`Health::forget_failure`]); the outage it had goes on till then.

use crate::Space;
use idn_common::code::Refusal;
use idn_common::fsutil::{Unread, read_or_busy};
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Trouble, trouble};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// Whether a location works; the later ones are the worse ([`worst`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    /// The last test or use worked.
    Ok,
    /// Neither tested nor used yet, or not since a failing one got another sign-in or address.
    #[default]
    NeverUsed,
    /// No location has the id a feature names (yet): nothing to test or to use. Not a failure.
    NoLocation,
    /// It can't be reached, or what was asked of it failed.
    Failing,
    /// The share its folder is on isn't mounted now.
    NotMounted,
    /// It, or its folder or bucket, isn't there.
    NotThere,
    /// The sign-in or the access was refused.
    Refused,
}

impl State {
    /// As in JSON: `ok`, `never_used`, `no_location`, `failing`, `not_mounted`, `not_there`,
    /// `refused`.
    pub fn as_str(self) -> &'static str {
        match self {
            State::Ok => "ok",
            State::NeverUsed => "never_used",
            State::NoLocation => "no_location",
            State::Failing => "failing",
            State::NotMounted => "not_mounted",
            State::NotThere => "not_there",
            State::Refused => "refused",
        }
    }

    /// From [`State::as_str`]'s form.
    pub fn parse(t: &str) -> Option<State> {
        [
            State::Ok,
            State::NeverUsed,
            State::NoLocation,
            State::Failing,
            State::NotMounted,
            State::NotThere,
            State::Refused,
        ]
        .into_iter()
        .find(|s| s.as_str() == t)
    }

    /// Tried, and not working.
    pub fn is_bad(self) -> bool {
        self > State::NoLocation
    }
}

/// The worst of `states`, for one sign over all locations: refused, not there, not mounted,
/// failing, no location, never used, ok; `ok` when there are none.
pub fn worst(states: impl IntoIterator<Item = State>) -> State {
    states.into_iter().max().unwrap_or(State::Ok)
}

/// What a location's last test or use on this machine said.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Health {
    pub state: State,
    /// Since when it is in that state (Unix seconds; 0: [`State::NeverUsed`] and
    /// [`State::NoLocation`]).
    pub since: u64,
    /// The last time a test or a use worked.
    pub last_ok: Option<u64>,
    /// When a feature that failed tries again, as it said; `None`: nothing waits to (a try runs
    /// now, or none comes by itself). Not kept over a restart: the feature says it anew.
    pub next_retry: Option<u64>,
    /// What went wrong, for people ("" nothing), with no secret in it; and which it is, for
    /// programs: `not_mounted`, `not_reached`, `refused`, `not_there`, `bad_path`,
    /// `not_installed`, `not_started`, `sign_in_unreadable`, `other`.
    pub error: String,
    pub code: String,
    /// The room it has, as last asked; `None`: it can't tell.
    pub space: Option<Space>,
    /// The features that use it here ([`crate::Storage::set_use`]).
    pub used_by: Vec<String>,
}

impl Health {
    /// A failure forgotten, as it was of a sign-in or an address the location has no more:
    /// neither used nor tested since. `last_ok`, the room and the users stay. Whether there
    /// was one.
    pub fn forget_failure(&mut self) -> bool {
        if !self.state.is_bad() {
            return false;
        }
        self.state = State::NeverUsed;
        self.since = 0;
        self.next_retry = None;
        self.error.clear();
        self.code.clear();
        true
    }

    /// `{"state", "since", "last_ok", "next_retry", "error", "code", "space": {"used"?,
    /// "free"?, "total"?} | null, "used_by": [name, …]}` (what isn't known: `null`, or left
    /// out of `space`; never 0). A `next_retry` that has passed is `null`: what a machine said
    /// a while ago is shown by it too.
    pub fn to_json(&self) -> Value {
        let next_retry = self.next_retry.and_then(idn_common::epoch::still_to_come);
        json!({"state": self.state.as_str(), "since": some_time(self.since),
            "last_ok": self.last_ok, "next_retry": next_retry, "error": self.error,
            "code": self.code, "space": self.space.map(space_json), "used_by": self.used_by})
    }

    /// From [`Health::to_json`]'s form (another machine's answer); what is missing is not
    /// known.
    pub fn from_json(v: &Value) -> Health {
        let text = |k: &str| v[k].as_str().unwrap_or("").to_owned();
        Health {
            state: State::parse(v["state"].as_str().unwrap_or("")).unwrap_or_default(),
            since: v["since"].as_u64().unwrap_or(0),
            last_ok: v["last_ok"].as_u64(),
            next_retry: v["next_retry"].as_u64(),
            error: text("error"),
            code: text("code"),
            space: v["space"].as_object().map(|s| {
                let n = |k: &str| s.get(k).and_then(Value::as_u64);
                Space {
                    used: n("used"),
                    free: n("free"),
                    total: n("total"),
                }
            }),
            used_by: v["used_by"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|u| u.as_str().map(str::to_owned))
                .collect(),
        }
    }
}

fn some_time(t: u64) -> Option<u64> {
    Some(t).filter(|t| *t > 0)
}

fn space_json(s: Space) -> Value {
    let mut m = Map::new();
    for (k, n) in [("used", s.used), ("free", s.free), ("total", s.total)] {
        if let Some(n) = n {
            m.insert(k.to_owned(), json!(n));
        }
    }
    Value::Object(m)
}

/// The state and the code an error of a location stands for; `None` for a call its caller
/// stopped, which says nothing of the location.
pub fn of_error(e: &io::Error) -> Option<(State, &'static str)> {
    if let Some(code) = crate::open::start_code(e) {
        return Some((State::Failing, code));
    }
    Some(match trouble(e) {
        Trouble::Stopped => return None,
        Trouble::NotMounted => (State::NotMounted, "not_mounted"),
        Trouble::NotReached => (State::Failing, "not_reached"),
        Trouble::Refused => (State::Refused, "refused"),
        Trouble::NotThere => (State::NotThere, "not_there"),
        Trouble::BadPath => (State::Failing, "bad_path"),
        Trouble::Other => (State::Failing, "other"),
    })
}

/// The name of the event an outage begins with, and ends with (then with `"over": true`).
pub const FAILED: &str = "storage_location_failed";

/// An outage of a location began or ended: to be told of as the program tells its events.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// [`FAILED`].
    pub name: &'static str,
    /// `error`, or `ok` for the end of one.
    pub level: &'static str,
    /// For people.
    pub text: String,
    /// `{"id" (the location's), "name", "kind", "state", "code", "error", "since", "last_ok",
    /// "used_by": [name, …]}`; the end of an outage has `"over": true` too, and in `since`
    /// when the outage began.
    pub fields: Value,
}

impl Event {
    /// The event of the location `id` (called `name`, of kind `kind`) in the state `h`;
    /// `began`: when an outage that is over now did.
    pub(crate) fn of(id: &str, name: &str, kind: &str, h: &Health, began: Option<u64>) -> Event {
        let mut fields = json!({"id": id, "name": name, "kind": kind,
            "state": h.state.as_str(), "code": h.code, "error": h.error,
            "since": began.unwrap_or(h.since), "last_ok": h.last_ok, "used_by": h.used_by});
        if began.is_some() {
            fields["over"] = json!(true);
            return Event {
                name: FAILED,
                level: "ok",
                text: format!("Storage location {name} works again"),
                fields,
            };
        }
        Event {
            name: FAILED,
            level: "error",
            text: format!("Storage location {name} doesn't work: {}", h.error),
            fields,
        }
    }
}

/// The healths kept, by location, in a file (so an outage stays one over a restart).
pub(crate) struct Registry {
    file: PathBuf,
    known: Mutex<HashMap<String, Known>>,
    /// Whether `file` couldn't be read: not written then, and what it holds joined with
    /// `known` once it can be. Taken after `known`.
    unread: Mutex<Unread>,
}

#[derive(Debug, Clone, Default)]
struct Known {
    health: Health,
    /// When the outage that was told of began.
    told: Option<u64>,
    /// When the room was asked for last.
    space_at: u64,
    /// `last_ok` as the file has it.
    saved_ok: u64,
}

/// How old the file's `last_ok` may get while nothing else changes (seconds).
const SAVE_EVERY: u64 = 300;

/// The healths saved in `file` (`None`: none yet). The error: it can't be read now.
fn read(file: &Path) -> Result<Option<HashMap<String, Known>>, Refusal> {
    let saved = read_or_busy(
        file,
        |e| idn_open_protocol::log::log(&format!("storage locations' health: {e}")),
        |b| serde_json::from_slice::<Map<String, Value>>(b).ok(),
    )?;
    let known = |(id, v): (String, Value)| {
        let health = Health {
            next_retry: None,
            ..Health::from_json(&v)
        };
        let k = Known {
            told: v["told"].as_u64(),
            space_at: v["space_at"].as_u64().unwrap_or(0),
            saved_ok: health.last_ok.unwrap_or(0),
            health,
        };
        (id, k)
    };
    Ok(saved.map(|all| all.into_iter().map(known).collect()))
}

/// The healths `saved`, read only now, joined with those seen since the start: an outage
/// told of before goes on (or ends with the next use that works).
fn join(known: &mut HashMap<String, Known>, saved: HashMap<String, Known>) {
    for (id, was) in saved {
        let Some(now) = known.get_mut(&id) else {
            known.insert(id, was);
            continue;
        };
        now.told = was.told.or(now.told);
        if now.health.state == State::NeverUsed {
            now.health = was.health;
        } else {
            now.health.last_ok = now.health.last_ok.max(was.health.last_ok);
        }
    }
}

impl Registry {
    pub(crate) fn load(file: &Path) -> Registry {
        let (known, unread) = Unread::start(read(file));
        Registry {
            file: file.to_owned(),
            known: Mutex::new(known),
            unread: Mutex::new(unread),
        }
    }

    /// The healths, those saved among them once their file can be read.
    fn known(&self) -> MutexGuard<'_, HashMap<String, Known>> {
        let mut known = self.known.lock_ok();
        if let Some(saved) = self.unread.lock_ok().look(|| read(&self.file)) {
            join(&mut known, saved);
        }
        known
    }

    /// The health of `id` as last known.
    pub(crate) fn of(&self, id: &str) -> Health {
        let k = self.known();
        k.get(id).map(|k| k.health.clone()).unwrap_or_default()
    }

    /// It worked just now. When an outage that was told of is over: when it began.
    pub(crate) fn ok(&self, id: &str) -> Option<u64> {
        let now = idn_common::epoch::secs();
        let mut known = self.known();
        let k = known.entry(id.to_owned()).or_default();
        let over = k.told.take();
        let h = &mut k.health;
        let new = h.state != State::Ok || over.is_some();
        if h.state != State::Ok {
            h.state = State::Ok;
            h.since = now;
        }
        h.last_ok = Some(now);
        h.next_retry = None;
        h.error.clear();
        h.code.clear();
        if new || now.saturating_sub(k.saved_ok) >= SAVE_EVERY {
            self.save(&mut known);
        }
        over
    }

    /// It failed just now, in `state`, `code` and `error` saying how. Whether that is to be
    /// told of (never with `quiet`: the next failure is then).
    pub(crate) fn failed(
        &self,
        id: &str,
        (state, code): (State, &str),
        error: &str,
        quiet: bool,
    ) -> bool {
        let now = idn_common::epoch::secs();
        let mut known = self.known();
        let k = known.entry(id.to_owned()).or_default();
        let before = k.health.clone();
        let h = &mut k.health;
        if h.state != state {
            h.state = state;
            h.since = now;
        }
        h.error = error.to_owned();
        h.code = code.to_owned();
        let tell = !quiet && k.told.is_none();
        if tell {
            k.told = Some(now);
        }
        if tell || k.health != before {
            self.save(&mut known);
        }
        tell
    }

    /// The locations `ids` have another sign-in or address: [`Health::forget_failure`]. An
    /// outage told of goes on: it is over once a use or a test works, and isn't told of again
    /// when the next one fails.
    pub(crate) fn changed(&self, ids: &[String]) {
        let mut known = self.known.lock_ok();
        let mut any = false;
        for id in ids {
            any |= known.get_mut(id).is_some_and(|k| k.health.forget_failure());
        }
        if any {
            self.save(&mut known);
        }
    }

    /// When the feature that failed tries again.
    pub(crate) fn retry_at(&self, id: &str, at: Option<u64>) {
        let mut known = self.known.lock_ok();
        known.entry(id.to_owned()).or_default().health.next_retry = at;
    }

    /// Whether its room is to be asked for: not since `every` seconds. (Then it counts as
    /// asked: one asks at a time.)
    pub(crate) fn space_due(&self, id: &str, every: u64) -> bool {
        let now = idn_common::epoch::secs();
        let mut known = self.known.lock_ok();
        let k = known.entry(id.to_owned()).or_default();
        let due = now.saturating_sub(k.space_at) >= every;
        if due {
            k.space_at = now;
        }
        due
    }

    /// Its room.
    pub(crate) fn space(&self, id: &str, space: Option<Space>) {
        let mut known = self.known.lock_ok();
        let k = known.entry(id.to_owned()).or_default();
        k.space_at = idn_common::epoch::secs();
        if k.health.space != space {
            k.health.space = space;
            self.save(&mut known);
        }
    }

    /// Only the locations `keep` says are still there.
    pub(crate) fn keep(&self, keep: impl Fn(&str) -> bool) {
        let mut known = self.known.lock_ok();
        let n = known.len();
        known.retain(|id, _| keep(id));
        if known.len() != n {
            self.save(&mut known);
        }
    }

    fn save(&self, known: &mut HashMap<String, Known>) {
        // (Not while what is there can't be read: the outages told of would be lost.)
        match self.unread.lock_ok().again(|| read(&self.file)) {
            Ok(saved) => join(known, saved.unwrap_or_default()),
            Err(_) => return,
        }
        let mut all = Map::new();
        for (id, k) in known.iter_mut() {
            let mut v = k.health.to_json();
            v["told"] = json!(k.told);
            v["space_at"] = json!(k.space_at);
            k.saved_ok = k.health.last_ok.unwrap_or(0);
            all.insert(id.clone(), v);
        }
        let write = || -> io::Result<()> {
            if let Some(d) = self.file.parent() {
                std::fs::create_dir_all(d)?;
            }
            idn_common::fsutil::write_quick(&self.file, Value::Object(all).to_string())
        };
        if let Err(e) = write() {
            // (Known here all the same; after a restart an outage may be told of again.)
            idn_open_protocol::log::log(&format!(
                "storage locations' health: {}: {e}",
                self.file.display()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;
    use idn_rclone::place::told;

    #[test]
    fn the_worst_of_all_is_the_one_sign() {
        use State::*;
        assert_eq!(worst([]), Ok);
        assert_eq!(worst([Ok, NeverUsed]), NeverUsed);
        assert_eq!(worst([Failing, NeverUsed]), Failing);
        assert_eq!(worst([Failing, NotMounted, Ok]), NotMounted);
        assert_eq!(worst([NotThere, NotMounted]), NotThere);
        assert_eq!(worst([NotThere, Refused, Failing]), Refused);
        assert!(!NoLocation.is_bad() && Failing.is_bad());
        for s in [
            Ok, NeverUsed, NoLocation, Failing, NotMounted, NotThere, Refused,
        ] {
            assert_eq!(State::parse(s.as_str()), Some(s));
        }
    }

    #[test]
    fn an_error_is_a_state_and_a_code() {
        let of = |t| of_error(&told(t, "x"));
        assert_eq!(
            of(Trouble::NotMounted),
            Some((State::NotMounted, "not_mounted"))
        );
        assert_eq!(
            of(Trouble::NotReached),
            Some((State::Failing, "not_reached"))
        );
        assert_eq!(of(Trouble::Refused), Some((State::Refused, "refused")));
        assert_eq!(of(Trouble::NotThere), Some((State::NotThere, "not_there")));
        assert_eq!(of(Trouble::Other), Some((State::Failing, "other")));
        assert_eq!(of(Trouble::Stopped), None);
    }

    #[test]
    fn an_outage_is_told_of_once_at_each_end_over_a_restart_too() {
        let d = TempDir::new("storage-health");
        let f = d.join("work/health.json");
        let r = Registry::load(&f);
        assert_eq!(r.of("a"), Health::default());
        assert_eq!(r.ok("a"), None, "nothing was told of");
        let refused = (State::Refused, "refused");
        assert!(r.failed("a", refused, "no", false));
        assert!(!r.failed("a", refused, "no", false));
        // Another trouble in the same outage: shown, not told of.
        assert!(!r.failed("a", (State::Failing, "not_reached"), "gone", false));
        assert_eq!(r.of("a").code, "not_reached");
        r.retry_at("a", Some(9));
        assert_eq!(r.of("a").next_retry, Some(9));
        // (In the file from the next failure on; the program that would try ended.)
        assert!(!r.failed("a", refused, "no", false));
        let r = Registry::load(&f);
        assert_eq!(r.of("a").next_retry, None);
        assert_eq!(r.of("a").state, State::Refused);
        assert!(!r.failed("a", refused, "no", false));
        assert!(r.of("a").last_ok.is_some());
        assert!(r.ok("a").is_some());
        assert_eq!(r.ok("a"), None);
        let h = r.of("a");
        assert_eq!(
            (h.state, h.error.as_str(), h.next_retry),
            (State::Ok, "", None)
        );
        // One tried out quietly is told of when it is used.
        assert!(!r.failed("b", refused, "no", true));
        assert!(r.failed("b", refused, "no", false));
        r.keep(|id| id == "b");
        assert_eq!(Registry::load(&f).of("a"), Health::default());
    }

    /// A file that can't be read (a folder in its place) is not saved over, and an outage in
    /// it is still the one told of once it can be.
    #[test]
    fn healths_that_cant_be_read_are_joined_later() {
        let d = TempDir::new("storage-health-unread");
        let f = d.join("health.json");
        let refused = (State::Refused, "refused");
        assert!(Registry::load(&f).failed("a", refused, "no", false));
        let kept = d.join("kept.json");
        std::fs::rename(&f, &kept).unwrap();
        std::fs::create_dir(&f).unwrap();
        let r = Registry::load(&f);
        assert_eq!(r.ok("b"), None);
        assert!(f.is_dir(), "not saved over");

        std::fs::remove_dir(&f).unwrap();
        std::fs::rename(&kept, &f).unwrap();
        r.unread.lock_ok().look_now();
        assert_eq!(r.of("a").state, State::Refused);
        assert!(!r.failed("a", refused, "no", false), "told of before");
        assert!(r.ok("a").is_some());
        assert_eq!(Registry::load(&f).of("b").state, State::Ok);
    }

    #[test]
    fn a_change_forgets_a_failure_and_the_outage_goes_on() {
        let d = TempDir::new("storage-health-changed");
        let f = d.join("work/health.json");
        let r = Registry::load(&f);
        let refused = (State::Refused, "refused");
        r.ok("a");
        r.ok("b");
        assert!(r.failed("a", refused, "no", false));
        r.retry_at("a", Some(9));
        let (worked, began) = (r.of("a").last_ok, r.of("a").since);
        r.changed(&["a".into(), "b".into(), "never-seen".into()]);
        // (Kept over a restart.)
        for r in [&r, &Registry::load(&f)] {
            let now = Health {
                last_ok: worked,
                ..Health::default()
            };
            assert_eq!(r.of("a"), now);
            assert_eq!(r.of("b").state, State::Ok, "no failure to forget");
        }
        // Still refused: shown, and the same outage. Its end is told of when it works.
        assert!(!r.failed("a", refused, "no", false));
        assert_eq!(r.of("a").state, State::Refused);
        r.changed(&["a".into()]);
        assert_eq!(r.ok("a"), Some(began));
        assert_eq!(r.ok("a"), None);
    }

    #[test]
    fn a_next_try_that_has_passed_is_not_shown() {
        let now = idn_common::epoch::secs();
        let shown = |next_retry| {
            let h = Health {
                state: State::Failing,
                next_retry,
                ..Health::default()
            };
            h.to_json()["next_retry"].clone()
        };
        assert_eq!(shown(Some(now + 60)), json!(now + 60));
        assert!(shown(Some(now - 5)).is_null());
        assert!(shown(None).is_null());
    }

    #[test]
    fn what_isnt_known_is_absent_not_zero() {
        let h = Health {
            space: Some(Space {
                used: Some(5),
                free: None,
                total: None,
            }),
            used_by: vec!["library".into()],
            ..Health::default()
        };
        let v = h.to_json();
        assert_eq!(v["space"], json!({"used": 5}));
        assert!(v["last_ok"].is_null() && v["since"].is_null());
        assert_eq!(v["state"], "never_used");
        assert_eq!(Health::from_json(&v), h);
        assert!(Health::default().to_json()["space"].is_null());
    }
}
