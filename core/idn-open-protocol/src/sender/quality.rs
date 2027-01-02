//! Per-receiver picture state: changed regions sent (§E.15), `adapt/1` quality (§E.16.1)
//! and rate control.

use super::*;

impl Regions {
    /// After a frame: the receiver has its picture if the video was sent. A picture sent
    /// that isn't `pending` went another way (16-bit, fields, HX) and is what the receiver
    /// shows now: the one before is forgotten, so the next goes whole, never as an update
    /// against a picture the receiver no longer has.
    pub(super) fn commit(&mut self, video_sent: bool) {
        match self.pending.take() {
            Some(p) if video_sent => {
                if p.whole {
                    self.last_whole = Some(Instant::now());
                    self.refresh.store(false, Ordering::Relaxed);
                }
                self.sent = Some(p);
            }
            None if video_sent => self.sent = None,
            _ => {}
        }
    }
}

/// How far apart the qualities `adapt/1` gives receivers are by default
/// (`IDN_QUALITY_STEP`): what one second of trouble takes off.
const QUALITY_STEP: u8 = 4;

/// The largest `IDN_QUALITY_STEP`.
const QUALITY_STEP_MAX: u8 = 20;

/// The step between the qualities of [`shared_quality`]: `IDN_QUALITY_STEP` (1-20; 1: any
/// quality), else [`QUALITY_STEP`]; read once per process.
fn quality_step() -> u8 {
    static STEP: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *STEP.get_or_init(|| {
        quality_step_from(idn_common::switches::value("IDN_QUALITY_STEP").as_deref())
    })
}

/// [`quality_step`] from the setting's text, if any.
pub(super) fn quality_step_from(v: Option<&str>) -> u8 {
    v.and_then(|v| v.trim().parse::<u8>().ok())
        .map_or(QUALITY_STEP, |n| n.clamp(1, QUALITY_STEP_MAX))
}

/// The quality a receiver that may have `q` is sent: the next lower of a few the output's
/// receivers have in common, `step` apart from `max` down to `floor`. Receivers on their way
/// down or up at their own moments were each at a quality of their own, and each picture
/// was encoded for each of them.
pub(super) fn shared_quality(q: u8, max: u8, floor: u8, step: u8) -> u8 {
    let below = max.saturating_sub(q).div_ceil(step.max(1));
    max.saturating_sub(below.saturating_mul(step.max(1)))
        .max(floor.min(q))
}

impl Adapt {
    pub(super) fn new(quality: u8, floor: u8) -> Self {
        let max = quality as f64;
        Adapt {
            q: max,
            max,
            floor: (floor as f64).min(max),
            checked: Instant::now(),
            clean_since: Instant::now(),
            seen: (0, 0, 0),
        }
    }

    pub(super) fn quality(&self) -> u8 {
        self.q.round() as u8
    }

    /// [`quality`](Self::quality) as its pictures are encoded: one other receivers have too.
    pub(super) fn shared(&self) -> u8 {
        let whole = |q: f64| q.round() as u8;
        shared_quality(
            self.quality(),
            whole(self.max),
            whole(self.floor),
            quality_step(),
        )
    }

    /// Once a second: trouble since the last look lowers quality, a clean spell raises it.
    pub(super) fn update(&mut self, client: &ClientShared) {
        if self.checked.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.checked = Instant::now();
        let (lost, late) = client
            .report
            .lock_ok()
            .as_ref()
            .map_or((0, 0), |r| (r.v_held, r.v_late));
        let lost = lost.saturating_add(client.lossy.load(Ordering::Relaxed));
        self.adjust(client.skipped.load(Ordering::Relaxed), lost, late);
    }

    /// Whether more than `pct` % of the pictures, and of the sound messages, were lost on
    /// the way between two reports of a receiver (a second). One message alone isn't a
    /// rate: at 60 pictures a second it would be 1.6 %.
    pub(super) fn losses(
        last: &crate::ext::ReceiverReport,
        now: &crate::ext::ReceiverReport,
        pct: f64,
    ) -> (bool, bool) {
        let over = |got: u64, lost: u64| {
            lost > 1 && lost as f64 * 100.0 > pct * got.saturating_add(lost) as f64
        };
        let way = |r: &crate::ext::ReceiverReport| r.v_lost.saturating_sub(r.v_held);
        (
            over(
                now.v_rx.saturating_sub(last.v_rx),
                way(now).saturating_sub(way(last)),
            ),
            over(
                now.a_rx.saturating_sub(last.a_rx),
                now.a_lost.saturating_sub(last.a_lost),
            ),
        )
    }

    pub(super) fn adjust(&mut self, skipped: u64, lost: u64, late: u64) {
        let now = (skipped, lost, late);
        let trouble = now.0 > self.seen.0 || now.1 > self.seen.1 || now.2 > self.seen.2;
        self.seen = now;
        if trouble {
            self.q = (self.q - 4.0).max(self.floor);
            self.clean_since = Instant::now();
        } else if self.clean_since.elapsed() >= Duration::from_secs(3) {
            self.q = (self.q + 1.0).min(self.max);
        }
    }
}

impl RateControl {
    const MIN_Q: f64 = 50.0;

    /// Adjusts after a frame of `bytes` against a per-frame budget. Bits fall roughly
    /// exponentially as Q drops, so the step is proportional to the log of the ratio.
    pub(super) fn update(&mut self, bytes: usize, budget: f64) {
        if budget <= 0.0 || bytes == 0 {
            return;
        }
        let ratio = bytes as f64 / budget;
        if !ratio.is_finite() {
            return;
        }
        // The floor never exceeds the configured quality (quality may be set below 50).
        self.q = (self.q - 6.0 * ratio.ln()).clamp(Self::MIN_Q.min(self.max), self.max);
    }

    pub(super) fn quality(&self) -> u8 {
        self.q.round() as u8
    }
}
