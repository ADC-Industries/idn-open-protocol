//! An input's own sound on its way to the recordings of that input: held back as long as its
//! delays hold its sound everywhere else (its picture delay, and its sound delay above zero),
//! so it lies in the file with the pictures it belongs to. (It was taken as it came: with a
//! picture delay the file's sound ran ahead of its pictures by that delay.)

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Sound past its time that nobody took is let go after this long.
const KEPT: Duration = Duration::from_secs(1);

/// The silence put in at the start comes in blocks of this length, and one of what is left.
const QUIET: Duration = Duration::from_millis(10);

/// One block as it came.
struct Block {
    came: Instant,
    rate: u32,
    channels: Vec<Vec<f32>>,
}

/// The blocks that wait, oldest first.
#[derive(Default)]
pub(super) struct IsoSound {
    blocks: VecDeque<Block>,
    /// Its first block has come.
    started: bool,
    /// The rate of the sound that went last.
    rate: Option<u32>,
}

impl IsoSound {
    /// Nothing from before: a recording begins.
    pub(super) fn clear(&mut self) {
        *self = IsoSound::default();
    }

    /// A block of sound at `rate` that came `now`, to be held back by `delay`. Before the
    /// first one goes silence as long as the delay, so that the sound begins with the
    /// recording.
    pub(super) fn push(&mut self, channels: &[Vec<f32>], rate: u32, delay: Duration, now: Instant) {
        if !std::mem::replace(&mut self.started, true) {
            // (To the sample: whole pieces alone made 30 ms of a delay of 33.)
            let mut left = (delay.as_nanos() * u128::from(rate) / 1_000_000_000) as usize;
            let piece = (u128::from(rate) * QUIET.as_nanos() / 1_000_000_000) as usize;
            for k in 0.. {
                let samples = left.min(piece);
                if samples == 0 {
                    break;
                }
                left -= samples;
                // (A machine started less than the delay ago has no such moment: none.)
                let Some(came) = now.checked_sub(delay.saturating_sub(QUIET * k)) else {
                    break;
                };
                self.blocks.push_back(Block {
                    came,
                    rate,
                    channels: vec![vec![0.0; samples]; channels.len()],
                });
            }
        }
        self.blocks.push_back(Block {
            came: now,
            rate,
            channels: channels.to_vec(),
        });
        let old = |b: &Block| now.saturating_duration_since(b.came) > delay + KEPT;
        while self.blocks.front().is_some_and(old) {
            self.blocks.pop_front();
        }
    }

    /// The sound whose time has come `now`, held back by `delay` (no channels: none has), and
    /// its rate, or that of the last there was. Of sound that changed its rate or its channels
    /// on the way, what came after the change waits for the next time.
    pub(super) fn due(&mut self, delay: Duration, now: Instant) -> (Option<u32>, Vec<Vec<f32>>) {
        let ready = |b: &Block| now.saturating_duration_since(b.came) >= delay;
        let Some(first) = self.blocks.front().filter(|b| ready(b)) else {
            return (self.rate, Vec::new());
        };
        let (rate, n) = (first.rate, first.channels.len());
        self.rate = Some(rate);
        let mut out = vec![Vec::new(); n];
        while let Some(b) = self.blocks.front()
            && ready(b)
            && (b.rate, b.channels.len()) == (rate, n)
        {
            for (o, c) in out.iter_mut().zip(&b.channels) {
                o.extend_from_slice(c);
            }
            self.blocks.pop_front();
        }
        (self.rate, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Without a delay each block goes with the next frame, as it came.
    #[test]
    fn without_a_delay_sound_goes_at_once() {
        let t0 = Instant::now();
        let mut s = IsoSound::default();
        s.push(&[vec![0.1; 4], vec![0.2; 4]], 48_000, Duration::ZERO, t0);
        s.push(
            &[vec![0.3; 2], vec![0.4; 2]],
            48_000,
            Duration::ZERO,
            t0 + MS,
        );
        let (rate, c) = s.due(Duration::ZERO, t0 + MS);
        assert_eq!(rate, Some(48_000));
        assert_eq!(c[0], [0.1, 0.1, 0.1, 0.1, 0.3, 0.3]);
        assert_eq!(c[1].len(), 6);
        let nothing = s.due(Duration::ZERO, t0 + MS * 2);
        assert_eq!(nothing, (Some(48_000), Vec::new()));
    }

    /// With a delay the sound of a moment goes when the picture of that moment does: a
    /// picture and a click at 1 s, both held 200 ms, are in the frame of 1.2 s. Silence
    /// stands before it, so the count of samples says the same.
    #[test]
    fn sound_is_held_as_long_as_the_pictures() {
        let t0 = Instant::now();
        let delay = MS * 200;
        let mut s = IsoSound::default();
        let mut heard = 0;
        let mut click = None;
        for frame in 0..60 {
            let now = t0 + MS * 20 * frame;
            // 20 ms of sound with each frame; the click in the block of 1 s.
            let v = if frame == 50 { 1.0 } else { 0.01 };
            s.push(&[vec![v; 960]], 48_000, delay, now);
            if let Some(c) = s.due(delay, now).1.first() {
                if let Some(i) = c.iter().position(|v| *v == 1.0) {
                    click = Some((frame, heard + i));
                }
                heard += c.len();
            }
        }
        assert_eq!(click, None, "not before its picture");
        for frame in 60..70 {
            if let Some(c) = s.due(delay, t0 + MS * 20 * frame).1.first() {
                if let Some(i) = c.iter().position(|v| *v == 1.0) {
                    click = Some((frame, heard + i));
                }
                heard += c.len();
            }
        }
        let (frame, at) = click.expect("the click came");
        assert_eq!(frame, 60, "1.2 s");
        // 1.2 s of samples before it (the first frame's silence came with it).
        assert!(at.abs_diff(57_600) <= 960, "{at}");
    }

    /// The silence at the start is as long as the delay to the sample, one that isn't a whole
    /// number of its pieces too.
    #[test]
    fn the_starting_silence_is_as_long_as_the_delay() {
        // (Well after the machine's start: there is such a moment as the delay ago.)
        let t0 = Instant::now() + MS * 5000;
        for (rate, delay, want) in [
            (48_000, MS * 33, 1584),
            (48_000, MS * 9, 432),
            (48_000, MS * 200, 9600),
            (48_000, Duration::from_micros(16_667), 800),
            (44_100, MS * 33, 1455),
            (48_000, Duration::ZERO, 0),
        ] {
            let mut s = IsoSound::default();
            s.push(&[vec![1.0; 480], vec![1.0; 480]], rate, delay, t0);
            let (_, c) = s.due(delay, t0 + delay);
            for side in &c {
                assert_eq!(side.iter().position(|v| *v == 1.0), Some(want), "{delay:?}");
                assert_eq!(side.len(), want + 480);
            }
            assert_eq!(c.len(), 2);
            // What stands before the sound is due as its time comes, piece by piece.
            let mut s = IsoSound::default();
            s.push(&[vec![1.0; 480]], rate, delay, t0);
            let at_once = s.due(delay, t0).1.first().map_or(0, Vec::len);
            assert!(at_once <= rate as usize / 100 + 480);
        }
    }

    /// Sound nobody takes doesn't pile up, and one of another rate goes on its own.
    #[test]
    fn old_sound_goes_and_rates_dont_mix() {
        let t0 = Instant::now();
        let mut s = IsoSound::default();
        for k in 0..300 {
            s.push(&[vec![0.0; 480]], 48_000, Duration::ZERO, t0 + MS * 10 * k);
        }
        assert!(s.blocks.len() <= 101);
        s.clear();
        s.push(&[vec![0.0; 480]], 48_000, Duration::ZERO, t0);
        s.push(&[vec![0.0; 960]], 96_000, Duration::ZERO, t0);
        assert_eq!(s.due(Duration::ZERO, t0).0, Some(48_000));
        assert_eq!(s.due(Duration::ZERO, t0).0, Some(96_000));
    }
}
