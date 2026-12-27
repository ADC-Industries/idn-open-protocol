//! Whether a capture delivers faster than its rate, and the waits that hold what is sent
//! to it.

use super::{FAST_SETTLE_S, FAST_WINDOW_S, MAX_AHEAD_S, TOO_FAST};

/// What [`Pacer::block`] found at a window's end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Verdict {
    /// The device delivers this many times its rate (over 1 + [`TOO_FAST`]).
    Fast(f64),
    /// Within its rate again.
    Back,
}

/// Whether a capture delivers faster than its rate ([`TOO_FAST`] over two whole
/// [`FAST_WINDOW_S`] in a row, the first after [`FAST_SETTLE_S`]), and the waits that hold what is
/// sent to the rate: none while it is within it (unless [`MAX_AHEAD_S`] ahead), and every
/// block's own length, from the moment it is found too fast. Nothing is dropped: the
/// device is read more slowly. Pure: the caller gives the times (monotonic, seconds) and
/// waits what it is told.
pub(crate) struct Pacer {
    /// The device's rate (0: nothing done).
    rate: f64,
    /// Frames delivered so far.
    total: u64,
    /// When the first sound came.
    first: Option<f64>,
    /// Where the pace counts from: a time and the frames delivered by then; later frames
    /// are due at the rate from it.
    anchor: (f64, u64),
    /// The window being judged: its start, the frames delivered after it, and the waits
    /// asked in it (time the device didn't spend delivering: a device with no clock
    /// stays found out while it is paced), less what its blocks came late while held.
    window: Option<(f64, u64, f64)>,
    /// The last window was over the limit, and found too fast (two in a row).
    over: bool,
    fast: bool,
    /// Whether blocks are held to the rate at all, or only judged
    /// ([`Work::never_waits`]).
    pub(super) waits: bool,
}

impl Pacer {
    pub(crate) fn new(rate: u32) -> Self {
        Pacer {
            rate: rate as f64,
            total: 0,
            first: None,
            anchor: (0.0, 0),
            window: None,
            over: false,
            fast: false,
            waits: true,
        }
    }

    /// A block of `frames` delivered at `now`: how long to wait before it goes out
    /// (seconds), and a change of verdict when a window ended.
    pub(crate) fn block(&mut self, frames: usize, now: f64) -> (f64, Option<Verdict>) {
        if self.rate <= 0.0 {
            return (0.0, None);
        }
        self.total += frames as u64;
        let Some(first) = self.first else {
            // (The first block's sound came before it: the pace counts from after it.)
            self.first = Some(now);
            self.anchor = (now, self.total);
            return (0.0, None);
        };
        let mut verdict = None;
        let mut ratio = None;
        if let Some((start, n, waited)) = &mut self.window {
            *n += frames as u64;
            let span = now - *start;
            if span >= FAST_WINDOW_S {
                // The time the device took to deliver: the window less the waits.
                ratio = Some(*n as f64 / self.rate / (span - *waited).max(1e-6));
            }
        }
        if let Some(r) = ratio {
            let too = r > 1.0 + TOO_FAST;
            // Two windows in a row, or not at all: a device that stalled just as a window
            // began brings what it kept in it, and is over the limit that once.
            let fast = too && (self.over || self.fast);
            self.over = too;
            verdict = match (fast, self.fast) {
                (true, false) => Some(Verdict::Fast(r)),
                (false, true) => Some(Verdict::Back),
                _ => None,
            };
            // The pace counts afresh from here when the device is within its rate (one a
            // few hundred ppm fast never gets ahead) or was just found too fast (held to
            // its rate from now).
            if !too || verdict.is_some() {
                self.anchor = (now, self.total);
            }
            self.fast = fast;
            self.window = Some((now, 0, 0.0));
        } else if self.window.is_none() && now - first >= FAST_SETTLE_S {
            self.window = Some((now, 0, 0.0));
        }
        if !self.waits {
            return (0.0, verdict);
        }
        let due = self.anchor.0 + (self.total - self.anchor.1) as f64 / self.rate;
        let late = (now - due).max(0.0);
        let slack = if self.fast { 0.0 } else { MAX_AHEAD_S };
        let wait = if late > MAX_AHEAD_S {
            // Far behind (the device stalled): counted afresh, the gap not sent at once.
            self.anchor = (now, self.total);
            0.0
        } else {
            (due - now - slack).max(0.0)
        };
        // While it is held to its rate, a block late for its pace counts against the
        // waits: a device with a clock, its blocks a little early (waited for) and a
        // little late, comes out at its rate, and is said to be back.
        let held = if self.fast { wait - late } else { wait };
        if let Some((_, _, waited)) = &mut self.window {
            *waited += held;
        }
        (wait, verdict)
    }
}

/// How much faster than its rate, for people: "37 times", "3%".
fn faster(ratio: f64) -> String {
    if ratio >= 1.95 {
        format!("{ratio:.0} times")
    } else {
        format!("{:.0}%", (ratio - 1.0) * 100.0)
    }
}

/// The problem said of a device found too fast.
pub(super) fn too_fast_text(device: &str, ratio: f64, rate: u32, held: bool) -> String {
    let what = if held {
        format!("(no clock?): paced to {rate} Hz here")
    } else {
        format!("of {rate} Hz: open it again at the rate it has")
    };
    format!(
        "the device '{device}' delivers sound {} faster than its rate {what}",
        faster(ratio)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device with no clock (ALSA's `null`: a block costs it 1/37 of its length) is
    /// found too fast after its first two windows, said with how much, and from then on held
    /// to its rate, nothing dropped; back at its rate (a clock, its blocks a little early
    /// and late), it is said to be back within two windows.
    #[test]
    fn a_device_with_no_clock_is_found_out_and_paced() {
        let (rate, frames) = (48_000u32, 128usize);
        let len = frames as f64 / rate as f64;
        let mut p = Pacer::new(rate);
        let (mut now, mut sent) = (0.0f64, 0u64);
        let mut fast_at = None;
        while now < 20.0 {
            now += len / 37.0;
            let (wait, v) = p.block(frames, now);
            sent += frames as u64;
            now += wait;
            if let Some(v) = v {
                assert!(fast_at.is_none(), "said once: {v:?}");
                let Verdict::Fast(r) = v else { panic!("{v:?}") };
                assert!((30.0..45.0).contains(&r), "ratio {r}");
                fast_at = Some((now, sent));
            }
        }
        let (at, sent_then) = fast_at.expect("found too fast");
        assert!(
            (FAST_SETTLE_S + 2.0 * FAST_WINDOW_S..FAST_SETTLE_S + 2.0 * FAST_WINDOW_S + 0.1)
                .contains(&at),
            "found at {at} s"
        );
        // Before: at most MAX_AHEAD_S ahead of real time; after: at the rate exactly.
        assert!(sent_then as f64 / rate as f64 <= at + MAX_AHEAD_S + 2.0 * len);
        let paced = (sent - sent_then) as f64 / rate as f64 / (now - at);
        assert!((paced - 1.0).abs() < 0.001, "paced at {paced} of the rate");
        // Back at its rate, with jitter: said within two windows, no waits from then.
        let start = now;
        let mut back_at = None;
        for k in 0..1_000_000u64 {
            let j = [0.0003, -0.0002, 0.0002, -0.0003][(k % 4) as usize];
            let t = start + (k + 1) as f64 * len + j;
            let (wait, v) = p.block(frames, t);
            if let Some(v) = v {
                assert_eq!(v, Verdict::Back);
                back_at = Some(t);
            }
            if back_at.is_some_and(|b| t > b + 1.0) {
                assert_eq!(wait, 0.0, "waited at {t}");
            }
            if t > start + 3.0 * FAST_WINDOW_S {
                break;
            }
        }
        let b = back_at.expect("said to be back");
        assert!(
            b - start <= 2.0 * FAST_WINDOW_S + 0.1,
            "back after {} s",
            b - start
        );
    }

    /// A card with a clock (500 ppm fast, its blocks jittering, a burst of buffered sound
    /// at the start) for an hour: never waited for, never said.
    #[test]
    fn a_card_with_a_clock_is_left_alone() {
        let (rate, frames) = (48_000u32, 1024usize);
        let len = frames as f64 / rate as f64;
        let mut p = Pacer::new(rate);
        // The burst: 0.3 s at once.
        for _ in 0..14 {
            assert_eq!(p.block(frames, 0.0), (0.0, None));
        }
        let mut k = 0u64;
        loop {
            k += 1;
            let j = [0.002, -0.001, 0.0, -0.002, 0.001][(k % 5) as usize];
            let t = k as f64 * len / 1.0005 + j;
            assert_eq!(p.block(frames, t), (0.0, None), "at {t} s");
            if t > 3600.0 {
                break;
            }
        }
        // 3% fast: found, said as 3%.
        let mut p = Pacer::new(rate);
        let mut said = None;
        for k in 0..400u64 {
            let (_, v) = p.block(frames, k as f64 * len / 1.03);
            said = said.or(v);
        }
        let Some(Verdict::Fast(r)) = said else {
            panic!("{said:?}")
        };
        assert_eq!(faster(r), "3%");
        // A rate of 0 (not known): nothing done.
        assert_eq!(Pacer::new(0).block(frames, 0.0), (0.0, None));
    }

    /// A card that stalls for 100 ms and then brings what it kept is not taken for one with no
    /// clock, wherever in a window the stall falls. (Its burst at a window's start was over the
    /// limit for that window.)
    #[test]
    fn a_stall_is_not_a_missing_clock() {
        let (rate, frames) = (48_000u32, 512usize);
        let len = frames as f64 / rate as f64;
        for at in 0..700u64 {
            let mut p = Pacer::new(rate);
            let began = FAST_SETTLE_S + at as f64 * len;
            for k in 0..1_200u64 {
                let t = k as f64 * len;
                let t = if (began..began + 0.1).contains(&t) {
                    began + 0.1
                } else {
                    t
                };
                assert_eq!(p.block(frames, t), (0.0, None), "stalled at {began}, {t} s");
            }
        }
    }

    /// A device whose own clock calls: found too fast and said, never waited for.
    #[test]
    fn a_devices_own_clock_is_never_held_up() {
        let (rate, frames) = (44_100u32, 256usize);
        let mut p = Pacer::new(rate);
        p.waits = false;
        let mut said = Vec::new();
        for k in 0..2_000u64 {
            let (wait, v) = p.block(frames, k as f64 * frames as f64 / 48_000.0);
            assert_eq!(wait, 0.0);
            said.extend(v);
        }
        assert!(
            matches!(said[..], [Verdict::Fast(r)] if (r - 48.0 / 44.1).abs() < 0.001),
            "{said:?}"
        );
    }

    #[test]
    fn too_fast_said_plainly() {
        assert_eq!(
            too_fast_text("null", 37.2, 48000, true),
            "the device 'null' delivers sound 37 times faster than its rate (no clock?): paced to 48000 Hz here"
        );
        assert_eq!(
            too_fast_text("Card", 1.088, 44100, false),
            "the device 'Card' delivers sound 9% faster than its rate of 44100 Hz: open it again at the rate it has"
        );
        assert_eq!(faster(1.034), "3%");
        assert_eq!(faster(2.0), "2 times");
    }
}
