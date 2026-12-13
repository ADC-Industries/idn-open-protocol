//! What a lane costs: the time it spends taking blocks in (correcting or passing
//! through) and handing its sound to the consumer, so it can be seen where time goes.
//!
//! Nearly free: a block pushed reads the clock at its start and its end; the consumer's
//! callback reads it once before its lanes and once after each lane that played
//! (one read more than its lanes, not two each). Counted in atomics, no lock, nothing
//! allocated. It is time, not CPU time: a thread put aside while it works, or a rare wait
//! for the other side's lock, counts too.

use super::*;

/// What a lane cost, from [`Lane::stats`] ([`LaneStats::cost`]). The totals are since the
/// lane was made; `push_us_per_s` and `pull_us_per_s` are smoothed over the last few
/// seconds of pushed sound (zero until a second has been pushed).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LaneCost {
    /// Time spent taking blocks in while the drift was corrected (resampled), ns.
    pub correcting_ns: u64,
    /// Blocks taken in while correcting.
    pub correcting_blocks: u64,
    /// The sound those blocks held, ns.
    pub correcting_sound_ns: u64,
    /// Time spent taking blocks in while the samples passed through untouched, ns.
    pub through_ns: u64,
    /// Blocks taken in while passing through.
    pub through_blocks: u64,
    /// The sound those blocks held, ns.
    pub through_sound_ns: u64,
    /// Time spent handing sound to the consumer (its callback), ns. Calls while the lane
    /// does not play (not started, refilling) are not counted.
    pub pull_ns: u64,
    /// The consumer's calls that played something of this lane.
    pub pull_calls: u64,
    /// The sound those calls played, ns.
    pub pull_sound_ns: u64,
    /// Smoothed: microseconds spent taking blocks in (both states) per second of sound
    /// pushed.
    pub push_us_per_s: f64,
    /// Smoothed: microseconds spent handing sound to the consumer per second of sound
    /// played.
    pub pull_us_per_s: f64,
}

impl LaneCost {
    /// Time spent taking blocks in, ns, both states.
    pub fn push_ns(&self) -> u64 {
        self.correcting_ns.saturating_add(self.through_ns)
    }

    /// Blocks taken in, both states.
    pub fn push_blocks(&self) -> u64 {
        self.correcting_blocks.saturating_add(self.through_blocks)
    }

    /// Microseconds spent per second of sound since the lane was made: correcting.
    pub fn correcting_us_per_s(&self) -> f64 {
        us_per_s(self.correcting_ns, self.correcting_sound_ns)
    }

    /// Microseconds spent per second of sound since the lane was made: passing through.
    pub fn through_us_per_s(&self) -> f64 {
        us_per_s(self.through_ns, self.through_sound_ns)
    }

    /// Microseconds spent per second of sound since the lane was made: handing sound to
    /// the consumer.
    pub fn pull_mean_us_per_s(&self) -> f64 {
        us_per_s(self.pull_ns, self.pull_sound_ns)
    }

    /// The smoothed figures together as a share of one processor's time, percent (1000
    /// µs a second is 0.1 %).
    pub fn pct(&self) -> f64 {
        (self.push_us_per_s + self.pull_us_per_s) / 10_000.0
    }

    /// As JSON for a page: the smoothed figures (`push_us_per_s`, `pull_us_per_s`, `pct`)
    /// and the totals since the lane was made (`push_ns`, `push_blocks`, by state
    /// `correcting_ns`, `correcting_blocks`, `correcting_us_per_s`, `through_ns`,
    /// `through_blocks`, `through_us_per_s`, and `pull_ns`, `pull_calls`,
    /// `pull_mean_us_per_s`).
    pub fn json(&self) -> serde_json::Value {
        let r1 = |v: f64| (v * 10.0).round() / 10.0;
        serde_json::json!({
            "push_us_per_s": r1(self.push_us_per_s),
            "pull_us_per_s": r1(self.pull_us_per_s),
            "pct": (self.pct() * 1000.0).round() / 1000.0,
            "push_ns": self.push_ns(),
            "push_blocks": self.push_blocks(),
            "correcting_ns": self.correcting_ns,
            "correcting_blocks": self.correcting_blocks,
            "correcting_us_per_s": r1(self.correcting_us_per_s()),
            "through_ns": self.through_ns,
            "through_blocks": self.through_blocks,
            "through_us_per_s": r1(self.through_us_per_s()),
            "pull_ns": self.pull_ns,
            "pull_calls": self.pull_calls,
            "pull_mean_us_per_s": r1(self.pull_mean_us_per_s()),
        })
    }
}

/// `ns` spent on `sound_ns` of sound, as µs a second (0 with no sound).
fn us_per_s(ns: u64, sound_ns: u64) -> f64 {
    if sound_ns == 0 {
        0.0
    } else {
        ns as f64 * 1e6 / sound_ns as f64
    }
}

/// A lane's running cost, counted where the work is done: the pushing side and the
/// consumer's callback (see the module).
#[derive(Default)]
pub(super) struct CostMeter {
    correcting_ns: AtomicU64,
    correcting_blocks: AtomicU64,
    correcting_sound_ns: AtomicU64,
    through_ns: AtomicU64,
    through_blocks: AtomicU64,
    through_sound_ns: AtomicU64,
    pull_ns: AtomicU64,
    pull_calls: AtomicU64,
    pull_frames: AtomicU64,
}

impl CostMeter {
    /// A block taken in, passing through or not: `ns` spent on `sound_ns` of sound.
    pub(super) fn pushed(&self, through: bool, ns: u64, sound_ns: u64) {
        let (t, n, s) = if through {
            (
                &self.through_ns,
                &self.through_blocks,
                &self.through_sound_ns,
            )
        } else {
            (
                &self.correcting_ns,
                &self.correcting_blocks,
                &self.correcting_sound_ns,
            )
        };
        t.fetch_add(ns, Ordering::Relaxed);
        n.fetch_add(1, Ordering::Relaxed);
        s.fetch_add(sound_ns, Ordering::Relaxed);
    }

    /// A call of the consumer's that played `frames`: `ns` spent.
    pub(super) fn pulled(&self, ns: u64, frames: u64) {
        self.pull_ns.fetch_add(ns, Ordering::Relaxed);
        self.pull_calls.fetch_add(1, Ordering::Relaxed);
        self.pull_frames.fetch_add(frames, Ordering::Relaxed);
    }

    /// The totals so far into `c` (its smoothed figures left as they are); the
    /// consumer's frames at `dev_rate`.
    pub(super) fn totals_into(&self, c: &mut LaneCost, dev_rate: u32) {
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        c.correcting_ns = ld(&self.correcting_ns);
        c.correcting_blocks = ld(&self.correcting_blocks);
        c.correcting_sound_ns = ld(&self.correcting_sound_ns);
        c.through_ns = ld(&self.through_ns);
        c.through_blocks = ld(&self.through_blocks);
        c.through_sound_ns = ld(&self.through_sound_ns);
        c.pull_ns = ld(&self.pull_ns);
        c.pull_calls = ld(&self.pull_calls);
        // (In u128: a few days of frames at 48 kHz times 1e9 is past a u64.)
        c.pull_sound_ns =
            (ld(&self.pull_frames) as u128 * 1_000_000_000 / dev_rate.max(1) as u128) as u64;
    }

    /// The totals so far (the smoothed figures zero): for the tests' rigs, which have no
    /// [`Lane`].
    #[cfg(test)]
    pub(super) fn read(&self, dev_rate: u32) -> LaneCost {
        let mut c = LaneCost::default();
        self.totals_into(&mut c, dev_rate);
        c
    }

    /// What the smoothing looks at: time pushing, sound pushed, time pulling, frames
    /// pulled.
    fn mark(&self) -> [u64; 4] {
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        [
            ld(&self.correcting_ns) + ld(&self.through_ns),
            ld(&self.correcting_sound_ns) + ld(&self.through_sound_ns),
            ld(&self.pull_ns),
            ld(&self.pull_frames),
        ]
    }
}

/// How often the smoothed figures take a new reading.
const COST_WINDOW: Duration = Duration::from_secs(1);

/// Each new reading's weight in the smoothed figures (about three readings' memory).
const COST_SMOOTH: f64 = 0.3;

/// The smoothed figures, kept by the pushing side ([`Inner`]): a reading about once a
/// second of what was spent since the last, per second of sound.
#[derive(Default)]
pub(super) struct CostWindow {
    at: Option<Instant>,
    mark: [u64; 4],
    readings: u32,
    push_us: f64,
    pull_us: f64,
}

impl CostWindow {
    /// After a block: once [`COST_WINDOW`] has passed since the last reading, a new one
    /// folded in, and the smoothed (push, pull) µs a second given for the stats; else
    /// `None`. The first call only marks where the first reading starts.
    pub(super) fn step(
        &mut self,
        now: Instant,
        meter: &CostMeter,
        dev_rate: u32,
    ) -> Option<(f64, f64)> {
        let cur = meter.mark();
        let Some(at) = self.at else {
            (self.at, self.mark) = (Some(now), cur);
            return None;
        };
        if now.duration_since(at) < COST_WINDOW {
            return None;
        }
        let d = |i: usize| cur[i].saturating_sub(self.mark[i]);
        let push = us_per_s(d(0), d(1));
        // (Frames at the consumer's rate: ns a frame is 1e9 / rate.)
        let pull = if d(3) == 0 {
            0.0
        } else {
            d(2) as f64 * dev_rate as f64 / d(3) as f64 / 1000.0
        };
        if self.readings == 0 {
            (self.push_us, self.pull_us) = (push, pull);
        } else {
            self.push_us += COST_SMOOTH * (push - self.push_us);
            self.pull_us += COST_SMOOTH * (pull - self.pull_us);
        }
        self.readings = self.readings.saturating_add(1);
        (self.at, self.mark) = (Some(now), cur);
        Some((self.push_us, self.pull_us))
    }
}
