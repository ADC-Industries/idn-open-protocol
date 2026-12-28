//! The program's noise suppression, switched while it is heard. What it gives is its delay
//! (20 ms at 48 kHz) older than what it takes, and nothing at all for that long at its start:
//! the sound without it is moved to that age by a crossfade, and the suppressed sound comes in
//! over it once there is some, the two then being of the same moments. (Switched on, it left
//! 20 ms of silence in the program; off, the sound jumped on by 20 ms.)

use super::*;
use idn_dsp::denoise::{RateDenoiser, latency};

/// The most its delay may be, ms.
const MOST_MS: u32 = 100;

/// Both sides of the program's sound through its noise suppression, while that is on.
#[derive(Default)]
pub(super) struct Clean {
    /// The sound without it, as old as the sound with it would be: run all the time, so that a
    /// change has the sound before to begin with.
    lines: [HoldLine; 2],
    /// While it is on, and until its sound has faded out.
    nets: Option<[RateDenoiser; 2]>,
    /// Samples they have had, up to when their sound is used.
    had: usize,
    /// How much of what is heard is theirs, 0 to 1.
    share: f32,
}

impl Clean {
    /// The next block at `rate`, suppressed when `on`. Gives how many samples older than what
    /// came it is.
    pub(super) fn run(&mut self, channels: &mut [Vec<f32>], on: bool, rate: u32) -> usize {
        let late = if on { latency(rate) } else { 0 };
        let ms = late as f32 * 1000.0 / rate.max(1) as f32;
        if on && self.nets.is_none() {
            self.nets = Some([RateDenoiser::new(rate), RateDenoiser::new(rate)]);
            (self.had, self.share) = (0, 0.0);
        }
        // (Their first sound is there after their delay; as long again, and it has settled.)
        let ready = 2 * latency(rate);
        let step = 100.0 / rate.max(1) as f32;
        let (had, share) = (self.had, self.share);
        for (c, ch) in channels.iter_mut().enumerate().take(2) {
            let theirs = self.nets.as_mut().map(|nets| {
                let mut x = ch.clone();
                nets[c].run(&mut x);
                x
            });
            self.lines[c].run_within(ch.iter_mut(), ms, MOST_MS, rate);
            let Some(theirs) = theirs else { continue };
            (self.had, self.share) = (had, share);
            for (v, t) in ch.iter_mut().zip(theirs) {
                let up = on && self.had >= ready;
                self.had = (self.had + 1).min(ready);
                self.share = (self.share + if up { step } else { -step }).clamp(0.0, 1.0);
                if self.share >= 1.0 {
                    *v = t;
                } else if self.share > 0.0 {
                    *v += (t - *v) * self.share;
                }
            }
        }
        if !on && self.share <= 0.0 {
            self.nets = None;
        }
        late
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const FRAME: usize = 1600;

    /// A tone's sample `i`.
    fn tone(i: usize) -> f32 {
        0.5 * (i as f32 * std::f32::consts::TAU * 440.0 / RATE as f32).sin()
    }

    /// Frame `k` of the tone through `clean`: its left side, and how late it is said to be.
    fn frame(clean: &mut Clean, k: usize, on: bool) -> (Vec<f32>, usize) {
        let x: Vec<f32> = (k * FRAME..(k + 1) * FRAME).map(tone).collect();
        let mut both = vec![x.clone(), x];
        let late = clean.run(&mut both, on, RATE);
        assert_eq!(both[0], both[1]);
        (both.remove(0), late)
    }

    /// Off, the sound is as it came. Switched on, it is 20 ms older within 10 ms, with sound
    /// all the way there; off again, it is back within 10 ms.
    #[test]
    fn switched_on_and_off_the_sound_has_no_hole_and_its_age_is_said() {
        let mut clean = Clean::default();
        let same = |x: &[f32], from: usize| {
            x.iter()
                .enumerate()
                .all(|(i, v)| (v - tone(from + i)).abs() < 1e-3)
        };
        for k in 0..5 {
            let (x, late) = frame(&mut clean, k, false);
            assert!(late == 0 && same(&x, k * FRAME), "frame {k}");
        }
        // The first frame on: what plays is 960 samples older after the crossfade, though
        // there is no suppressed sound yet.
        let (x, late) = frame(&mut clean, 5, true);
        assert_eq!(late, 960);
        assert!(same(&x[480..], 5 * FRAME + 480 - 960));
        // (A period is 2.3 ms: sound in every 2.5 of the way.)
        let loud = |x: &[f32]| x.chunks(120).all(|c| c.iter().any(|v| v.abs() > 0.02));
        assert!(loud(&x), "a hole");
        for k in 6..20 {
            let (x, late) = frame(&mut clean, k, true);
            assert!(late == 960 && x.iter().all(|v| v.is_finite()));
        }
        assert_eq!(clean.share, 1.0, "the suppressed sound alone");
        let (x, late) = frame(&mut clean, 20, false);
        assert_eq!(late, 0);
        assert!(same(&x[480..], 20 * FRAME + 480));
        assert!(clean.nets.is_none());
        let (x, late) = frame(&mut clean, 21, false);
        assert!(late == 0 && same(&x, 21 * FRAME));
    }
}
