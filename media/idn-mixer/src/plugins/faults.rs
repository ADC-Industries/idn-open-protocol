//! What is wrong with the desk's plugins, each with its place on its strip, and which of
//! the chains that couldn't be built are tried again by themselves, and when
//! ([`Failures`]: no clock, host or file of its own).

use crate::desk::Insert;
use idn_common::backoff::Backoff;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// The wait before a chain that couldn't be built is tried again; it doubles while it goes
/// on failing.
pub const RETRY_FIRST: Duration = Duration::from_secs(5);
/// The longest wait between two tries.
pub const RETRY_MOST: Duration = Duration::from_secs(60);

/// Loads in a row that may take the host down (or hang) before the chain is left alone
/// until its plugins change: the first, and one more try. Each costs every strip its
/// plugins until the host is up again, and three crashes in a minute turn them all off.
pub(super) const TAKE_DOWNS: u32 = 2;

/// A plugin's place on its strip.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Place {
    /// From 0, as the desk's commands count a strip's plugins.
    pub index: usize,
    /// Its key and its name, as the strip's `inserts` have them; empty: not known.
    pub key: String,
    pub name: String,
}

impl Place {
    /// Plugin `index` of `inserts`.
    pub fn of(inserts: &[Insert], index: usize) -> Place {
        let p = inserts.get(index);
        Place {
            index,
            key: p.map(|p| p.key.clone()).unwrap_or_default(),
            name: p.map(|p| p.name.clone()).unwrap_or_default(),
        }
    }

    /// For messages: its name, its key if it has none.
    pub fn called(&self) -> &str {
        if self.name.is_empty() {
            &self.key
        } else {
            &self.name
        }
    }
}

/// Something wrong with a strip's plugins: why, and which plugin (`None`: not one of them,
/// or not known).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Fault {
    pub why: String,
    pub place: Option<Place>,
}

impl From<String> for Fault {
    fn from(why: String) -> Fault {
        Fault { why, place: None }
    }
}

impl From<&str> for Fault {
    fn from(why: &str) -> Fault {
        why.to_owned().into()
    }
}

impl Fault {
    /// As the state lists it, for strip `strip`: `index`, `name` and `key` only where the
    /// plugin is known.
    pub fn listed(&self, strip: &str) -> Value {
        let mut v = json!({"strip": strip, "error": self.why});
        if let Some(p) = &self.place {
            v["index"] = json!(p.index);
            if !p.key.is_empty() {
                v["name"] = json!(p.called());
                v["key"] = json!(p.key);
            }
        }
        v
    }
}

/// How a chain failed: when it may be tried again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// Refused, the host running on (a plugin's file gone): in a while, then ever more
    /// seldom, and whenever the host is started.
    Refused,
    /// Built and playing, a change of it refused: with the next host only (a try would
    /// disturb its sound).
    Playing,
    /// Loading it took the host down, or never ended: with a later host only (never in one
    /// the other strips play in), and [`TAKE_DOWNS`] times in a row at most.
    TookDown,
    /// It stopped answering while it played: not until its plugins change.
    SetAside,
}

/// A chain that failed.
#[derive(Debug)]
struct Failure {
    /// The signature of what was asked for.
    sig: u64,
    fault: Fault,
    kind: Kind,
    /// Loads in a row that took the host down.
    take_downs: u32,
    waits: Backoff,
    /// When it is next to be tried ([`Kind::Refused`]).
    at: Option<Instant>,
    /// To be tried at the next build.
    asked: bool,
}

/// The chains that failed, by number; or the plugins left out of chains that play, by chain
/// and place.
#[derive(Debug)]
pub(super) struct Failures<K = u32> {
    list: BTreeMap<K, Failure>,
    first: Duration,
    most: Duration,
    /// When a load last took the host down, whichever chain's: no chain that did it is
    /// tried within `quiet` of it, so tries alone never add up to too many crashes.
    took_down: Option<Instant>,
    quiet: Duration,
}

impl<K: Ord + Copy> Failures<K> {
    /// Tried again after `first`, then twice as long each time up to `most`; `quiet`: the
    /// time crashes of the host are counted over.
    pub fn new(first: Duration, most: Duration, quiet: Duration) -> Failures<K> {
        Failures {
            list: BTreeMap::new(),
            first,
            most,
            took_down: None,
            quiet,
        }
    }

    #[cfg(test)]
    pub fn has(&self, id: K) -> bool {
        self.list.contains_key(&id)
    }

    /// Chain `id`, asked for as `sig`, failed: what to show for it.
    pub fn failed(&mut self, id: K, sig: u64, kind: Kind, mut fault: Fault, now: Instant) -> Fault {
        let before = self.list.remove(&id).filter(|f| f.sig == sig);
        let mut take_downs = 0;
        if kind == Kind::TookDown {
            self.took_down = Some(now);
            take_downs = 1 + before.as_ref().map_or(0, |f| f.take_downs);
            fault.why.push_str(if take_downs < TAKE_DOWNS {
                "; tried again with a later start of the plugin host"
            } else {
                "; not tried again until the strip's plugins change"
            });
        }
        let mut waits = before.map_or_else(|| Backoff::new(self.first, self.most), |f| f.waits);
        let at = match kind {
            Kind::Refused => now.checked_add(waits.next()),
            _ => None,
        };
        self.list.insert(
            id,
            Failure {
                sig,
                fault: fault.clone(),
                kind,
                take_downs,
                waits,
                at,
                asked: false,
            },
        );
        fault
    }

    /// Chain `id` was built: what it failed of before is over.
    pub fn built(&mut self, id: K) {
        self.list.remove(&id);
    }

    /// Only the chains `wanted` stay.
    pub fn keep(&mut self, wanted: impl Fn(K) -> bool) {
        self.list.retain(|&id, _| wanted(id));
    }

    /// Whether chain `id`, now asked for as `sig`, is to be built: it didn't fail like
    /// this, or it is its turn. `new_host`: nothing plays in the host yet.
    pub fn may_try(&self, id: K, sig: u64, new_host: bool, now: Instant) -> bool {
        let Some(f) = self.list.get(&id).filter(|f| f.sig == sig) else {
            return true;
        };
        match f.kind {
            Kind::Refused => new_host || f.asked,
            Kind::Playing => new_host,
            Kind::TookDown => {
                new_host
                    && f.take_downs < TAKE_DOWNS
                    && self
                        .took_down
                        .is_none_or(|t| now.saturating_duration_since(t) > self.quiet)
            }
            Kind::SetAside => false,
        }
    }

    /// What chain `id` failed of, if it is still asked for as it was then (`sig`).
    pub fn why(&self, id: K, sig: impl FnOnce() -> u64) -> Option<&Fault> {
        let f = self.list.get(&id)?;
        (f.sig == sig()).then_some(&f.fault)
    }

    /// What `id` failed of.
    pub fn fault(&self, id: K) -> Option<&Fault> {
        self.list.get(&id).map(|f| &f.fault)
    }

    /// Every one that was refused is to be tried at the next build, whenever its turn is.
    pub fn ask_refused(&mut self) {
        for f in self.list.values_mut().filter(|f| f.kind == Kind::Refused) {
            f.asked = true;
        }
    }

    /// Marks the chains whose time has come, to be tried at the next build; whether there
    /// are any. One whose failed plugin (its key) isn't `there` waits on, the host not
    /// bothered (it would load the strip's other plugins each time, for nothing).
    pub fn due(&mut self, now: Instant, there: impl Fn(&str) -> bool) -> bool {
        let mut any = false;
        for f in self.list.values_mut() {
            if f.at.is_none_or(|at| at > now) {
                continue;
            }
            let missing = f
                .fault
                .place
                .as_ref()
                .is_some_and(|p| !p.key.is_empty() && !there(&p.key));
            if missing {
                f.at = now.checked_add(f.waits.next());
            } else {
                // (Failing again sets the next time; this one is for a build that never
                // came to it.)
                f.at = now.checked_add(self.most);
                f.asked = true;
                any = true;
            }
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    fn failures() -> Failures {
        Failures::new(RETRY_FIRST, RETRY_MOST, S(60))
    }

    fn fault() -> Fault {
        Fault {
            why: "no such file".into(),
            place: Some(Place {
                index: 1,
                key: "clap:/p/eq.clap#eq".into(),
                name: "EQ".into(),
            }),
        }
    }

    /// A chain that was refused is tried after 5 s, then 10, 20, 40 and every 60 s, and not
    /// between; built, it is forgotten and a later failure starts at 5 s again.
    #[test]
    fn a_refused_chain_is_tried_ever_more_seldom() {
        let mut f = failures();
        let mut now = Instant::now();
        f.failed(3, 7, Kind::Refused, fault(), now);
        for wait in [5, 10, 20, 40, 60, 60] {
            let early = now + S(wait) - Duration::from_millis(1);
            assert!(!f.due(early, |_| true), "before {wait} s");
            assert!(!f.may_try(3, 7, false, early));
            now += S(wait);
            assert!(f.due(now, |_| true), "after {wait} s");
            assert!(f.may_try(3, 7, false, now));
            assert!(!f.due(now, |_| true), "asked for once");
            f.failed(3, 7, Kind::Refused, fault(), now);
            assert!(!f.may_try(3, 7, false, now), "it had its turn");
        }
        f.built(3);
        assert!(f.may_try(3, 7, false, now) && f.why(3, || 7).is_none());
        f.failed(3, 7, Kind::Refused, fault(), now);
        assert!(f.due(now + S(5), |_| true));
    }

    /// A new host tries a refused chain at once, and so does a change of its plugins.
    #[test]
    fn a_new_host_or_a_change_tries_at_once() {
        let mut f = failures();
        let now = Instant::now();
        f.failed(3, 7, Kind::Refused, fault(), now);
        assert!(!f.may_try(3, 7, false, now));
        assert!(f.may_try(3, 7, true, now), "a new host");
        assert!(f.may_try(3, 8, false, now), "changed");
        assert!(f.why(3, || 8).is_none());
        assert_eq!(f.why(3, || 7), Some(&fault()));
        f.keep(|id| id != 3);
        assert!(!f.has(3));
    }

    /// While the failed plugin's file is away the host isn't asked; once it is back, the
    /// chain's next time is a try.
    #[test]
    fn a_missing_file_does_not_bother_the_host() {
        let mut f = failures();
        let now = Instant::now();
        f.failed(3, 7, Kind::Refused, fault(), now);
        let gone = |key: &str| {
            assert_eq!(key, "clap:/p/eq.clap#eq");
            false
        };
        assert!(!f.due(now + S(5), gone));
        assert!(!f.may_try(3, 7, false, now + S(5)));
        assert!(!f.due(now + S(14), |_| true), "10 s on, not sooner");
        assert!(f.due(now + S(15), |_| true));
        assert!(f.may_try(3, 7, false, now + S(15)));
    }

    /// A chain whose load took the host down is never tried in a host that runs, nor in the
    /// one started for that crash: once more in a later one, and after a second time in a
    /// row not until its plugins change.
    #[test]
    fn a_load_that_takes_the_host_down_is_tried_once_more() {
        let mut f = failures();
        let t0 = Instant::now();
        let e = f.failed(3, 7, Kind::TookDown, fault(), t0);
        assert!(e.why.contains("tried again with a later start"), "{e:?}");
        assert!(!f.due(t0 + S(3600), |_| true), "no timer for it");
        assert!(!f.may_try(3, 7, true, t0 + S(5)), "its own crash's host");
        let later = t0 + S(300);
        assert!(!f.may_try(3, 7, false, later), "others play in this host");
        assert!(f.may_try(3, 7, true, later));
        let e = f.failed(3, 7, Kind::TookDown, fault(), later);
        assert!(e.why.contains("not tried again until"), "{e:?}");
        assert!(!f.may_try(3, 7, true, later + S(3600)));
        assert!(f.may_try(3, 8, false, later), "changed: tried");
        // Changed, it counts from the start again.
        let e = f.failed(3, 8, Kind::TookDown, fault(), later);
        assert!(e.why.contains("tried again with a later start"), "{e:?}");
    }

    /// Two chains that take the host down aren't both tried after one start: the second
    /// crash within the minute leaves the other for a later one.
    #[test]
    fn one_take_down_a_minute() {
        let mut f = failures();
        let t0 = Instant::now();
        f.failed(3, 7, Kind::TookDown, fault(), t0);
        f.failed(5, 9, Kind::TookDown, fault(), t0);
        let later = t0 + S(300);
        assert!(f.may_try(3, 7, true, later));
        f.failed(3, 7, Kind::TookDown, fault(), later);
        assert!(!f.may_try(5, 9, true, later + S(5)));
        assert!(f.may_try(5, 9, true, later + S(61)));
    }

    /// One that plays on with a change refused isn't disturbed; one that hung while it
    /// played waits for a change.
    #[test]
    fn what_plays_or_hung_is_not_tried_by_itself() {
        let mut f = failures();
        let now = Instant::now();
        f.failed(3, 7, Kind::Playing, fault(), now);
        f.failed(5, 9, Kind::SetAside, "hung".into(), now);
        assert!(!f.due(now + S(3600), |_| true));
        assert!(!f.may_try(3, 7, false, now) && f.may_try(3, 7, true, now));
        assert!(!f.may_try(5, 9, true, now + S(3600)));
    }

    /// Asked for all at once, those refused are tried whatever their turn; one that took the
    /// host down keeps its rule. The same list keeps plugins by chain and place.
    #[test]
    fn those_refused_can_be_asked_for_at_once() {
        let mut f: Failures<(u32, usize)> = Failures::new(RETRY_FIRST, RETRY_MOST, S(60));
        let now = Instant::now();
        f.failed((3, 0), 7, Kind::Refused, fault(), now);
        f.failed((3, 1), 7, Kind::TookDown, fault(), now);
        assert!(!f.may_try((3, 0), 7, false, now));
        f.ask_refused();
        assert!(f.may_try((3, 0), 7, false, now));
        assert!(!f.may_try((3, 1), 7, false, now));
        assert_eq!(f.fault((3, 0)), Some(&fault()));
        assert!(f.fault((3, 2)).is_none());
    }

    /// The state's entry: the plugin's place, name and key where it is known.
    #[test]
    fn a_fault_lists_its_plugin() {
        assert_eq!(
            fault().listed("channel 1"),
            json!({"strip": "channel 1", "error": "no such file", "index": 1, "name": "EQ",
                   "key": "clap:/p/eq.clap#eq"})
        );
        let f = Fault::from("stuck");
        assert_eq!(
            f.listed("channel 1"),
            json!({"strip": "channel 1", "error": "stuck"})
        );
    }
}
