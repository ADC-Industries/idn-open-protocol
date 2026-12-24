//! A location's speed shared by all that send to it and fetch from it on one machine
//! ([`Speed`]): those of this program, which together stay within it, and those of the
//! machine's other programs ([`crate::machine`]); lower, or held, while the site is live
//! ([`crate::live`]).

use crate::live::{Live, LiveMode, Told};
use crate::machine::{Counted, Machine};
use idn_common::sync::LockOk as _;
use idn_rclone::Rclone;
use std::sync::{Arc, Mutex, Weak};

/// A location's speed limit (as rclone writes it: `5M`; empty: none) shared by all that use
/// the location on one machine (a backup's copy, one ending as the next starts), so that
/// together they stay within it: while more than one is busy each takes an even part of
/// it ([`part`]), one alone the whole. A change, of the limit
/// or of which is busy, is given to each running rclone at once ([`Rclone::set_limit`]):
/// it holds for transfers under way. Those busy with the same location in the machine's
/// other programs (another program's backup, a check of the copies) take their parts too
/// ([`Machine`]): a limit is the machine's, however many programs send. Transfers to other
/// locations take none of it.
pub struct Speed {
    state: Mutex<State>,
    /// Its busy members counted into the machine's (none: this program's alone).
    machine: Option<Counted>,
    /// Whether transfers are paused or slowed now.
    live: Arc<Live>,
    /// Held while the parts are worked out and given: one at a time, each from what is
    /// latest.
    giving: Mutex<()>,
}

struct State {
    limit: String,
    next: u64,
    members: Vec<Joined>,
}

/// The speed an rclone is left with while transfers are held: next to nothing, and enough
/// that no connection stands idle so long that rclone gives it up.
const HELD_RATE: &str = "10k";

/// What takes a part of a shared speed: an rclone, or a copy made by IDN's own code.
pub trait Limited: Send + Sync {
    /// Its part is `part` from now on (as rclone writes a limit; empty: none), for what
    /// is on its way too.
    fn limited(&self, part: &str);

    /// Its transfers wait where they are from now on, until [`Limited::limited`] is called
    /// again.
    fn held(&self) {
        self.limited(HELD_RATE);
    }
}

impl Limited for Rclone {
    fn limited(&self, part: &str) {
        // (One that couldn't be told now is told before its next call.)
        let _ = self.set_limit(part);
    }
}

/// A sender sharing the speed.
struct Joined {
    id: u64,
    rc: Weak<dyn Limited>,
    /// Transfers under way through it ([`Member::busy`]).
    busy: usize,
    /// What was last given to it (`None`: nothing yet).
    given: Option<Given>,
}

/// What a sender is given.
#[derive(Clone, PartialEq)]
enum Given {
    Part(String),
    Held,
}

impl Told for Speed {
    fn live_changed(self: Arc<Self>) {
        self.give_soon();
    }
}

impl Speed {
    /// `limit`, the location `location`'s (its id), shared by nobody yet.
    pub fn new(location: &str, limit: &str) -> Arc<Speed> {
        Speed::on(location, limit, Machine::this())
    }

    /// [`Speed::new`], its busy members counted with those `machine` has for the location
    /// (`None`: with nobody's).
    pub fn on(location: &str, limit: &str, machine: Option<Arc<Machine>>) -> Arc<Speed> {
        Speed::with(location, limit, machine, Live::this())
    }

    /// [`Speed::on`], paused and slowed by `live`.
    pub fn with(
        location: &str,
        limit: &str,
        machine: Option<Arc<Machine>>,
        live: Arc<Live>,
    ) -> Arc<Speed> {
        let speed = Arc::new_cyclic(|me: &Weak<Speed>| {
            let me = me.clone();
            // (The other programs' count changed: the parts given again, off the
            // machine's thread, which doesn't wait for rclone.)
            let changed = move || {
                if let Some(s) = me.upgrade() {
                    s.give_soon();
                }
            };
            Speed {
                state: Mutex::new(State {
                    limit: limit.trim().to_owned(),
                    next: 0,
                    members: Vec::new(),
                }),
                machine: machine.map(|m| m.count(location, Box::new(changed))),
                live: live.clone(),
                giving: Mutex::new(()),
            }
        });
        let told: Arc<dyn Told> = speed.clone();
        live.follow(Arc::downgrade(&told));
        speed
    }

    /// The parts given again on a thread of their own (the caller doesn't wait for rclone).
    fn give_soon(self: &Arc<Self>) {
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("idn-storage-speed".into())
            .spawn(move || me.give());
        if spawned.is_err() {
            self.give();
        }
    }

    /// Whether anything is sent or fetched through one of its members now.
    pub(crate) fn is_busy(&self) -> bool {
        self.state.lock_ok().members.iter().any(|m| m.busy > 0)
    }

    /// The whole limit, as rclone writes it.
    pub fn limit(&self) -> String {
        self.state.lock_ok().limit.clone()
    }

    /// The limit changed (the location's): given to those sharing it on a thread of its
    /// own (the caller doesn't wait for rclone). Nothing to do when it is the same.
    pub fn set_limit(self: &Arc<Self>, limit: &str) {
        let limit = limit.trim();
        {
            let mut st = self.state.lock_ok();
            if st.limit == limit {
                return;
            }
            st.limit = limit.to_owned();
        }
        self.give_soon();
    }

    /// `rc` shares the speed while the [`Member`] is kept, idle until marked busy
    /// ([`Member::busy`]); given its part now.
    pub fn join<T: Limited + 'static>(self: &Arc<Self>, rc: &Arc<T>) -> Member {
        self.join_any(rc.clone())
    }

    /// [`Speed::join`] for one known only as a [`Limited`].
    pub(crate) fn join_any(self: &Arc<Self>, rc: Arc<dyn Limited>) -> Member {
        let rc = Arc::downgrade(&rc);
        let id = {
            let mut st = self.state.lock_ok();
            st.next += 1;
            let id = st.next;
            st.members.push(Joined {
                id,
                rc,
                busy: 0,
                given: None,
            });
            id
        };
        self.give();
        Member {
            speed: self.clone(),
            id,
        }
    }

    /// Member `id` busy with one more transfer (`busy`), or one fewer.
    fn mark(&self, id: u64, busy: bool) {
        {
            let mut st = self.state.lock_ok();
            if let Some(m) = st.members.iter_mut().find(|m| m.id == id) {
                m.busy = if busy {
                    m.busy + 1
                } else {
                    m.busy.saturating_sub(1)
                };
            }
        }
        self.give();
    }

    /// Each member given its part ([`parts`]) where it changed.
    fn give(&self) {
        let _one = self.giving.lock_ok();
        let live = self.live.now().map(|n| n.mode);
        let todo: Vec<(u64, Arc<dyn Limited>, Given)> = {
            let st = self.state.lock_ok();
            let held = live == Some(LiveMode::Pause);
            let whole = match &live {
                Some(LiveMode::Slow(l)) => crate::limit::lower(&st.limit, l),
                _ => st.limit.clone(),
            };
            let busy: Vec<bool> = st.members.iter().map(|m| m.busy > 0).collect();
            // (Counted for the other programs only where there is a limit to share.)
            let own = busy.iter().filter(|b| **b).count();
            let others = self.machine.as_ref().map_or(0, |m| {
                m.set(if whole.is_empty() || held { 0 } else { own });
                m.others()
            });
            parts(&whole, &busy, others)
                .into_iter()
                .map(|p| if held { Given::Held } else { Given::Part(p) })
                .zip(&st.members)
                .filter(|(p, m)| m.given.as_ref() != Some(p))
                .filter_map(|(p, m)| Some((m.id, m.rc.upgrade()?, p)))
                .collect()
        };
        for (id, rc, given) in todo {
            match &given {
                Given::Part(p) => rc.limited(p),
                Given::Held => rc.held(),
            }
            if let Some(m) = self.state.lock_ok().members.iter_mut().find(|m| m.id == id) {
                m.given = Some(given);
            }
        }
    }
}

/// The part of `limit` each rclone sharing it takes, by whether each is `busy`, with
/// `others` busy with the same location elsewhere on the machine: the limit cut in as many parts as are busy
/// (the whole when one or none is), the same for an idle one (ready for what it starts).
fn parts(limit: &str, busy: &[bool], others: usize) -> Vec<String> {
    let n = busy.iter().filter(|b| **b).count() + others;
    let p = part(limit, n);
    busy.iter().map(|_| p.clone()).collect()
}

/// `limit` (as rclone writes it: `5M`, `1.5M`, `500k`, `1M:off` for up and down; empty:
/// none) cut in `n` even parts (`n` 0 or 1: itself). Each side's number is divided, its
/// unit kept (`5M` in two: `2.5M`); a side without one (`off`) stays as it is.
pub fn part(limit: &str, n: usize) -> String {
    let limit = limit.trim();
    if n <= 1 || limit.is_empty() {
        return limit.to_owned();
    }
    limit
        .split(':')
        .map(|side| {
            let end = side
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(side.len());
            match side[..end].parse::<f64>() {
                Ok(v) if v > 0.0 => format!("{}{}", number(v / n as f64), &side[end..]),
                _ => side.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join(":")
}

/// `v` written with at most three decimals, never as 0 (rclone takes 0 for no limit).
fn number(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "0" {
        "0.001".to_owned()
    } else {
        s.to_owned()
    }
}

/// An rclone sharing a [`Speed`] ([`Speed::join`]); dropped, it no longer does, and the
/// others' parts grow.
pub struct Member {
    speed: Arc<Speed>,
    id: u64,
}

impl Member {
    /// Marked busy (sending or fetching) while the [`Busy`] is kept: the speed's parts
    /// given again as it starts and ends.
    pub fn busy(&self) -> Busy {
        self.speed.mark(self.id, true);
        Busy {
            speed: self.speed.clone(),
            id: self.id,
        }
    }

    /// The whole limit shared.
    pub fn limit(&self) -> String {
        self.speed.limit()
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        self.speed
            .state
            .lock_ok()
            .members
            .retain(|m| m.id != self.id);
        self.speed.give();
    }
}

/// A transfer under way through a [`Member`]'s rclone ([`Member::busy`]).
pub struct Busy {
    speed: Arc<Speed>,
    id: u64,
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.speed.mark(self.id, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_cut_in_parts() {
        assert_eq!(part("5M", 2), "2.5M");
        assert_eq!(part("500k", 2), "250k");
        assert_eq!(part("1M", 3), "0.333M");
        assert_eq!(part("3", 2), "1.5");
        // Up and down each cut; a side with no limit stays so.
        assert_eq!(part("1M:off", 2), "0.5M:off");
        assert_eq!(part("4M:2M", 2), "2M:1M");
        // None, or one alone: as it is.
        assert_eq!(part("", 2), "");
        assert_eq!(part("off", 2), "off");
        assert_eq!(part(" 5M ", 1), "5M");
        assert_eq!(part("5M", 0), "5M");
        // Never 0 (no limit to rclone).
        assert_eq!(part("0.001M", 4), "0.001M");
        // Each part as rclone takes a limit.
        for p in [part("5M", 2), part("1M:off", 3)] {
            assert!(idn_rclone::rc::limit_ok(&p), "{p}");
        }
    }

    #[test]
    fn two_busy_share_the_limit_one_alone_takes_it() {
        // One busy alone (the other idle, or none): the whole.
        assert_eq!(parts("8M", &[true, false], 0), ["8M", "8M"]);
        assert_eq!(parts("8M", &[true], 0), ["8M"]);
        assert_eq!(parts("8M", &[false, false], 0), ["8M", "8M"]);
        // Both sending: half each, together the location's.
        assert_eq!(parts("8M", &[true, true], 0), ["4M", "4M"]);
        // One busy in another program too: a third each; idle here, the other's alone.
        assert_eq!(parts("9M", &[true, true], 1), ["3M", "3M"]);
        assert_eq!(parts("9M", &[true, false], 1), ["4.5M", "4.5M"]);
        assert_eq!(parts("9M", &[false], 1), ["9M"]);
        // No limit: none for either.
        assert_eq!(parts("", &[true, true], 0), ["", ""]);
        assert!(parts("8M", &[], 0).is_empty());
    }

    /// What a sender was last told.
    #[derive(Default)]
    struct Heard(Mutex<String>);

    impl Limited for Heard {
        fn limited(&self, part: &str) {
            *self.0.lock_ok() = part.to_owned();
        }
        fn held(&self) {
            *self.0.lock_ok() = "held".to_owned();
        }
    }

    #[test]
    fn live_pauses_and_slows_what_is_under_way_and_the_limit_comes_back() {
        let live = Live::new();
        let s = Speed::with("loc-a", "8M", None, live.clone());
        let (a, b) = (Arc::new(Heard::default()), Arc::new(Heard::default()));
        let (ma, mb) = (s.join(&a), s.join(&b));
        let (_ba, _bb) = (ma.busy(), mb.busy());
        let both = |what: &str| {
            let ok = idn_common::testing::wait_until(std::time::Duration::from_secs(10), || {
                *a.0.lock_ok() == what && *b.0.lock_ok() == what
            });
            assert!(ok, "{what}: {} and {}", a.0.lock_ok(), b.0.lock_ok());
        };
        both("4M");
        let rule = |mode| {
            Some(crate::LiveRule {
                mode,
                lift_after: crate::live::LIFT_AFTER,
            })
        };
        live.set(rule(LiveMode::Pause)).unwrap();
        both("held");
        // (One that comes while it holds waits too, and a new limit waits for its end.)
        let c = Arc::new(Heard::default());
        let mc = s.join(&c);
        assert_eq!(*c.0.lock_ok(), "held");
        drop(mc);
        s.set_limit("6M");
        live.set(rule(LiveMode::Slow("2M".into()))).unwrap();
        both("1M");
        // (A slower location stays as slow as it is.)
        s.set_limit("1M");
        both("0.5M");
        live.set(None).unwrap();
        s.set_limit("6M");
        both("3M");
        assert_eq!(s.limit(), "6M");
    }

    /// Two locations busy at once on one machine: each keeps its whole limit; two uses of
    /// one, in what counts as two programs' lists, share it.
    #[test]
    fn a_limit_is_shared_only_by_its_locations_transfers() {
        let machine = Machine::on(0);
        let speed = |id: &str| Speed::with(id, "8M", Some(machine.clone()), Live::new());
        let (nas, again, drive) = (speed("loc-nas"), speed("loc-nas"), speed("loc-drive"));
        let heard: [Arc<Heard>; 3] = Default::default();
        let on_nas = nas.join(&heard[0]);
        let on_drive = drive.join(&heard[2]);
        let _a = on_nas.busy();
        let _b = on_drive.busy();
        let said = |i: usize| heard[i].0.lock_ok().clone();
        assert_eq!((said(0), said(2)), ("8M".into(), "8M".into()));
        let on_nas_again = again.join(&heard[1]);
        let _c = on_nas_again.busy();
        assert_eq!(said(1), "4M");
        // (Given again to the others when they next look.)
        nas.give();
        drive.give();
        assert_eq!((said(0), said(2)), ("4M".into(), "8M".into()));
    }

    #[test]
    fn members_come_and_go() {
        let s = Speed::new("loc-a", " 8M ");
        assert_eq!(s.limit(), "8M");
        // (No rclone needed: one gone is skipped.)
        let m = {
            s.state.lock_ok().members.push(Joined {
                id: 99,
                rc: Weak::<Rclone>::new(),
                busy: 0,
                given: None,
            });
            Member {
                speed: s.clone(),
                id: 99,
            }
        };
        {
            let _b = m.busy();
            let _c = m.busy();
            assert_eq!(s.state.lock_ok().members[0].busy, 2);
        }
        assert_eq!(s.state.lock_ok().members[0].busy, 0);
        assert_eq!(m.limit(), "8M");
        drop(m);
        assert!(s.state.lock_ok().members.is_empty());
    }
}
