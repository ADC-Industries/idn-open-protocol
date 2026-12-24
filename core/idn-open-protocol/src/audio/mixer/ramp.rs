//! A small step down of a lane's target, moved in gradually.

use super::*;

/// The largest step down moved in gradually, ms: an adapting target's own (1 ms every
/// [`ADAPT_STEP`]) and a margin given back. (A little over it: the steps are differences
/// of measured figures.)
const RAMP_MAX_MS: f64 = 1.01;
/// The same for a fall that comes from others ([`Ramp::others`]): a floor held for lanes
/// elsewhere follows their need down in steps of up to 10 s of it.
const RAMP_MAX_OTHERS_MS: f64 = 15.0;
/// How many times the slew a target far behind the one asked for moves at, at most
/// ([`Ramp::fastest`]).
pub(super) const RAMP_FAST: f64 = 4.0;

/// The target a lane plays at, behind the one it is asked to hold: a step down of up to
/// [`RAMP_MAX_MS`] moves in at [`LaneConfig::slew_ppm`], everything else at once (a rise is
/// needed now, a larger fall is cut). (Taken at once, a 1 ms step swung the correction to
/// −700 ppm and more within a second, every 5 s while a target came down.)
///
/// More than 2 ms behind, it moves faster the further behind it is, up to
/// [`fastest`](Self::fastest) at 5 ms: a target that comes down quickly is followed at a
/// steady speed, a few ms behind, with no switch between two speeds. By what is left alone,
/// so the lanes of one group, asked for the same, stay in line.
#[derive(Default)]
pub(super) struct Ramp {
    /// The target played at and the one asked for, ms, and when last looked at (none: not
    /// yet).
    at: f64,
    goal: f64,
    when: Option<Instant>,
    /// How fast it moves now, ppm (1000: 1 ms a second).
    pub(super) ppm: f64,
    /// The fastest it may move, ppm (under the slew: the slew).
    pub(super) fastest: f64,
    /// A fall now is not the lane's own settling nor a latency set, but what lanes together
    /// hold coming down: moved in gradually up to [`RAMP_MAX_OTHERS_MS`].
    pub(super) others: bool,
    /// How far it has moved gradually in all, ms, and that summed over the looks since
    /// [`mean`](Self::mean) was last asked: the offsets judged are means over a second, and
    /// so must what is taken out of them be.
    pub(super) slid: f64,
    sum: f64,
    n: u32,
}

impl Ramp {
    /// The target to play at now, with `goal` asked for. `playing` false: nothing is heard,
    /// so nothing needs moving gradually.
    pub(super) fn step(&mut self, goal: f64, ppm: f64, playing: bool, now: Instant) -> f64 {
        let first = self.when.is_none();
        let dt = self
            .when
            .replace(now)
            .map_or(0.0, |t| now.duration_since(t).as_secs_f64());
        // (First the way to the goal there was: a step that comes just as the last has
        // moved in goes on without a stop.)
        if self.sliding() {
            let left = self.at - self.goal;
            let by = (self.ppm * dt / 1000.0).min(left);
            self.at = if by < left { self.at - by } else { self.goal };
            self.slid += by;
        }
        let slew = ppm.max(0.0);
        let drop = self.goal - goal;
        let most = if self.others {
            RAMP_MAX_OTHERS_MS
        } else {
            RAMP_MAX_MS
        };
        self.goal = goal;
        if first || !playing || slew == 0.0 || drop > most || self.at < goal {
            self.at = goal;
        }
        self.ppm = (slew * (self.left() - 1.0).clamp(1.0, RAMP_FAST)).min(self.fastest.max(slew));
        self.sum += self.slid;
        self.n += 1;
        self.at
    }

    /// The target played at, as last stepped.
    #[cfg(test)]
    pub(super) fn at_ms(&self) -> f64 {
        self.at
    }

    /// Still on its way.
    pub(super) fn sliding(&self) -> bool {
        self.at > self.goal
    }

    /// What is left to move, ms.
    pub(super) fn left(&self) -> f64 {
        (self.at - self.goal).max(0.0)
    }

    /// The mean of `slid` since last asked.
    pub(super) fn mean(&mut self) -> f64 {
        let mean = if self.n > 0 {
            self.sum / f64::from(self.n)
        } else {
            self.slid
        };
        (self.sum, self.n) = (0.0, 0);
        mean
    }

    /// The lane holds `ms` more than the target played at: moved in from there instead.
    /// False (nothing done) where steps are taken at once.
    pub(super) fn glide_from_above(&mut self, ms: f64) -> bool {
        if self.ppm == 0.0 || ms <= 0.0 {
            return false;
        }
        self.at += ms;
        self.slid -= ms;
        (self.sum, self.n) = (0.0, 0);
        true
    }
}
