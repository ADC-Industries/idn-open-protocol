//! Sound that is held up again and again for a while.
//!
//! What a network needs is learned slowly on purpose ([`crate::delay::Learned`]): one late
//! second raises nothing, and what two of them asked for stays for a quarter of an hour. A
//! sender that is short of processor for some seconds fits neither. All its sound comes, but in
//! bursts, tens of milliseconds late: until it is learned most of it is thrown away, though it is
//! here and could be heard; and once it is learned, the sound stays late long after the sender is
//! in time again.
//!
//! So a wait of its own covers it, for a short while. It is there with the first block that came
//! too late: the sound has been missing until then anyway, and goes on from where it stopped. It
//! is let go of at once when nothing has been so late for a few seconds. When it was let go of too
//! soon it is kept twice as long the next time, and so on. What is learned is learned as ever
//! beside it: a single hiccup raises nothing for good.
//!
//! Two kinds of late sound are not covered, since nothing would be heard of them otherwise either:
//! a single block that others have overtaken, or a few of little lateness (they are made up from
//! the sound before them), and what a network that was dead for a moment held up
//! ([`crate::dead`]; whoever asks here leaves it out).

use crate::delay::NetWait;
use crate::time::Ns;

/// Too late by no more than this is in time, in nanoseconds (inside the safety).
const IN_TIME: i64 = 250_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BriefSettings {
    /// A block that is later by this than is waited for asks for a longer wait at once, in
    /// nanoseconds. 0: there is no such wait at all.
    pub from_ns: i64,
    /// Blocks that are later by less do so when this much sound in a row was too late, in
    /// nanoseconds: more than is made up without being heard.
    pub row_ns: i64,
    /// How long the wait stays after the last block that needed it, in nanoseconds.
    pub keep_ns: i64,
    /// When it is needed again, twice as long each time, up to this,
    pub most_keep_ns: i64,
    /// if that is no longer than this after it was let go of. After that as the first time.
    pub again_ns: i64,
    /// Where it was too short, it is made longer by this than was needed, in nanoseconds.
    pub room_ns: i64,
}

impl Default for BriefSettings {
    fn default() -> Self {
        Self {
            from_ns: 10_000_000,
            row_ns: 20_000_000,
            keep_ns: 3_000_000_000,
            most_keep_ns: 900_000_000_000,
            again_ns: 900_000_000_000,
            room_ns: 5_000_000,
        }
    }
}

/// The wait for sound that is held up for a while. See the module's text. Takes no memory.
#[derive(Clone, Copy, Debug)]
pub struct Brief {
    settings: BriefSettings,
    /// What may be waited at all.
    wait: NetWait,
    /// What is waited; 0: nothing by this.
    ns: i64,
    /// When a block last needed it, and how long it stays after that.
    needed_at: Ns,
    keep_ns: i64,
    let_go_at: Option<Ns>,
    /// The sound in a row that came later than is waited for otherwise, and the latest of it.
    row_ns: i64,
    most: i64,
}

impl Brief {
    /// `wait`: the setting of the wait for the network. It holds for this one too: no more than
    /// a ceiling, and nothing on top of a fixed figure.
    pub fn new(settings: BriefSettings, wait: NetWait) -> Self {
        Self {
            settings,
            wait,
            ns: 0,
            needed_at: 0,
            keep_ns: settings.keep_ns.max(0),
            let_go_at: None,
            row_ns: 0,
            most: 0,
        }
    }

    /// A block of `length_ns` came at `now`, `late_ns` late, in its turn, where `learned_ns`
    /// are needed by what was learned. `true`: more is waited from here on, and it can be heard.
    pub fn note(&mut self, late_ns: i64, learned_ns: i64, length_ns: i64, now: Ns) -> bool {
        let s = self.settings;
        if s.from_ns <= 0 {
            return false;
        }
        let late = self.wait.allowed(late_ns.max(0));
        let over = late - self.wait.allowed(learned_ns.max(0));
        if over <= IN_TIME {
            (self.row_ns, self.most) = (0, 0);
            return false;
        }
        self.row_ns = self.row_ns.saturating_add(length_ns.max(0));
        self.most = self.most.max(late);
        if over < s.from_ns && self.row_ns < s.row_ns {
            return false;
        }
        self.needed_at = now;
        if self.most <= self.ns {
            return false;
        }
        self.ns = if self.ns == 0 {
            let soon = |at: Ns| now - at < Ns::from(s.again_ns);
            self.keep_ns = if self.let_go_at.is_some_and(soon) {
                let most = s.most_keep_ns.max(self.keep_ns);
                self.keep_ns.saturating_mul(2).min(most)
            } else {
                s.keep_ns.max(0)
            };
            self.most
        } else {
            // (It goes on, and gets worse: ahead of it, so there are few steps.)
            let with_room = self.most.saturating_add(s.room_ns.max(0));
            self.wait.allowed(with_room)
        };
        true
    }

    /// Whether it is no longer needed at `now`: said once, and nothing is waited by this from
    /// then on. Whoever holds the delay lets go of it at once
    /// ([`Held::not_needed`](crate::delay::Held::not_needed)).
    pub fn let_go(&mut self, now: Ns) -> bool {
        // (A clock that went back.)
        self.needed_at = self.needed_at.min(now);
        if self.ns == 0 || now - self.needed_at < Ns::from(self.keep_ns) {
            return false;
        }
        self.ns = 0;
        (self.row_ns, self.most) = (0, 0);
        self.let_go_at = Some(now);
        true
    }

    /// What is to be waited for at least, in nanoseconds; 0: nothing by this.
    pub fn ns(&self) -> i64 {
        self.ns
    }

    /// Lateness means something else from here on: nothing is waited by this, and nothing was.
    /// Says whether something was.
    pub fn forget(&mut self) -> bool {
        let waited = self.ns > 0;
        *self = Self::new(self.settings, self.wait);
        waited
    }

    /// All sound comes `by_ns` later from now on, for a reason that is known
    /// ([`Learned::all_later_by`](crate::delay::Learned::all_later_by)).
    pub fn all_later_by(&mut self, by_ns: i64) {
        if self.ns > 0 {
            self.ns = self.wait.allowed(self.ns.saturating_add(by_ns).max(1));
        }
        (self.row_ns, self.most) = (0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;
    const FRAME: i64 = 5 * MS;

    fn at(ms: i64) -> Ns {
        Ns::from(ms * MS)
    }

    fn brief(wait: NetWait) -> Brief {
        Brief::new(BriefSettings::default(), wait)
    }

    /// The first block of a burst is waited for at once, and the rest of it is in time. Three
    /// seconds after the last one it is let go of, once.
    #[test]
    fn it_is_there_with_the_first_late_block_and_goes_soon() {
        let mut b = brief(NetWait::Auto);
        assert!(!b.note(3 * MS, 3 * MS, FRAME, at(0)));
        assert!(b.note(60 * MS, 3 * MS, FRAME, at(60)));
        for k in 1..12 {
            assert!(!b.note((60 - 5 * k) * MS, 3 * MS, FRAME, at(60)));
        }
        assert_eq!(b.ns(), 60 * MS);
        assert!(!b.let_go(at(3_059)));
        assert_eq!(b.ns(), 60 * MS);
        assert!(b.let_go(at(3_060)));
        assert_eq!(b.ns(), 0);
        assert!(!b.let_go(at(3_061)));
    }

    /// One that needs more: a little more than that. Needed again soon after it was let go of,
    /// it stays twice as long; after a long time as long as at first.
    #[test]
    fn it_grows_and_stays_longer_when_it_comes_back() {
        let mut b = brief(NetWait::Auto);
        assert!(b.note(40 * MS, 0, FRAME, at(0)));
        assert!(b.note(70 * MS, 0, FRAME, at(1_000)));
        assert_eq!(b.ns(), 75 * MS);
        assert!(b.let_go(at(4_000)));
        assert!(b.note(40 * MS, 0, FRAME, at(20_000)));
        assert_eq!(b.ns(), 40 * MS);
        assert!(!b.let_go(at(25_999)));
        assert!(b.let_go(at(26_000)));
        assert!(b.note(40 * MS, 0, FRAME, at(1_000_000)));
        assert!(b.let_go(at(1_003_000)));
    }

    /// Little lateness asks for it when it goes on, not when it is over at once.
    #[test]
    fn a_few_blocks_that_are_a_little_late_raise_nothing() {
        let mut b = brief(NetWait::Auto);
        for k in 0..200 {
            let late = if k % 4 == 3 { 0 } else { 6 * MS };
            assert!(!b.note(late, 0, FRAME, at(5 * k)), "{k}");
        }
        let rose: Vec<i64> = (200..210)
            .filter(|k| b.note(6 * MS, 0, FRAME, at(5 * k)))
            .collect();
        assert_eq!((rose, b.ns()), (vec![203], 6 * MS));
    }

    /// What is learned needs no help, and what was set by hand holds.
    #[test]
    fn it_keeps_to_what_may_be_waited() {
        let mut b = brief(NetWait::Auto);
        assert!(!b.note(60 * MS, 60 * MS, FRAME, at(0)));
        let mut fixed = brief(NetWait::Fixed(10 * MS));
        assert!(!fixed.note(60 * MS, 0, FRAME, at(0)));
        assert_eq!(fixed.ns(), 0);
        let mut most = brief(NetWait::Ceiling(95 * MS));
        assert!(most.note(94 * MS, 0, FRAME, at(0)));
        assert!(most.note(150 * MS, 0, FRAME, at(100)));
        assert_eq!(most.ns(), 95 * MS);
        assert!(!most.note(150 * MS, 0, FRAME, at(200)));
        // (Its ceiling is learned by now.)
        assert!(!most.note(150 * MS, 150 * MS, FRAME, at(300)));
    }

    /// Another line, and a clock that is set back.
    #[test]
    fn it_goes_with_the_line() {
        let mut b = brief(NetWait::Auto);
        assert!(b.note(60 * MS, 0, FRAME, at(5_000)));
        b.all_later_by(20 * MS);
        assert_eq!(b.ns(), 80 * MS);
        // (Two seconds back: counted from there.)
        assert!(!b.let_go(at(3_000)));
        assert!(b.let_go(at(6_000)));
        assert!(!b.forget());
        assert!(b.note(60 * MS, 0, FRAME, at(7_000)));
        assert!(b.forget());
        assert_eq!(b.ns(), 0);
    }
}
