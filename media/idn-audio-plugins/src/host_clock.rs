//! When the host's blocks were due, for the stamps of what a send sends: counted in samples
//! on the host's own clock (its sound card's, as the host calls the plugin), not the moment
//! a thread got to them. A receiver playing by time plays by these stamps; with the time of
//! sending in them, every late call and the pump's wait moved its sound.

/// The loop's bandwidth, Hz: slow enough that a late call moves the line by a hundredth of
/// its lateness or less, quick enough to learn a card's drift in a few seconds.
const BANDWIDTH_HZ: f64 = 0.1;
/// How far a card's rate may be from its label (as the pacer's references).
const MAX_DRIFT: f64 = 1000e-6;
/// A call this late against the line (ns): the host stopped or its sound broke off; the
/// line starts again there.
const STEP_NS: f64 = 50e6;
/// A call this early (ns): more than a host renders ahead in a burst; the line starts again
/// there too.
const AHEAD_NS: f64 = 1e9;
/// How far before the end of the block before it a block is stamped at most, as a part of
/// its length: the line comes back to early calls by this, never by a jump (receivers play
/// by these stamps, and blocks stamped over each other sound over each other).
const BACK: f64 = 0.01;
/// Calls further from the line than [`OFF_NS`], all on one side for [`OFF_FOR_NS`]: the
/// host lost sound and went on; the line moves there, rather than leaning over for seconds.
const OFF_NS: f64 = 5e6;
const OFF_FOR_NS: i64 = 200_000_000;

/// The line through the host's blocks: samples counted against this machine's monotonic
/// clock (`idn_open_protocol::ptp::mono_ns`), a loop of the second order holding it to the
/// calls' times. Arithmetic only: the audio thread runs it.
#[derive(Debug, Default)]
pub(crate) struct HostClock {
    /// When the next block is due (ns), once a block came.
    next: Option<f64>,
    /// The time a sample takes here against its label, less one.
    drift: f64,
    /// Blocks on this line.
    blocks: u32,
    /// The calls off the line now, all late or all early.
    off: Option<Off>,
}

/// A run of calls off the line on one side.
#[derive(Debug, Clone, Copy)]
struct Off {
    since: i64,
    /// The least of their distances (ns).
    least: f64,
    /// The drift before them: the line that moves to them keeps it (they were a step, not
    /// the card's rate).
    drift: f64,
}

impl HostClock {
    /// A block of `frames` at `rate`, called for at `now`; `missed` frames came before it
    /// that weren't taken. When its first sample was due.
    pub(crate) fn block(&mut self, frames: usize, missed: usize, rate: u32, now: i64) -> i64 {
        let ns = |frames: usize| frames as f64 * 1e9 / f64::from(rate.max(1));
        let line = self
            .next
            .map(|n| n + ns(missed) * (1.0 + self.drift))
            .filter(|n| (-AHEAD_NS..=STEP_NS).contains(&(now as f64 - n)));
        let due = match line {
            Some(line) => self
                .follow(line, now, ns(frames))
                .max(line - BACK * ns(frames)),
            None => {
                // (The card's drift is as it was.)
                self.blocks = 1;
                self.off = None;
                now as f64
            }
        };
        self.next = Some(due + ns(frames) * (1.0 + self.drift));
        due.round() as i64
    }

    /// The block due at `line`, called for at `now`, `length` long (ns): the line drawn
    /// towards the call.
    fn follow(&mut self, line: f64, now: i64, length: f64) -> f64 {
        let late = now as f64 - line;
        if late.abs() <= OFF_NS {
            self.off = None;
        } else {
            let mut off = self
                .off
                .filter(|o| o.least.signum() == late.signum())
                .unwrap_or(Off {
                    since: now,
                    least: late,
                    drift: self.drift,
                });
            if late.abs() < off.least.abs() {
                off.least = late;
            }
            if now - off.since >= OFF_FOR_NS {
                self.off = None;
                self.drift = off.drift;
                return line + off.least;
            }
            self.off = Some(off);
        }
        let w = std::f64::consts::TAU * BANDWIDTH_HZ * (length * 1e-9).min(0.1);
        self.blocks = self.blocks.saturating_add(1);
        // The first blocks averaged (the first call may have been the late one).
        let towards = (std::f64::consts::SQRT_2 * w).max(1.0 / f64::from(self.blocks));
        self.drift = (self.drift + w * w * late / length.max(1.0)).clamp(-MAX_DRIFT, MAX_DRIFT);
        line + towards * late
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 5_000_000_000_000;

    /// 256-frame blocks on a card 60 ppm slow, each called for up to 2 ms late: once
    /// learned, the stamps run within 0.2 ms of the card's own time (and the calls' mean
    /// lateness), and step evenly.
    #[test]
    fn late_calls_dont_move_the_stamps() {
        let mut c = HostClock::default();
        let period = 256.0 * 1e9 / 48_000.0 * (1.0 + 60e-6);
        let mut last = None;
        for k in 0..12_000u64 {
            let due = START as f64 + k as f64 * period;
            let late = (k * 7919 % 21) as f64 * 1e5;
            let at = c.block(256, 0, 48_000, (due + late) as i64) as f64;
            if k > 6_000 {
                assert!((at - due - 1e6).abs() < 2e5, "block {k}: {} ns", at - due);
                let step: f64 = at - last.expect("one before");
                assert!((step - period).abs() < 3e4, "block {k}: {step} ns");
            }
            last = Some(at);
        }
        assert!((c.drift - 60e-6).abs() < 20e-6, "{}", c.drift);
    }

    /// The host stopped for a second: the stamps go on from its first call after it.
    #[test]
    fn a_stop_starts_the_line_again() {
        let mut c = HostClock::default();
        assert_eq!(c.block(480, 0, 48_000, START), START);
        assert_eq!(
            c.block(480, 0, 48_000, START + 10_000_000),
            START + 10_000_000
        );
        let after = START + 1_020_000_000;
        assert_eq!(c.block(480, 0, 48_000, after), after);
    }

    /// A host that renders ahead in bursts (100 ms of blocks within a few ms, at its start
    /// and later) and goes on from there: no block is stamped before the one before ends,
    /// by more than a hundredth of a block.
    #[test]
    fn a_burst_is_not_stamped_backwards() {
        let mut c = HostClock::default();
        let mut now = START;
        let mut last: Option<i64> = None;
        for k in 0..1000 {
            // (Ten blocks of 10 ms 0.2 ms apart, at the start and at block 300.)
            now += if k < 10 || (300..310).contains(&k) {
                200_000
            } else {
                10_000_000
            };
            let at = c.block(480, 0, 48_000, now);
            if let Some(last) = last {
                let step = at - last;
                assert!(step >= 9_889_000, "block {k}: {step} ns");
            }
            last = Some(at);
        }
    }

    /// Frames that weren't taken count: the next block is stamped after them.
    #[test]
    fn missed_frames_count() {
        let mut c = HostClock::default();
        c.block(480, 0, 48_000, START);
        // (Called for on time: exactly on the line.)
        let at = c.block(480, 480, 48_000, START + 20_000_000);
        assert_eq!(at, START + 20_000_000);
    }

    /// Sound lost by the host (12 ms, less than a stop): the stamps are there within a
    /// quarter of a second, not leaning over for seconds.
    #[test]
    fn a_lost_buffer_moves_the_line_once() {
        let mut c = HostClock::default();
        for k in 0..1000 {
            c.block(480, 0, 48_000, START + k * 10_000_000);
        }
        let mut at = 0;
        for k in 1000..1026 {
            at = c.block(480, 0, 48_000, START + k * 10_000_000 + 12_000_000);
        }
        let due = START + 1025 * 10_000_000 + 12_000_000;
        assert!((at - due).abs() < 1_000_000, "{} ns", at - due);
        assert!(c.drift.abs() < 5e-6, "{}", c.drift);
    }
}
