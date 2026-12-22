//! A plan's speed shared by the rclones that send for it on one machine ([`Speed`]): those
//! of this program, which together stay within it, and those of the machine's other
//! programs ([`crate::machine`]).

use crate::Rclone;
use crate::machine::{Counted, Machine};
use idn_common::sync::LockOk as _;
use std::sync::{Arc, Mutex, Weak};

/// A plan's speed limit (as rclone writes it: `5M`; empty: none) shared by the rclones
/// that use it on one machine (a backup's copy, one ending as the next starts), so that
/// together they stay within it: while more than one is busy each takes an even part of
/// it ([`part`]), one alone the whole. A change, of the limit
/// or of which is busy, is given to each running rclone at once ([`Rclone::set_limit`]):
/// it holds for transfers under way. The rclones busy in the machine's other programs
/// (another program's backup, a check of the copies) take their parts too
/// ([`Machine`]): a limit is the machine's, however many programs send.
pub struct Speed {
    state: Mutex<State>,
    /// Its busy rclones counted into the machine's (none: this program's alone).
    machine: Option<Counted>,
    /// Held while the parts are worked out and given: one at a time, each from what is
    /// latest.
    giving: Mutex<()>,
}

struct State {
    limit: String,
    next: u64,
    members: Vec<Joined>,
}

/// What takes a part of a shared speed: an rclone, or a copy made by this crate's own
/// code.
pub trait Limited: Send + Sync {
    /// Its part is `part` from now on (as rclone writes a limit; empty: none), for what
    /// is on its way too.
    fn limited(&self, part: &str);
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
    /// The part last given to it (`None`: none yet).
    given: Option<String>,
}

impl Speed {
    /// `limit` shared, by no rclone yet.
    pub fn new(limit: &str) -> Arc<Speed> {
        Speed::on(limit, Machine::this())
    }

    /// [`Speed::new`], its busy rclones counted with `machine`'s (`None`: with nobody's).
    pub fn on(limit: &str, machine: Option<Arc<Machine>>) -> Arc<Speed> {
        Arc::new_cyclic(|me: &Weak<Speed>| {
            let me = me.clone();
            // (The other programs' count changed: the parts given again, off the
            // machine's thread, which doesn't wait for rclone.)
            let changed = move || {
                if let Some(s) = me.upgrade() {
                    let again = s.clone();
                    let spawned = std::thread::Builder::new()
                        .name("idn-cloud-speed".into())
                        .spawn(move || again.give());
                    if spawned.is_err() {
                        s.give();
                    }
                }
            };
            Speed {
                state: Mutex::new(State {
                    limit: limit.trim().to_owned(),
                    next: 0,
                    members: Vec::new(),
                }),
                machine: machine.map(|m| m.count(Box::new(changed))),
                giving: Mutex::new(()),
            }
        })
    }

    /// The whole limit, as rclone writes it.
    pub fn limit(&self) -> String {
        self.state.lock_ok().limit.clone()
    }

    /// The limit changed (the plan's): given to the rclones sharing it on a thread of its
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
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("idn-cloud-speed".into())
            .spawn(move || me.give());
        if spawned.is_err() {
            self.give();
        }
    }

    /// `rc` shares the speed while the [`Member`] is kept, idle until marked busy
    /// ([`Member::busy`]); given its part now.
    pub fn join<T: Limited + 'static>(self: &Arc<Self>, rc: &Arc<T>) -> Member {
        let rc: Arc<dyn Limited> = rc.clone();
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
        let todo: Vec<(u64, Arc<dyn Limited>, String)> = {
            let st = self.state.lock_ok();
            let busy: Vec<bool> = st.members.iter().map(|m| m.busy > 0).collect();
            // (Counted for the other programs only where there is a limit to share.)
            let own = busy.iter().filter(|b| **b).count();
            let others = self.machine.as_ref().map_or(0, |m| {
                m.set(if st.limit.is_empty() { 0 } else { own });
                m.others()
            });
            parts(&st.limit, &busy, others)
                .into_iter()
                .zip(&st.members)
                .filter(|(p, m)| m.given.as_ref() != Some(p))
                .filter_map(|(p, m)| Some((m.id, m.rc.upgrade()?, p)))
                .collect()
        };
        for (id, rc, part) in todo {
            rc.limited(&part);
            if let Some(m) = self.state.lock_ok().members.iter_mut().find(|m| m.id == id) {
                m.given = Some(part);
            }
        }
    }
}

/// The part of `limit` each rclone sharing it takes, by whether each is `busy`, with
/// `others` busy elsewhere on the machine: the limit cut in as many parts as are busy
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
            assert!(crate::rc::limit_ok(&p), "{p}");
        }
    }

    #[test]
    fn two_busy_share_the_limit_one_alone_takes_it() {
        // One busy alone (the other idle, or none): the whole.
        assert_eq!(parts("8M", &[true, false], 0), ["8M", "8M"]);
        assert_eq!(parts("8M", &[true], 0), ["8M"]);
        assert_eq!(parts("8M", &[false, false], 0), ["8M", "8M"]);
        // Both sending: half each, together the plan's.
        assert_eq!(parts("8M", &[true, true], 0), ["4M", "4M"]);
        // One busy in another program too: a third each; idle here, the other's alone.
        assert_eq!(parts("9M", &[true, true], 1), ["3M", "3M"]);
        assert_eq!(parts("9M", &[true, false], 1), ["4.5M", "4.5M"]);
        assert_eq!(parts("9M", &[false], 1), ["9M"]);
        // No limit: none for either.
        assert_eq!(parts("", &[true, true], 0), ["", ""]);
        assert!(parts("8M", &[], 0).is_empty());
    }

    #[test]
    fn members_come_and_go() {
        let s = Speed::new(" 8M ");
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
