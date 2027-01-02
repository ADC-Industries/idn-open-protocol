//! When a program composed on the GPU without the extra frame goes out a frame late, and when it
//! comes back: at each change something is lost (going late a turn has nothing to give, coming
//! back a frame is let go), so a GPU that takes now a little less, now a little more than there
//! is stays late. Where it is late again soon after it came back, the next way back takes twice as
//! long.

use crate::way_back::WayBack;

/// Whether the frames go out in their own turn or in the one after. Asked once a turn.
#[derive(Debug)]
pub struct OwnTurn {
    /// How many turns in a row the GPU is to be done in time before the way back.
    way_back: WayBack,
    /// They go out in the turn after.
    late: bool,
    /// While they do: the turns in a row it has been done in time.
    quick: u32,
}

impl OwnTurn {
    /// In their own turn, until the GPU isn't done in time; then back after `after` turns in a
    /// row that it was (none: with the first), twice as many each time it was late again less than
    /// `most` turns after that, `most` at most.
    pub fn new(after: u32, most: u32) -> OwnTurn {
        let mut way_back = WayBack::default();
        way_back.limits(after, most);
        OwnTurn {
            way_back,
            late: false,
            quick: 0,
        }
    }

    /// This turn's frame is `done` in time, or not; one before it still waits to go out, or
    /// none (`waits`). Whether this turn's own goes out now, one that waits being let go; else
    /// that one goes out, if there is one.
    pub fn now(&mut self, done: bool, waits: bool) -> bool {
        if !done {
            self.busy();
            return false;
        }
        self.quick = self.quick.saturating_add(1);
        // (Nothing waits: nothing is lost by it.)
        if !self.late {
            self.way_back.goes_well();
        } else if !waits || self.quick >= self.way_back.asked() {
            self.late = false;
            self.way_back.back();
        }
        !self.late
    }

    /// The GPU was busy the whole turn, with this frame or with the one before.
    pub fn busy(&mut self) {
        if !self.late {
            self.way_back.trouble();
        }
        (self.late, self.quick) = (true, 0);
    }

    /// The frames go out in the turn after their own.
    pub fn late(&self) -> bool {
        self.late
    }

    /// The GPU was done in time the last turn, whichever frame went out.
    pub fn in_time(&self) -> bool {
        !self.late || self.quick > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What became of the frames of a run.
    #[derive(Debug, Default)]
    struct Run {
        /// Frames that never went out.
        lost: usize,
        /// Turns nothing went out in.
        none: usize,
        /// Frames that went out in the turn after their own.
        late: usize,
    }

    /// The frames of `turns` through the pipeline, each taking the GPU `takes(k)` of a frame,
    /// looked for up to half a frame; none goes out twice or after a newer one.
    fn run(after: u32, turns: usize, mut takes: impl FnMut(usize) -> f64) -> Run {
        let mut own = OwnTurn::new(after, 3600);
        let (mut run, mut waits, mut last) = (Run::default(), None, None);
        for k in 0..turns {
            let out = if own.now(takes(k) <= 0.5, waits.is_some()) {
                run.lost += usize::from(waits.take().is_some());
                Some(k)
            } else {
                run.late += 1;
                waits.replace(k)
            };
            run.none += usize::from(out.is_none());
            assert!(out.is_none() || out > last, "turn {k}");
            last = out.or(last);
        }
        run
    }

    /// A GPU that takes `mean` of a frame, 0.04 more or less (the same row each time).
    fn about(mean: f64) -> impl FnMut(usize) -> f64 {
        let mut x = 1u32;
        move |_| {
            let mut one = || {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                f64::from(x) / f64::from(u32::MAX)
            };
            let sum: f64 = (0..12).map(|_| one()).sum();
            mean + 0.04 * (sum - 6.0)
        }
    }

    /// A GPU that takes about as long as there is loses next to no frame, whether it changes
    /// with each turn or at random; where the way back is taken at the first chance, up to
    /// every other one goes.
    #[test]
    fn a_gpu_at_the_limit_loses_no_frames() {
        const TURNS: usize = 20_000;
        let few = |r: &Run| r.lost * 100 < TURNS && r.none * 100 < TURNS;
        let by_turns = |k: usize| if k.is_multiple_of(2) { 0.49 } else { 0.51 };
        assert!(run(0, TURNS, by_turns).lost > TURNS / 3);
        let r = run(60, TURNS, by_turns);
        assert!(few(&r) && r.lost == 0 && r.none == 1, "{r:?}");
        for (mean, lost_at_once) in [(0.45, 7), (0.5, 22), (0.55, 7)] {
            let r = run(0, TURNS, about(mean));
            assert!(r.lost * 100 > lost_at_once * TURNS, "{mean}: {r:?}");
            let r = run(60, TURNS, about(mean));
            assert!(few(&r), "{mean}: {r:?}");
        }
        // The worst there is: one turn in about sixty too long.
        for mean in [0.4, 0.41, 0.42, 0.43] {
            let r = run(60, TURNS, about(mean));
            assert!(few(&r), "{mean}: {r:?}");
        }
    }

    /// One frame too long: one turn without a picture, sixty frames late, one let go, and then
    /// each in its own turn again. A quick one among slow ones changes nothing.
    #[test]
    fn it_comes_back_once_after_a_good_while() {
        let r = run(60, 1000, |k| if k == 10 { 0.9 } else { 0.2 });
        assert_eq!((r.lost, r.none, r.late), (1, 1, 60));
        let r = run(60, 1000, |k| if k % 50 == 10 { 0.9 } else { 0.2 });
        assert_eq!((r.lost, r.none), (0, 1));
        // Late again and again, a second and a half or a quarter of a minute apart: it changes
        // a few times and then stays late, where it changed each time.
        for (every, most) in [(90, 1), (1000, 5)] {
            let r = run(60, 100_000, |k| if k % every == 10 { 0.9 } else { 0.2 });
            assert!(r.lost <= most && r.none <= most + 1, "{every}: {r:?}");
        }
        // And once that is over it comes back, and after a long good time as soon as at first.
        let late = |k: usize| k == 20_000 || (k < 9000 && k % 90 == 10);
        let r = run(60, 30_000, |k| if late(k) { 0.9 } else { 0.2 });
        assert_eq!((r.lost, r.none), (3, 3), "{r:?}");
        assert!(r.late < 9000 + 120 + 60, "{r:?}");
        // Done in time but still going out late: said as in time.
        let mut own = OwnTurn::new(60, 3600);
        assert!(!own.now(false, false) && own.late() && !own.in_time());
        assert!(!own.now(true, true) && own.late() && own.in_time());
        // Nothing waits any more (the program's size was changed): back at once.
        assert!(own.now(true, false) && !own.late());
    }
}
