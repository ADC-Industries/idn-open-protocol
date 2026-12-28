//! What a lane that plays by time at a delay others move (a synced display's group) needs
//! for its card, whatever that delay is; and its learnt margin once the delay holds it.

use super::*;

/// An underrun with more than this to spare, ms, wasn't for want of delay: not the card's.
const SPARE_MAX_MS: f64 = 20.0;
/// What an underrun with sound to spare adds to it, ms: as the margin's largest step.
const SPARE_STEP_MS: f64 = 2.0;
/// Another such underrun within this long makes it the card's need: one is an odd moment.
const DRY_MEMORY: Duration = Duration::from_secs(600);
/// A margin an underrun raised is left as it is this long: the delay takes a few seconds to
/// follow what the card then says it needs.
const COVER_AFTER: Duration = Duration::from_secs(3);

/// See the module.
#[derive(Default)]
pub(super) struct CardNeed {
    /// What the card was seen to need over what its figures say ([`figures_ms`]), ms.
    extra_ms: f64,
    /// The last underrun with sound to spare: when, and what would have covered it, ms.
    dry: Option<(Instant, f64)>,
    /// The delay is to hold what the card needs ([`Lane::cover_margin`]), and the margin put
    /// aside for it, ms.
    covering: bool,
    aside_ms: f64,
}

/// How long before its first sample is heard a block must be in the lane, by the card's
/// figures, ms: the callback that plays it takes a whole device block at once, that is heard
/// the output delay later, and the block's last samples wait in the resampler (up to a chunk
/// of it, and its filter's delay) for the block after. `None` before the first block or the
/// first callback.
pub(super) fn figures_ms(shared: &Shared, inner: &Inner) -> Option<f64> {
    let (src, _, rate) = inner.rate.as_ref()?;
    let block = shared.block.load(Ordering::Relaxed);
    if block == 0 {
        return None;
    }
    let dev = shared.dev_rate as f64 / 1000.0;
    let held =
        rate.chunk() as f64 * 1000.0 / f64::from((*src).max(1)) + rate.output_delay() as f64 / dev;
    let out = shared.out_delay_ns.load(Ordering::Relaxed) as f64 / 1e6;
    Some(f64::from(block) / dev + held + out.clamp(0.0, 500.0))
}

/// By time, held at a latency: an underrun though the block had come early enough by the
/// card's figures says the card needs more than they do, once it is seen twice. By how early
/// it had come, not by the latency: that is the group's delay, and the need must not follow
/// it. (A block that came too late is the path's: whoever sets the delay sees it.) Before
/// the margin is stepped, which counts the underrun as seen.
pub(super) fn learn(shared: &Shared, inner: &mut Inner, cfg: &PushCfg, a: Arrival) {
    if a.underruns == inner.underruns_seen || !a.steady || a.paused {
        return;
    }
    let (Some(age), Some(figures)) = (a.age_ms, figures_ms(shared, inner)) else {
        return;
    };
    let block = f64::from(shared.block.load(Ordering::Relaxed)) * 1000.0 / shared.dev_rate as f64;
    let held = f64::from(cfg.latency_ms).max(block) + inner.margin_ms;
    let spare = held - age - figures;
    if !(0.0..=SPARE_MAX_MS).contains(&spare) {
        return;
    }
    let need = (spare + SPARE_STEP_MS).min(SPARE_MAX_MS);
    let n = &mut inner.card_need;
    if let Some((at, before)) = n.dry.replace((a.now, need))
        && a.now.duration_since(at) < DRY_MEMORY
    {
        n.extra_ms = n.extra_ms.max(need.min(before));
    }
}

/// The latency moves from `old` to `new` ms by the delay the lane follows. Covered by it, a
/// rise takes the place of the margin (the sound stays where it was, until it is at the
/// delay); no longer covered, a fall gives the margin put aside back.
pub(super) fn delay_moved(inner: &mut Inner, old: u32, new: u32) {
    let by = f64::from(new) - f64::from(old);
    let n = &mut inner.card_need;
    if n.covering && by > 0.0 {
        let part = inner.margin_ms.min(by);
        inner.margin_ms -= part;
        inner.margin_floor = inner.margin_floor.min(inner.margin_ms);
        n.aside_ms += part;
    } else if !n.covering && by < 0.0 {
        let part = n.aside_ms.min(-by);
        inner.margin_ms += part;
        n.aside_ms -= part;
        if part > 0.0 {
            inner.margin_floor = inner.margin_floor.max(inner.margin_ms);
        }
    }
}

impl Lane {
    /// How long before its first sample is to be heard a block must be in this lane, by its
    /// card: the device's block and output delay, what the resampler holds, and what
    /// underruns showed it to need on top. Not the latency set nor anything made from it, so
    /// that a delay made from this doesn't grow by itself. For a lane that plays by time
    /// ([`push_timed`](Self::push_timed)); `None` until the card has taken a block.
    pub fn card_need(&self) -> Option<Duration> {
        let inner = self.inner.lock_ok();
        let ms = figures_ms(&self.shared, &inner)? + inner.card_need.extra_ms;
        Some(Duration::from_secs_f64(ms.max(0.0) / 1000.0))
    }

    /// The delay this lane follows ([`follow_delay`](Self::follow_delay)) is made to hold
    /// what its card needs, and is still `short_ms` under that: the margin learnt is no more
    /// than this, the rest put aside (on top of a delay that holds it already, the sound
    /// would be late by it). `None`: the delay isn't made for it (any more); the margin comes
    /// back as the delay goes down. Call it about once a second.
    pub fn cover_margin(&self, short_ms: Option<f64>) {
        let latency = f64::from(self.latency_ms());
        let mut inner = self.inner.lock_ok();
        let inner = &mut *inner;
        inner.card_need.covering = short_ms.is_some();
        let Some(short) = short_ms else { return };
        if inner.margin_at.is_some_and(|t| t.elapsed() < COVER_AFTER) {
            return;
        }
        // (No more kept in all than underruns could have added.)
        let most = latency.max(20.0).max(inner.margin_ms);
        let all = (inner.margin_ms + inner.card_need.aside_ms).min(most);
        inner.margin_ms = all.min(short.max(0.0));
        inner.margin_floor = inner.margin_floor.min(inner.margin_ms);
        inner.card_need.aside_ms = all - inner.margin_ms;
    }
}

/// The margin put aside, forgotten with the margin itself (a latency asked for).
pub(super) fn forget_margin(inner: &mut Inner) {
    inner.card_need.aside_ms = 0.0;
}

#[cfg(test)]
impl CardNeed {
    /// The margin put aside, and what the card needs over its figures, ms.
    pub(super) fn said(&self) -> (f64, f64) {
        (self.aside_ms, self.extra_ms)
    }
}
