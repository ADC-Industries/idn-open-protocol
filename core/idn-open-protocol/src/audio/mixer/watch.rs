//! Whether a lane's samples may pass through unresampled: its drift measured over
//! steady stretches.

use super::*;

/// How long a lane by time is watched for drift before its samples pass through
/// (`IDN_LANE_THROUGH`).
#[cfg(not(test))]
const CALM: Duration = Duration::from_secs(30);
#[cfg(test)]
const CALM: Duration = Duration::from_secs(3);

/// Whether a lane's samples may pass through unresampled (`IDN_LANE_THROUGH`): measured,
/// never assumed. Its offset is how far the lane is from where it should be, in ms: by
/// site time its lateness, else its mean fill less the level it holds. A correction moves
/// the offset (a positive one raises both), so the offset less the corrections made
/// moves with the drift alone: over a steady stretch, the drift is its slope (a line
/// fitted to each second's: the fill's jitter at the stretch's two ends put 3 of 8 lanes
/// on one clock at 13–19 ppm).
pub(super) struct Watch {
    /// Filtering: since when the lane has been steady, and that stretch's line. Under 10
    /// ppm of drift the samples pass through; passing through proves it, as a third fix
    /// the same way, each within 5 minutes of the last (over about 3 ppm), ends it.
    pub(super) calm: Option<Calm>,
    /// How long that takes: [`CALM`], doubled each time passing through proved the
    /// clocks not one after all (up to 32 times).
    pub(super) calm_for: Duration,
    /// Passing through: when the offset was last set right by a cut or a pad.
    pub(super) fix: Option<Instant>,
    /// Those fixes in a row, each within 5 minutes of the last and the same way: above
    /// zero the sound was late each time, below early ([`hold`](Self::hold)).
    pub(super) fixes: i32,
    /// Passing through by site time, or by the fill: the measure it was decided by.
    pub(super) timed: bool,
    /// Why it last ended ([`LaneStats::through_ended`]).
    pub(super) ended: &'static str,
    /// Passing through ended for drift once: the clocks weren't one, whatever the source
    /// and the consumer say of their pacing. Only the measured calm decides from then on.
    pub(super) doubted: bool,
    /// The level the lane holds as last looked at, ms ([`level`](Self::level)).
    pub(super) held: Option<f64>,
    /// Passing through: how far the level's own changes have moved the offset since it
    /// was last set right, ms. An offset they explain is set right without counting
    /// against the clocks ([`hold`](Self::hold)).
    pub(super) moved: f64,
    /// By time: a change of the level of over 5 ms not yet set right, ms (a first settling
    /// from the start guess, a latency set): the cut or the silence it takes is the
    /// lane's own, not a jump of the clock ([`own_step`](Self::own_step)).
    pub(super) stepped: f64,
    /// Passing through: the offset's line since it was last set right or the level last
    /// changed much, for the drift as it is now ([`through_drift`](Self::through_drift)).
    pub(super) thru: Option<Calm>,
    /// The level changed by half a millisecond or more when last looked at: the second's
    /// mean offset is of both levels, and a lane passing through is not judged by it
    /// ([`level`](Self::level)).
    pub(super) changed: bool,
    /// Passing through: the last offsets of a millisecond or more in a row that nothing
    /// explains, and how many ([`hold`](Self::hold) sets one right only once it stands
    /// still).
    pub(super) still: [f64; STILL_N],
    pub(super) still_n: usize,
    /// Passing through: the re-level (by its `since`) asked for a change of the level
    /// alone ([`filter_own`](Self::filter_own)).
    pub(super) own: Option<Instant>,
    /// Filtering because such a change found no quiet moment, or while the level moves
    /// gradually: not passed through again before it has stood still ([`LEVEL_STILL`]).
    pub(super) slewed: bool,
    /// The level is moving gradually ([`slide`](Self::slide)).
    pub(super) sliding: bool,
    /// Looks at the level (one a second) since it last changed by half a millisecond or
    /// more.
    pub(super) level_still: u32,
}

/// How long a cut or a pad waits for a quiet moment.
pub(super) const QUIET_WAIT: Duration = Duration::from_secs(5);

/// Passing through, an offset against the clocks of up to this many ms that finds no quiet
/// moment is resampled in, not cut ([`Watch::filter_fix`]). By site time a step of over
/// 5 ms is a jump and never comes here; a lane held by its fill has no such rule, and a
/// card whose callbacks beat against the mixer's blocks showed a block's length (5.3 ms)
/// as an offset standing still: cut, and played twice when the beat came round. At the
/// largest correction 20 ms are in within half a minute.
const FIX_FILTERED_MS: f64 = 20.0;

/// Passing through, a level moving down gradually with more than this left to move, ms, is
/// filtered at once ([`Watch::filter_far`]).
const FAR_MS: f64 = 2.5;

/// After [`Watch::filter_own`] or [`Watch::slide`], the seconds the level must have stood
/// still before the samples pass through again: three steps of a target coming down (1 ms
/// every 5 s).
const LEVEL_STILL: u32 = 15;

/// Passing through, an offset nothing explains is set right once it has stood still for
/// this many readings (seconds), within [`STILL_MS`] of each other.
const STILL_N: usize = 8;
const STILL_MS: f64 = 0.3;

/// Steady seconds (readings of the offset, a second apart) before a lane trusted to be on
/// one clock with its consumer passes through ([`Watch::watch`]'s `trusted`).
const TRUSTED_AFTER: f64 = 2.0;

impl Watch {
    pub(super) fn new() -> Watch {
        Watch {
            calm: None,
            calm_for: CALM,
            fix: None,
            fixes: 0,
            timed: false,
            ended: "",
            doubted: false,
            held: None,
            moved: 0.0,
            stepped: 0.0,
            thru: None,
            changed: false,
            still: [0.0; STILL_N],
            still_n: 0,
            own: None,
            slewed: false,
            sliding: false,
            level_still: 0,
        }
    }

    /// Passing through, once a second: the offset. Gives the drift measured (ppm) at the
    /// end of each calm time of readings with nothing set right in between (`fixing`: a
    /// cut or a pad is waiting to be made; the stretch starts again after it, and after
    /// a change of the level).
    pub(super) fn through_drift(&mut self, off: f64, now: Instant, fixing: bool) -> Option<f64> {
        if fixing {
            self.thru = None;
            return None;
        }
        let c = self.thru.get_or_insert_with(|| Calm::new(now));
        c.add(now, off, 0.0);
        if now.duration_since(c.since) < CALM {
            return None;
        }
        let drift = c.drift();
        self.thru = None;
        Some(drift)
    }

    /// The level the lane holds now, ms, looked at each second before the offset is
    /// judged. When it changed (an adapting target brought down 1 ms every 5 s, a margin
    /// added after an underrun, a latency set), the offset moved by as much the other
    /// way, and that is the lane's own doing, not the clocks': taken out of the calm's
    /// line, and remembered for a lane passing through. Counted as drift, a target
    /// walking down from its start guess read as a steady −200 ppm: no lane passed
    /// through for minutes after a start, and one that did was ended with "the clocks
    /// drifted" at the second step and never trusted again.
    ///
    /// Gives whether it changed by over 5 ms (a first settling, a latency set: by time,
    /// what a jump is).
    ///
    /// The second it changed in by half a millisecond or more is not judged while
    /// passing through (`changed`): its mean offset is of both levels, so the change
    /// explained only a part of it. A lane whose level went up 2 to 4 ms was set right
    /// by half of that as a fix against the clocks, and by the rest a second later as
    /// another: two lanes on locked clocks ended with "the clocks drifted" within four
    /// minutes, 7 and 16 such fixes made.
    pub(super) fn level(&mut self, hold: f64) -> bool {
        self.changed = false;
        let Some(was) = self.held.replace(hold) else {
            return false;
        };
        // (A lower level: the lane holds more than it should by that much.)
        let d = was - hold;
        self.changed = d.abs() >= 0.5;
        self.level_still = if self.changed {
            0
        } else {
            self.level_still.saturating_add(1)
        };
        if d == 0.0 {
            return false;
        }
        if let Some(c) = &mut self.calm {
            c.moved += d;
        }
        // (Passing through, a small change is taken out of the line the same way. The
        // stretch started again at each one, and a lane on 10 ms blocks, whose level
        // moves a little every second, never finished one: its drift was never measured
        // again. A big change starts it again: it is cut or padded.)
        match &mut self.thru {
            Some(c) if d.abs() <= 5.0 => c.moved += d,
            _ => self.thru = None,
        }
        self.moved += d;
        if d.abs() > 5.0 || self.stepped != 0.0 {
            self.stepped += d;
        }
        d.abs() > 5.0
    }

    /// Each second after [`level`](Self::level): whether the level is moving gradually (a
    /// small step down, 0.2 ms a second: too little a second to count as a change there).
    /// It doesn't stand still while it does, so a lane that filters goes on filtering for
    /// the whole of a target's way down, and passes through once it has stood still.
    pub(super) fn slide(&mut self, on: bool) {
        self.sliding = on;
        if on {
            self.level_still = 0;
            self.slewed = true;
        }
    }

    /// The lane starts playing (its first sound, or after it ran dry) at the level `hold`,
    /// ms: whatever the level did before made no offset now, and a cut or a pad asked for a
    /// change before it is called off. (A lane that ran dry passing through kept the step
    /// its underrun raised the level by as an offset still to come. The next step down was
    /// then not explained by the level's moves: taken for a fix against the clocks, it was
    /// a cut in steady sound, and the third such ended with "the clocks drifted".)
    pub(super) fn started(&mut self, hold: f64, relevel: &mut Relevel) {
        self.held = Some(hold);
        self.changed = false;
        self.moved = 0.0;
        self.stepped = 0.0;
        self.thru = None;
        self.still_n = 0;
        let own = self.own.take();
        if relevel.is_some_and(|(_, since)| own == Some(since)) {
            *relevel = None;
        }
    }

    /// By time, `late` ms off in a second's mean, over the 5 ms a jump is: whether it is
    /// the level's own change (within 5 ms of it), which is then taken as set right.
    /// Asked once a clean second after the change has been measured.
    pub(super) fn own_step(&mut self, late: f64) -> bool {
        let stepped = std::mem::take(&mut self.stepped);
        let own = stepped != 0.0 && (late - stepped).abs() < 5.0;
        if own {
            self.moved = 0.0;
            self.calm = None;
        }
        own
    }

    /// Filters again, for `why` ([`LaneStats::through_ended`]); after `drift` (the clocks
    /// weren't one) the next try waits longer, and is never trusted again.
    pub(super) fn leave(&mut self, rate: &mut Rate, why: &'static str) {
        if rate.is_through() {
            self.ended = why;
        }
        rate.set_through(false);
        self.calm = None;
        self.thru = None;
        self.moved = 0.0;
        if why == "drift" {
            self.calm_for = (self.calm_for * 2).min(CALM * 32);
            self.doubted = true;
        }
    }

    /// Passing through, a cut or a pad of `off` ms asked for at `since` has found no quiet
    /// moment yet: whether to filter again instead and let the servo bring the offset in.
    /// Only after [`QUIET_WAIT`], and only for a change of the level alone, up to the
    /// 5 ms of a jump. (Made at the front, crossfaded, a target coming down 1 ms every
    /// 5 s was a cut in steady sound every few seconds for minutes: a phase jump in a
    /// tone each time.) It says nothing about the clocks: the lane is trusted as before.
    pub(super) fn filter_own(
        &mut self,
        rate: &mut Rate,
        off: f64,
        since: Instant,
        now: Instant,
    ) -> bool {
        if !rate.is_through()
            || self.own != Some(since)
            || off.abs() > 5.0
            || now.duration_since(since) < QUIET_WAIT
        {
            return false;
        }
        self.own = None;
        self.slewed = true;
        self.leave(rate, "level");
        true
    }

    /// Passing through, a cut or a pad of `off` ms that is not the level's own, asked for at
    /// `since`, has found no quiet moment for [`QUIET_WAIT`]: whether to filter again and
    /// let the servo bring the offset in, up to [`FIX_FILTERED_MS`]. (Made at the front,
    /// crossfaded, it was a dip and a phase step in steady sound: clocks 10 ppm apart, an
    /// ordinary sound card's, made one every two minutes or so in a tone.) The fix still
    /// counts against the clocks ([`hold`](Self::hold)): the third the same way ends
    /// passing through for drift as before.
    pub(super) fn filter_fix(
        &mut self,
        rate: &mut Rate,
        off: f64,
        since: Instant,
        now: Instant,
    ) -> bool {
        if !rate.is_through()
            || self.own == Some(since)
            || off.abs() > FIX_FILTERED_MS
            || now.duration_since(since) < QUIET_WAIT
        {
            return false;
        }
        self.leave(rate, "offset");
        true
    }

    /// Passing through, the level moving down with `left` ms still to go: whether to filter
    /// now, without waiting for a quiet moment. A target that comes down quickly moves the
    /// offset by nearly a millisecond a second: waiting, it would reach a jump's 5 ms and be
    /// cut. As [`filter_own`](Self::filter_own), it says nothing about the clocks.
    pub(super) fn filter_far(&mut self, rate: &mut Rate, left: f64) -> bool {
        if !rate.is_through() || left <= FAR_MS {
            return false;
        }
        self.own = None;
        self.slewed = true;
        self.leave(rate, "level");
        true
    }

    /// Passing through, `off` ms from where it should be: at a millisecond, a cut or a pad
    /// in a quiet moment (`relevel`). The third such fix the same way, each within 5
    /// minutes of the last, ends it for drift: clocks that are not one go one way, and
    /// keep going. (Until found otherwise, the second fix within 5 minutes ended it,
    /// whichever way: a source whose sound wanders a millisecond about its stamps, its
    /// clock locked to the site's, was taken for a drifting one about once in ten
    /// minutes, filtered for two, and never trusted again.) An offset the level's own
    /// changes explain ([`level`](Self::level)) is set right in a quiet moment too, or by
    /// the filter without one ([`filter_own`](Self::filter_own)), and is no such fix: it
    /// proves nothing about the clocks.
    ///
    /// An offset larger than the level's changes explain, the same way: the level's part
    /// is set right, and the rest is judged like any other. And an offset nothing
    /// explains is set right only once it has stood still for [`STILL_N`] seconds
    /// (within [`STILL_MS`]): one still moving is the source's own doing, and may well
    /// go back by itself. (A sender that lost 2.4 ms of its capture brought its sound
    /// back to its stamps over the next 40 s; the lane, its level up 2 ms in the same
    /// second, padded 3.9 ms at once and then cut 1 ms four times as the sender came
    /// back. Clocks that drift still show: a slow steady slide
    /// stands still enough, and a fast one reaches a jump's 5 ms.)
    pub(super) fn hold(&mut self, rate: &mut Rate, off: f64, now: Instant, relevel: &mut Relevel) {
        if relevel.is_some() {
            self.still_n = 0;
            return;
        }
        if off.abs() < 1.0 {
            self.still_n = 0;
            return;
        }
        if self.moved != 0.0 {
            // (Kept while the level still moves: taken a fifth of a millisecond at a
            // time, a step would never be seen to explain the offset it made.)
            let moved = if self.sliding {
                self.moved
            } else {
                std::mem::take(&mut self.moved)
            };
            self.still_n = 0;
            if (off - moved).abs() < 1.0 {
                self.moved = 0.0;
                *relevel = Some((off, now));
                self.own = Some(now);
                return;
            }
            if moved.abs() >= 0.95 && moved.signum() == off.signum() && off.abs() > moved.abs() {
                self.moved = 0.0;
                *relevel = Some((moved, now));
                self.own = Some(now);
                return;
            }
        }
        // (Standing still: the last readings, this one too, all within `STILL_MS`.)
        if self.still_n == STILL_N {
            self.still.copy_within(1.., 0);
            self.still_n -= 1;
        }
        self.still[self.still_n] = off;
        self.still_n += 1;
        let seen = &self.still[..self.still_n];
        let (lo, hi) = seen
            .iter()
            .fold((f64::MAX, f64::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        if self.still_n < STILL_N || hi - lo > STILL_MS {
            return;
        }
        self.still_n = 0;
        let way = if off > 0.0 { 1 } else { -1 };
        let again = self
            .fix
            .is_some_and(|f| now.duration_since(f).as_secs() < 300)
            && self.fixes.signum() == way;
        self.fixes = if again { self.fixes + way } else { way };
        if self.fixes.abs() >= 3 {
            self.fixes = 0;
            self.leave(rate, "drift");
        } else {
            *relevel = Some((off, now));
            self.fix = Some(now);
        }
    }

    /// Passing through again: the last fix against the clocks is forgotten, but not one the
    /// filter brought in ([`filter_fix`](Self::filter_fix)): the next the same way within
    /// 5 minutes of it goes on counting, as after a cut.
    fn forget_fix(&mut self) {
        if self.ended != "offset" {
            self.fix = None;
        }
    }

    /// Filtering, once a second: the correction applied (ppm) and the offset. Steady for
    /// the calm time with under 10 ppm of drift and within a millisecond, the samples
    /// pass through (the switch crossfaded over a chunk; what offset is left, a cut or a
    /// pad in a quiet moment). Gives the drift measured, at the end of each window.
    ///
    /// `trusted`: by time, the source and the consumer both paced by the site clock
    /// (idn-clock.md §C.4). Steady for [`TRUSTED_AFTER`] readings and within a
    /// millisecond, the samples pass through at once; [`hold`](Self::hold) proves it as
    /// ever. Not once passing through has ended for drift (`doubted`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn watch(
        &mut self,
        rate: &mut Rate,
        steady: bool,
        corr: f64,
        off: f64,
        now: Instant,
        timed: bool,
        trusted: bool,
    ) -> Option<f64> {
        if !steady {
            self.calm = None;
            return None;
        }
        let c = self.calm.get_or_insert_with(|| Calm::new(now));
        c.add(now, off, corr);
        // (Filtering for the level's own moves: until those are over.)
        let settled = !self.slewed || self.level_still >= LEVEL_STILL;
        if trusted && settled && !self.doubted && c.n >= TRUSTED_AFTER && off.abs() < 1.0 {
            // (Not at another rate: nothing passes through there, and the calm goes on
            // measuring the drift.)
            rate.set_through(true);
            if rate.is_through() {
                self.calm = None;
                self.moved = 0.0;
                self.forget_fix();
                self.timed = timed;
                self.slewed = false;
                return None;
            }
        }
        if now.duration_since(c.since) < self.calm_for {
            return None;
        }
        let drift = c.drift();
        self.calm = None;
        if settled && drift.abs() < 10.0 && off.abs() < 1.0 {
            rate.set_through(true);
            self.slewed = false;
            self.moved = 0.0;
            self.forget_fix();
            self.timed = timed;
        }
        Some(drift)
    }
}

/// A steady stretch's seconds: the offset less the corrections made so far, against time,
/// summed for a least-squares line.
pub(super) struct Calm {
    pub(super) since: Instant,
    pub(super) last: Instant,
    /// The correction in force since `last` (ppm) and the corrections made (ppm·s).
    pub(super) corr: f64,
    pub(super) made: f64,
    /// How far the level's own changes have moved the offset since the stretch began, ms
    /// ([`Watch::level`]).
    pub(super) moved: f64,
    pub(super) n: f64,
    pub(super) st: f64,
    pub(super) stt: f64,
    pub(super) su: f64,
    pub(super) stu: f64,
}

impl Calm {
    pub(super) fn new(now: Instant) -> Calm {
        Calm {
            since: now,
            last: now,
            corr: 0.0,
            made: 0.0,
            moved: 0.0,
            n: 0.0,
            st: 0.0,
            stt: 0.0,
            su: 0.0,
            stu: 0.0,
        }
    }

    /// This second's offset (ms), and the correction from now on (ppm).
    pub(super) fn add(&mut self, now: Instant, off: f64, corr: f64) {
        self.made += self.corr * now.duration_since(self.last).as_secs_f64();
        (self.last, self.corr) = (now, corr);
        let t = now.duration_since(self.since).as_secs_f64();
        let u = off - self.moved - self.made / 1000.0;
        self.n += 1.0;
        self.st += t;
        self.stt += t * t;
        self.su += u;
        self.stu += t * u;
    }

    /// The drift (ppm): the line's slope, 1 ms a second being 1000 ppm.
    pub(super) fn drift(&self) -> f64 {
        let d = self.n * self.stt - self.st * self.st;
        if d <= 0.0 {
            return 0.0;
        }
        -(self.n * self.stu - self.st * self.su) / d * 1000.0
    }
}
