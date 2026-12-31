//! A microphone at a rate Opus doesn't code, through the engine's converter.
//!
//! Only the nominal rate is changed. The microphone's clock is the talker's clock, and
//! whoever listens follows it: a packet carries no time, so there is nothing to say here
//! of how fast it runs.

use idn_sound::convert::{Converter, Settings};

/// How many samples are taken out at a time.
const PIECE: usize = 480;

/// One channel's sound at another rate.
pub struct ToRate {
    converter: Converter,
}

impl ToRate {
    /// `None` if the two rates are too far apart, or one is 0.
    pub fn new(from: u32, to: u32) -> Option<Self> {
        Some(Self {
            converter: Converter::new(from, to, Settings::default())?,
        })
    }

    /// `input` in, what is ready appended to `out`.
    pub fn process(&mut self, mut input: &[f32], out: &mut Vec<f32>) {
        let mut piece = [0.0; PIECE];
        loop {
            let took = self.converter.push(input);
            input = &input[took..];
            loop {
                let n = self.converter.pull(&mut piece);
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&piece[..n]);
            }
            if input.is_empty() {
                return;
            }
        }
    }

    /// What it adds to the sound's delay, ns.
    pub fn delay_ns(&self) -> i64 {
        self.converter.delay_ns()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second at 44.1 kHz in odd pieces is a second at 48 kHz (less the converter's
    /// look-ahead), the tone at its level, and rates that cannot be converted say so.
    #[test]
    fn a_microphone_is_brought_to_the_codec_s_rate() {
        let tone = |i: usize| (std::f32::consts::TAU * 1_000.0 * i as f32 / 44_100.0).sin() * 0.5;
        let sound: Vec<f32> = (0..44_100).map(tone).collect();
        let mut to = ToRate::new(44_100, 48_000).unwrap();
        let mut out = Vec::new();
        for piece in sound.chunks(333) {
            to.process(piece, &mut out);
        }
        assert!((47_900..=48_100).contains(&out.len()), "{}", out.len());
        let middle = &out[4_800..43_200];
        let rms = (middle.iter().map(|x| x * x).sum::<f32>() / middle.len() as f32).sqrt();
        assert!((rms - 0.5 * 0.5f32.sqrt()).abs() < 0.005, "{rms}");
        assert!((1_000_000..2_000_000).contains(&to.delay_ns()));
        assert!(ToRate::new(0, 48_000).is_none());
    }
}
