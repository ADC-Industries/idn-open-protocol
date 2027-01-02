//! An input of another rate than the program's (59.94 in 60, 24 in 60, 60 in 50): each of
//! its pictures given the frame it is shown from by the one rule for it
//! ([`idn_open_protocol::cadence`]), on the frame clock's own grid, so pictures are
//! repeated or passed over evenly. For inputs the frame synchroniser ([`FrameSync`])
//! doesn't place; with its setting (`frame_sync`) off, off too.

use super::*;
use idn_open_protocol::cadence::{Cadence, Grid};

/// An input's place in the rule.
#[derive(Default)]
pub(super) struct RateRule {
    cadence: Cadence,
    /// The frame clock as last seen (frame `k` due at the moment, the period), while the
    /// rule is for this input.
    clock: Option<(Instant, Duration, u64)>,
    /// Times here are counted from this moment.
    since: Option<Instant>,
}

impl RateRule {
    /// The frame clock and the rates with a new picture; `clock` `None`: not for now.
    pub(super) fn note(
        &mut self,
        clock: Option<(Instant, Duration, u64)>,
        source: (u32, u32),
        program: (u32, u32),
    ) {
        let for_it = self.cadence.rates(source, program);
        self.clock = clock.filter(|_| for_it);
        if self.clock.is_none() {
            self.cadence.restart();
        }
    }

    /// When a picture stamped `stamp` (100 ns), there at `at` (its hold counted in), becomes
    /// the input's: half a frame before the frame it is given is due. `None`: as it comes.
    fn place(&mut self, stamp: i64, at: Instant) -> Option<Instant> {
        let (due, period, k) = self.clock?;
        let since = *self.since.get_or_insert(at.min(due));
        // (Either side of `since`.)
        let ns = |t: Instant| match t.checked_duration_since(since) {
            Some(d) => d.as_nanos() as i128,
            None => -(since.duration_since(t).as_nanos() as i128),
        };
        let grid = Grid {
            frame: i128::from(k),
            due: ns(due),
            period: period.as_nanos() as i128,
        };
        let shown = self.cadence.place(i128::from(stamp) * 100, ns(at), &grid)?;
        let wait = (shown - grid.period / 2 - ns(at)).max(0) as u64;
        Some(at + Duration::from_nanos(wait))
    }

    /// Whether it places pictures now; the frames that showed one again so far, and the
    /// pictures no frame showed.
    pub(super) fn state(&self) -> (bool, u64, u64) {
        let (repeated, dropped) = self.cadence.counts();
        (self.cadence.placing(), repeated, dropped)
    }
}

/// Whether an input at `rate` is the rule's alone, whatever clock it is on: it and the
/// program never settle side by side, and the setting is on.
pub(super) fn rule_alone(sh: &Shared, rate: (u32, u32)) -> bool {
    sh.clock.frame_sync.load(Ordering::Relaxed)
        && idn_open_protocol::cadence::uneven(rate, sh.cfg.fps)
}

/// The rule told of a picture that came, of a source at `rate`.
pub(super) fn rate_note(slot: &Slot, shared: &std::sync::Weak<Shared>, rate: (u32, u32)) {
    let Some(sh) = shared.upgrade() else {
        return;
    };
    let on = sh.clock.frame_sync.load(Ordering::Relaxed);
    let clock = *sh.clock.frame_clock.lock_ok();
    let clock = clock.filter(|_| on);
    slot.pics.rate.lock_ok().note(clock, rate, sh.cfg.fps);
}

/// When the rule lets a picture stamped `stamp`, stored at `now`, become the input's, with
/// a picture delay of `hold_ms` (it is placed as one that came that much later).
pub(super) fn rate_hold(slot: &Slot, stamp: i64, now: Instant, hold_ms: u32) -> Option<Instant> {
    let at = now + Duration::from_millis(u64::from(hold_ms));
    slot.pics.rate.lock_ok().place(stamp, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 59.94 in 60 for a minute of pretend time, each picture up to 4 ms late: every one in
    /// a frame of its own, a thousandth repeated, none passed over.
    #[test]
    fn pictures_of_59_94_have_frames_of_their_own_in_60() {
        let t0 = Instant::now();
        let mut r = RateRule::default();
        let period = Duration::from_nanos(16_666_667);
        let mut frames = Vec::new();
        for i in 0..3600u64 {
            let taken = i * 1_001_000_000 / 60_000;
            let came = t0 + Duration::from_micros(500_000 + taken + (i * 7919) % 4000);
            let k = (came.duration_since(t0).as_nanos() / period.as_nanos()) as u64;
            let clock = (t0 + Duration::from_nanos(k * 16_666_667), period, k);
            r.note(Some(clock), (60000, 1001), (60, 1));
            if let Some(at) = r.place(taken as i64 * 10, came) {
                assert!(at >= came);
                // (The next frame after it is the one it is shown in.)
                let half = at.duration_since(t0) + period / 2;
                frames.push((half.as_nanos() + 1000) / period.as_nanos());
            }
        }
        assert!(frames.len() > 3500);
        assert!(frames.windows(2).all(|w| (1..=2).contains(&(w[1] - w[0]))));
        let (works, repeated, dropped) = r.state();
        assert!(
            works && (3..=5).contains(&repeated) && dropped == 0,
            "{repeated}, {dropped}"
        );
        // The setting off: as they come, the counts kept.
        r.note(None, (60000, 1001), (60, 1));
        assert_eq!(r.place(0, t0), None);
        assert_eq!(r.state(), (false, repeated, 0));
    }

    #[test]
    fn a_source_at_the_programs_rate_is_left_alone() {
        let mut r = RateRule::default();
        let now = Instant::now();
        r.note(Some((now, Duration::from_millis(33), 0)), (30, 1), (30, 1));
        assert_eq!(r.place(0, now), None);
    }
}
