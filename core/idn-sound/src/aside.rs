//! Sound that goes on where it was while its source's numbers have jumped.
//!
//! When a source's clock is set, its numbers jump and its sound does not: the next block
//! is still what follows the one before. Placed by its new number at once, it would lie far
//! behind what is played now (too late, nothing is heard) or far ahead of it (nothing is
//! heard until then). And the new numbers may be wrong, or right again in a moment.
//!
//! So from such a jump on the sound is placed by its count, and the numbers are put aside
//! until it is known what they are worth. If they stay where time and network allow, the
//! source is placed by them again, with a short hole at the change. If not, it is no longer
//! believed, and its sound goes on from where it is ([`crate::ends::TrustSettings`]).
//!
//! Numbers that go **back** need no large jump for that. A network makes sound late, and
//! the numbers go on without a break; time that passed makes them jump ahead. Nothing but
//! the source's own clock moves them back, and then every block is older by just as much
//! as it was, for good: taken by its number all of it would come after its place. So a
//! millisecond is enough ([`Creep`]). But for a stage on the way that begins to hold the
//! sound back: what comes out of it next is older too, and says so in what was added to
//! it. Those numbers are as right as before ([`unexplained`]). One such step may be the first of many: those
//! numbers are taken again only when they have stood still for as long as a slide takes to
//! show.

use crate::time::{Ns, length_ns, samples_up};

/// Numbers put aside.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Aside {
    /// How far they lie ahead of where the sound goes on, in samples.
    pub by: i64,
    /// The least lateness before the jump, in nanoseconds: by the count it still is that.
    pub usual_ns: i64,
    /// The running stretch: since when, and the least lateness by the new numbers.
    since: Ns,
    least_ns: Option<i64>,
    /// Put aside for a small step back: how far ahead they lay as the running stretch began.
    crept: Option<i64>,
}

/// A jump of a source's numbers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Jump {
    /// By how many samples, and at what rate.
    pub by: i64,
    pub rate: u32,
    /// How old the block after it is as it arrives, by its number, in nanoseconds, and the
    /// least that was before.
    pub off_ns: i64,
    pub usual_ns: i64,
}

/// What is left of a jump of the numbers by `jump` samples once a stage that holds the sound
/// back for longer than before, by `added_ns` nanoseconds (less than 0: shorter), is taken
/// off it. Only where both are `least_ns` or more: less in what was added is how exactly it
/// is known.
pub(crate) fn unexplained(jump: i64, added_ns: i64, least_ns: i64, rate: u32) -> i64 {
    let least_ns = least_ns.max(1);
    let size = jump.saturating_abs();
    let against = (jump < 0) == (added_ns > 0) && added_ns != 0;
    if !against || added_ns.saturating_abs() < least_ns || size < samples_up(least_ns, rate) {
        return jump;
    }
    let held = samples_up(added_ns.saturating_abs(), rate);
    jump.signum() * size.saturating_sub(held).max(0)
}

impl Aside {
    /// What is put aside after a `jump` at `now`, `was` before it. A block later than the
    /// jump explains by `pause_ns` or more: the source paused as well.
    pub(crate) fn after(was: Option<Self>, jump: Jump, pause_ns: i64, now: Ns) -> Option<Self> {
        let ns = |samples: i64| length_ns(samples, jump.rate);
        let (by, usual_ns) = was.map_or((0, jump.usual_ns), |a| (a.by, a.usual_ns));
        // How late the block is where the sound goes on, more or less than usual, with the
        // jump taken for time that passed.
        let late = |by: i64| jump.off_ns.saturating_add(ns(by)).saturating_sub(usual_ns);
        // (Sound that was lost comes no earlier than usual, or hardly.)
        let hardly = (ns(jump.by) / 2).min(pause_ns / 2);
        if jump.by > 0 && late(by) >= -hardly {
            // It did pass: sound was lost, or the source paused.
            return was;
        }
        let mut by = by.saturating_add(jump.by);
        let over = late(by);
        if over >= pause_ns {
            by = by.saturating_sub(samples_up(over, jump.rate));
        }
        // (Back where they were, but for a sample or so: nothing is aside.)
        (ns(by).saturating_abs() >= 1_000_000).then_some(Self {
            by,
            usual_ns,
            since: now,
            least_ns: None,
            crept: None,
        })
    }

    /// What is put aside after a small step back at `now`: `by` samples (less than 0),
    /// where the least lateness was `usual_ns` before.
    pub(crate) fn creeping(by: i64, usual_ns: i64, now: Ns) -> Self {
        Self {
            by,
            usual_ns,
            since: now,
            least_ns: None,
            crept: Some(by),
        }
    }

    /// Nothing is put aside, and the least lateness is `usual_ns`: where sound placed by its
    /// numbers goes on from ([`crate::ends::TrustSettings::carry_ns`]).
    pub(crate) fn level(usual_ns: i64, now: Ns) -> Self {
        Self {
            by: 0,
            usual_ns,
            since: now,
            least_ns: None,
            crept: None,
        }
    }

    /// Whether they were put aside for small steps: then every jump counts
    /// ([`Aside::follow`]), and it takes longer until they are taken again.
    pub(crate) fn crept(&self) -> bool {
        self.crept.is_some()
    }

    /// The numbers have moved by `jump` samples more at `now`. From `least` samples on in
    /// all the wait for them to stand still begins anew.
    pub(crate) fn follow(&mut self, jump: i64, least: i64, now: Ns) {
        self.by = self.by.saturating_add(jump);
        let moved = |from: i64| self.by.saturating_sub(from).saturating_abs();
        if self.crept.is_some_and(|from| moved(from) >= least) {
            self.crept = Some(self.by);
            (self.since, self.least_ns) = (now, None);
        }
    }

    /// A block that is `off_ns` old by its number. Once for each stretch of `for_ns`: the
    /// least that was in it.
    pub(crate) fn note(&mut self, off_ns: i64, now: Ns, for_ns: i64) -> Option<i64> {
        self.least_ns = Some(self.least_ns.map_or(off_ns, |least| least.min(off_ns)));
        if now >= self.since && now - self.since < Ns::from(for_ns) {
            return None;
        }
        self.since = now;
        self.least_ns.take()
    }
}

/// The small jumps of a source's numbers, by which those that go back are told from those
/// that only jump about.
///
/// Numbers that are read off a clock with every block jump both ways all the time, and mean
/// nothing by it: taken as they are they lie right on average. Those of a source that counts
/// its samples go on without a jump, and one that comes is meant.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Creep {
    /// From how many samples on a step back counts ([`TrustSettings::back_least_ns`]); 0:
    /// none does.
    ///
    /// [`TrustSettings::back_least_ns`]: crate::ends::TrustSettings::back_least_ns
    pub least: i64,
    /// The running stretch, since when, and the one before, once there was one.
    since: Option<Ns>,
    now: Jumps,
    before: Option<Jumps>,
}

/// The jumps of one stretch added up, in samples.
#[derive(Clone, Copy, Debug, Default)]
struct Jumps {
    back: i64,
    /// Those by less than half a block at a time, back and ahead. (More ahead may be lost
    /// sound.)
    small_back: i64,
    small_ahead: i64,
}

impl Creep {
    /// A block arrives at `now`: stretches are `for_ns` long. Call it before
    /// [`Creep::note`].
    pub(crate) fn begin(&mut self, now: Ns, for_ns: i64, least: i64) {
        self.least = least;
        match self.since {
            Some(since) if now >= since => {
                if now - since >= Ns::from(for_ns.max(1)) {
                    self.since = Some(now);
                    self.before = Some(std::mem::take(&mut self.now));
                }
            }
            // (The first, or this machine's own time was set back.)
            _ => {
                *self = Self {
                    least,
                    since: Some(now),
                    ..Self::default()
                };
            }
        }
    }

    /// The numbers jumped by `jump` samples before a block of `len`.
    pub(crate) fn note(&mut self, jump: i64, len: i64) {
        let size = jump.saturating_abs();
        let small = if size < (len / 2).max(1) { size } else { 0 };
        let all = &mut self.now;
        if jump < 0 {
            all.back = all.back.saturating_add(size);
            all.small_back = all.small_back.saturating_add(small);
        } else {
            all.small_ahead = all.small_ahead.saturating_add(small);
        }
    }

    /// Whether the numbers don't jump about: a jump of [`Creep::least`] or more is meant.
    pub(crate) fn calm(&self) -> bool {
        self.least > 0
            && self.before.is_some_and(|before| {
                let both = |of: fn(&Jumps) -> i64| of(&self.now).saturating_add(of(&before));
                let (back, ahead) = (both(|j| j.small_back), both(|j| j.small_ahead));
                // (A sample now and then is a time that was rounded.)
                let less = both(|j| j.back).min(ahead);
                less < self.least.saturating_mul(2) || less.saturating_mul(8) <= back.max(ahead)
            })
    }

    /// Whether they have gone back by [`Creep::least`] or more in the running stretch, in
    /// one step or many.
    pub(crate) fn creeps(&self) -> bool {
        self.calm() && self.now.back >= self.least
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const MS: i64 = 1_000_000;

    fn jump(ms: i64, off_ms: i64) -> Jump {
        Jump {
            by: ms * 48,
            rate: RATE,
            off_ns: off_ms * MS,
            usual_ns: 2 * MS,
        }
    }

    fn by(was: Option<Aside>, jump: Jump) -> Option<i64> {
        Aside::after(was, jump, 20 * MS, 0).map(|a| a.by / 48)
    }

    /// A clock that is set either way is put aside by as much; lost sound and a pause that
    /// is in the numbers are not; and with both the pause counts as time.
    #[test]
    fn a_clock_that_is_set_is_told_from_time_that_passed() {
        assert_eq!(by(None, jump(100, -98)), Some(100));
        assert_eq!(by(None, jump(-3_000, 3_002)), Some(-3_000));
        assert_eq!(by(None, jump(50, 2)), None, "lost sound");
        assert_eq!(by(None, jump(700, 4)), None, "a pause");
        // Set back by 500 ms, and silent for 300 ms before it went on.
        assert_eq!(by(None, jump(-200, 502)), Some(-500));
    }

    /// Set, and set back a moment later: nothing is aside any more.
    #[test]
    fn numbers_that_come_back_are_taken_as_before() {
        let aside = Aside::after(None, jump(100, -98), 20 * MS, 0);
        assert!(aside.is_some());
        assert_eq!(by(aside, jump(-100, 2)), None);
        assert_eq!(by(aside, jump(-60, -38)), Some(40));
    }

    /// Numbers that go back as far as a stage holds the sound longer, or ahead as it lets go,
    /// did not jump. What is more than that is left, and all of it where little was added, or
    /// where it goes the other way.
    #[test]
    fn a_stage_that_holds_the_sound_back_explains_as_much() {
        let left = |jump, added_ns| unexplained(jump, added_ns, MS, RATE);
        assert_eq!(left(-48, MS), 0);
        assert_eq!(left(48, -MS), 0);
        assert_eq!(left(-480, 10 * MS), 0);
        assert_eq!(left(-96, MS), -48);
        assert_eq!(left(-48, 3 * MS), 0);
        assert_eq!(left(-48, 0), -48);
        assert_eq!(left(-48, MS / 2), -48);
        assert_eq!(left(-48, -MS), -48);
        assert_eq!(left(48, MS), 48);
        assert_eq!(left(-2, 2 * MS), -2, "it slides");
        assert_eq!(left(0, MS), 0);
        // (45 samples are a little more than a millisecond there.)
        assert_eq!(unexplained(-45, length_ns(45, 44_100), MS, 44_100), 0);
    }

    /// Whether numbers that jump by `jump(i)` samples before block `i`, of 5 ms, are found
    /// to go back within the blocks given.
    fn creeps(blocks: std::ops::Range<i64>, jump: impl Fn(i64) -> i64) -> bool {
        let mut creep = Creep::default();
        let mut found = false;
        for i in 0..blocks.end {
            creep.begin(Ns::from(i * 5 * MS), 500 * MS, 48);
            creep.note(jump(i), 240);
            found |= i >= blocks.start && creep.creeps();
        }
        found
    }

    /// One step back of a millisecond is found at once, and so are many that make one; steps
    /// ahead, lost blocks, a crystal's pace and numbers that jump about are not.
    #[test]
    fn numbers_that_go_back_are_told_from_those_that_jump_about() {
        for size in [48, 96, 480] {
            let once = |i: i64| if i == 200 { -size } else { 0 };
            assert!(!creeps(0..200, once));
            assert!(creeps(200..201, once), "{size} samples");
            assert!(!creeps(0..400, |i| -once(i)), "{size} samples ahead");
        }
        assert!(creeps(200..240, |i| if i >= 200 { -2 } else { 0 }));
        assert!(!creeps(0..2_000, |i| -i64::from(i % 40 == 0)), "a crystal");
        assert!(!creeps(0..2_000, |i| if i % 10 == 3 { 240 } else { 0 }));
        let about = |i: i64| (i * 7_919 % 201) - (i.max(1) - 1) * 7_919 % 201;
        assert!(!creeps(0..2_000, about), "it jumps about");
        assert!(!creeps(0..50, |i| if i == 20 { -96 } else { 0 }), "too new");
    }

    /// Every step counts, and the wait for the numbers to stand still begins anew with each
    /// that is one, not with a sample more or less.
    #[test]
    fn small_steps_add_up() {
        let mut aside = Aside::creeping(-96, 2 * MS, 0);
        assert!(aside.crept());
        assert_eq!(aside.note(4 * MS, 10, 100), None);
        aside.follow(-1, 48, 50);
        assert_eq!(aside.by, -97);
        assert_eq!(aside.note(5 * MS, 100, 100), Some(4 * MS));
        aside.follow(-96, 48, 150);
        assert_eq!(aside.note(6 * MS, 220, 100), None);
        assert_eq!(aside.note(7 * MS, 250, 100), Some(6 * MS));
        assert_eq!(aside.by, -193);
    }
}
