//! How late the consumer's callbacks run: the card's side of what an adapting lane needs.

use super::*;

/// Seconds kept (the look back is [`ADAPT_WINDOW_S`] at most).
const KEEP: usize = 32;
/// Callbacks further apart than this: the consumer stopped and started again.
const STOPPED_NS: i64 = 300_000_000;

/// The lateness of a mixer's callbacks, measured as the arrivals' is
/// ([`Jitter`](crate::audio::jitter::Jitter)): each callback's time less the sound taken
/// before it, against the earliest of this second and the one before; the largest is kept
/// for each second. Written by the callback alone, with no lock and nothing allocated; the
/// lanes' pushes read it.
#[derive(Default)]
pub(super) struct CardLate {
    /// The first callback since the consumer started, and the last (ns; 0: none yet).
    from: AtomicI64,
    last: AtomicI64,
    /// Frames taken since `from`.
    frames: AtomicU64,
    /// The second `least` is of, the earliest callback in it and in the second before, ns.
    base_s: AtomicI64,
    least: AtomicI64,
    least_before: AtomicI64,
    /// By second: its number (the upper half) and its largest lateness, µs.
    seconds: [AtomicU64; KEEP],
}

impl CardLate {
    /// A callback at `at` ([`crate::ptp::mono_ns`], or when its block was due) that takes
    /// `frames` at `rate`.
    pub(super) fn note(&self, at: i64, frames: usize, rate: u32) {
        const R: Ordering = Ordering::Relaxed;
        let last = self.last.swap(at, R);
        if last == 0 || (at - last).abs() > STOPPED_NS {
            self.from.store(at, R);
            self.frames.store(0, R);
            self.base_s.store(-1, R);
        }
        let taken = self.frames.fetch_add(frames as u64, R);
        let sound = (u128::from(taken) * 1_000_000_000 / u128::from(rate.max(1))) as i64;
        let offset = at - self.from.load(R) - sound;
        let sec = at / 1_000_000_000;
        let base_s = self.base_s.load(R);
        if sec == base_s {
            self.least.fetch_min(offset, R);
        } else {
            let before = if base_s >= 0 && sec == base_s + 1 {
                self.least.load(R)
            } else {
                i64::MAX
            };
            self.least_before.store(before, R);
            self.least.store(offset, R);
            self.base_s.store(sec, R);
        }
        let base = self.least.load(R).min(self.least_before.load(R));
        let late_us = ((offset - base) / 1000).clamp(0, i64::from(u32::MAX)) as u64;
        let slot = &self.seconds[sec.max(0) as usize % KEEP];
        let was = slot.load(R);
        let key = (sec as u64) << 32;
        if was >> 32 != key >> 32 || was & 0xffff_ffff < late_us {
            slot.store(key | late_us, R);
        }
    }

    /// The largest lateness of the last `secs` seconds up to `now`, ms (0: none measured).
    pub(super) fn worst_ms(&self, now: i64, secs: u64) -> f64 {
        let sec = (now / 1_000_000_000).max(0) as u64;
        self.seconds
            .iter()
            .map(|s| s.load(Ordering::Relaxed))
            .filter(|v| *v != 0 && sec.saturating_sub(v >> 32) < secs)
            .map(|v| (v & 0xffff_ffff) as f64 / 1000.0)
            .fold(0.0, f64::max)
    }
}
