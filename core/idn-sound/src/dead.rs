//! Moments in which a network is dead.
//!
//! A cable is pulled for a moment, a radio link looks for another channel, a switch starts
//! again: for most of a second nothing comes, and then all that was held up comes at once.
//! Each of those blocks is late, by up to as long as the moment was. That is no jitter, and
//! no delay is to cover it: after two such moments an hour apart all sound would be heard
//! most of a second later from then on. What was held up is missing, and that is all.
//!
//! So what comes of such a moment is not learned ([`crate::delay::LearnSettings::dead_ns`]):
//! the blocks that were due before sound came again, and those after them for as long as
//! each is less late than the one before, while the queue empties. Where they stay late after
//! it, the way here has become longer, and that is learned as ever.

use crate::time::Ns;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// A queue empties while the least lateness falls by this much, in nanoseconds,
const EBBS_BY: i64 = 1_000_000;
/// within this time.
const EBBS_FOR: Ns = 50_000_000;
/// How many dead moments are known by their time.
const KEPT: usize = 4;

/// The dead moments of a source so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeadMoments {
    pub count: u64,
    /// For how long nothing came in the longest of them, in nanoseconds.
    pub longest_ns: i64,
}

impl DeadMoments {
    /// The longest, in ms (to a tenth).
    pub fn longest_ms(&self) -> f64 {
        (self.longest_ns as f64 / 1e5).round() / 10.0
    }
}

/// They as the thread that receives tells them, for a state.
#[derive(Debug, Default)]
pub struct DeadTold {
    count: AtomicU64,
    longest_ns: AtomicI64,
}

impl DeadTold {
    pub fn tell(&self, moments: DeadMoments) {
        self.count.store(moments.count, Ordering::Relaxed);
        self.longest_ns.store(moments.longest_ns, Ordering::Relaxed);
    }

    pub fn now(&self) -> DeadMoments {
        DeadMoments {
            count: self.count.load(Ordering::Relaxed),
            longest_ns: self.longest_ns.load(Ordering::Relaxed),
        }
    }
}

/// What is still to come of a dead moment.
#[derive(Clone, Copy, Debug)]
struct Ebb {
    /// When sound came again, and until when what it held up may empty.
    from: Ns,
    until: Ns,
    /// The least lateness since, and when it last fell.
    least: i64,
    least_at: Ns,
}

/// Tells what comes of a dead moment. See the module's text. Takes no memory.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Dead {
    /// When the last block came, and how late it was.
    last: Option<(Ns, i64)>,
    ebb: Option<Ebb>,
    /// From when to when blocks came of the last dead moments, the newest first.
    spans: [Option<(Ns, Ns)>; KEPT],
    moments: DeadMoments,
    /// Those before the newest one, and for how long nothing came in that.
    before: DeadMoments,
    newest_ns: i64,
}

impl Dead {
    /// A block came at `now`, `late` late, where nothing for longer than `dead_ns` is a dead
    /// moment (0: there are none). `true`: it was held up in one, or waited behind what was.
    pub(crate) fn note(&mut self, late: i64, now: Ns, dead_ns: i64) -> bool {
        let last = self.last.replace((now, late));
        if dead_ns <= 0 {
            self.ebb = None;
            return false;
        }
        if let Some((at, before)) = last
            && now - at > Ns::from(dead_ns)
            // (After a pause a block is as late as it was before.)
            && late.saturating_sub(before) > dead_ns / 2
        {
            self.newest_ns = (now - at).min(Ns::from(i64::MAX)) as i64;
            self.before = self.moments;
            self.moments.count += 1;
            self.moments.longest_ns = self.moments.longest_ns.max(self.newest_ns);
            self.ebb = Some(Ebb {
                from: now,
                until: now + (now - at),
                least: late,
                least_at: now,
            });
            self.spans.rotate_right(1);
            self.spans[0] = Some((now, now));
            return true;
        }
        let Some(ebb) = &mut self.ebb else {
            return false;
        };
        if late <= ebb.least.saturating_sub(EBBS_BY) {
            (ebb.least, ebb.least_at) = (late, now);
        }
        let held_up = now - Ns::from(late) < ebb.from;
        let empties = now <= ebb.until && now - ebb.least_at < EBBS_FOR;
        if now < ebb.from || (now > ebb.until && !held_up) {
            // (Over, or a clock that went back.)
            self.ebb = None;
            return false;
        }
        if !(held_up || empties) {
            return false;
        }
        if let Some((_, to)) = &mut self.spans[0] {
            *to = now;
        }
        true
    }

    /// Whether what a dead moment held up may still be emptying at `now`.
    pub(crate) fn empties(&self, now: Ns) -> bool {
        self.ebb
            .is_some_and(|ebb| (ebb.from..=ebb.until).contains(&now))
    }

    /// Whether a block that came at `at`, `late` late, was of one of the last dead moments.
    pub(crate) fn was(&self, late: i64, at: Ns, dead_ns: i64) -> bool {
        dead_ns > 0
            && late > dead_ns / 2
            && (self.spans.iter().flatten()).any(|(from, to)| (*from..=*to).contains(&at))
    }

    /// All sound since `from` comes `by_ns` later for good. If the newest dead moment was
    /// since then and no longer than twice that, it was none: the source had paused, and its
    /// numbers go on from where they were.
    pub(crate) fn later_since(&mut self, from: Ns, by_ns: i64) {
        let since = self.spans[0].is_some_and(|(began, _)| began >= from);
        if since && by_ns >= self.newest_ns / 2 {
            self.moments = self.before;
            self.spans[0] = None;
            self.ebb = None;
        }
    }

    /// The times given are read from another clock from here on.
    pub(crate) fn another_clock(&mut self) {
        (self.last, self.ebb, self.spans) = (None, None, [None; KEPT]);
    }

    pub(crate) fn moments(&self) -> DeadMoments {
        self.moments
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;
    const DEAD: i64 = 200 * MS;

    /// Blocks of 5 ms: block `i`, due at `5 i` ms, comes `late(i)` ms late, in order. Gives
    /// which of them were of a dead moment, and what was counted.
    fn run(blocks: i64, dead_ns: i64, late: impl Fn(i64) -> i64) -> (Vec<i64>, DeadMoments) {
        let (mut dead, mut now, mut of_one) = (Dead::default(), 0, Vec::new());
        for i in 0..blocks {
            let due = Ns::from(i * 5 * MS);
            now = (due + Ns::from(late(i) * MS)).max(now);
            if dead.note((now - due) as i64, now, dead_ns) {
                of_one.push(i);
            }
        }
        (of_one, dead.moments())
    }

    /// Late by what is left of `long` ms of nothing that begin with block `from`.
    fn held(i: i64, from: i64, long: i64) -> i64 {
        match i >= from {
            true => (long - (i - from) * 5).max(0),
            false => 0,
        }
    }

    /// What was held up for 700 ms is of a dead moment, block for block, and hardly more. For
    /// 150 ms it is not, nor for 700 where that is turned off.
    #[test]
    fn what_a_dead_network_held_up_is_told() {
        let (of_one, moments) = run(1_000, DEAD, |i| 1 + held(i, 200, 700));
        assert_eq!(of_one[0], 200);
        assert!(
            (340..=352).contains(of_one.last().expect("some")),
            "{of_one:?}"
        );
        assert_eq!(moments.count, 1);
        assert!((700 * MS..=706 * MS).contains(&moments.longest_ns));
        assert!(run(1_000, DEAD, |i| 1 + held(i, 200, 150)).0.is_empty());
        let off = run(1_000, 0, |i| 1 + held(i, 200, 700));
        assert_eq!(off, (Vec::new(), DeadMoments::default()));
    }

    /// A queue that empties at five times the pace it fills: what comes late behind what was
    /// held up is of the moment too, until it is empty.
    #[test]
    fn what_waits_behind_it_is_told_too() {
        let slowly = |i: i64| match i >= 200 {
            true => (700 - (i - 200) * 4).max(0),
            false => 0,
        };
        let (of_one, moments) = run(1_000, DEAD, slowly);
        assert_eq!(moments.count, 1);
        assert!(
            (375..=387).contains(of_one.last().expect("some")),
            "{of_one:?}"
        );
    }

    /// A way that takes 30 ms longer after the moment: what is due after it is none of it
    /// within a tenth of a second.
    #[test]
    fn a_way_that_is_longer_afterwards_is_not_of_it() {
        let late = |i: i64| 1 + held(i, 200, 700).max(if i >= 200 { 30 } else { 0 });
        let (of_one, moments) = run(1_000, DEAD, late);
        assert_eq!(moments.count, 1);
        assert!(*of_one.last().expect("some") <= 360, "{of_one:?}");
    }

    /// Pauses in which a source sends nothing are none, also where its way is long, and
    /// sound that comes seldom is no row of them.
    #[test]
    fn a_pause_is_no_dead_moment() {
        for late in [0, 150 * MS] {
            let mut dead = Dead::default();
            for i in 0..100 {
                let pause = Ns::from(i / 10) * 700_000_000;
                let now = Ns::from(i * 5 * MS) + pause;
                assert!(!dead.note(late, now, DEAD), "{i}");
            }
            for i in 0..10 {
                let now = 100_000_000_000 + Ns::from(i) * 500_000_000;
                assert!(!dead.note(late, now, DEAD), "{i}");
            }
            assert_eq!(dead.moments(), DeadMoments::default());
        }
    }

    /// A source whose numbers stood still while it paused comes later by all of it, for good:
    /// that was no dead moment. One that was, and after which the way is a little longer,
    /// stays one.
    #[test]
    fn a_moment_that_was_a_pause_is_taken_back() {
        let mut dead = Dead::default();
        dead.note(0, 0, DEAD);
        assert!(dead.note(700 * MS, 705_000_000, DEAD));
        assert!(dead.was(700 * MS, 705_000_000, DEAD));
        let one = dead;
        dead.later_since(0, 30 * MS);
        assert_eq!(dead.moments().count, 1);
        dead.later_since(706_000_000, 700 * MS);
        assert_eq!(dead.moments().count, 1, "another one, later");
        dead.later_since(0, 700 * MS);
        assert_eq!(dead.moments(), DeadMoments::default());
        assert!(!dead.was(700 * MS, 705_000_000, DEAD));
        let mut dead = one;
        dead.another_clock();
        assert_eq!(dead.moments().count, 1, "counted all the same");
        assert!(!dead.note(900 * MS, 5_000_000_000, DEAD));
    }
}
