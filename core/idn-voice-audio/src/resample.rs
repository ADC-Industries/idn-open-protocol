//! A streaming sample-rate converter (windowed sinc, 32 taps): a microphone at another rate
//! made 48 kHz for Opus (idn-voice-client), a phone mix made its sound card's rate (idn-iem).

/// A streaming sample-rate converter (windowed sinc, 32 taps): one channel.
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// The next output's place in `hist`.
    pos: f64,
    hist: Vec<f32>,
    /// The filter at `PHASES + 1` evenly spaced fractional positions, 32 taps each: worked
    /// out once (the kernel's sine and cosines per tap per output sample cost a phone's
    /// core several per cent a channel); a position between two is interpolated.
    table: Vec<[f32; 2 * HALF]>,
}

const HALF: usize = 16;
/// Fractional positions in the table.
const PHASES: usize = 256;

/// The windowed sinc at `x` taps from the output's place, cut off at `cut` of the
/// input's Nyquist.
fn kernel(x: f64, cut: f64) -> f64 {
    let a = x.abs();
    if a >= HALF as f64 {
        return 0.0;
    }
    let y = std::f64::consts::PI * x * cut;
    let sinc = if y.abs() < 1e-9 { 1.0 } else { y.sin() / y };
    // (Blackman over the taps.)
    let t = (x / HALF as f64 + 1.0) * 0.5;
    let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * t).cos()
        + 0.08 * (4.0 * std::f64::consts::PI * t).cos();
    cut * sinc * w
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Resampler {
        let step = f64::from(from.max(1)) / f64::from(to.max(1));
        let cut = (1.0 / step).min(1.0) * 0.92;
        let table = (0..=PHASES)
            .map(|p| {
                let frac = p as f64 / PHASES as f64;
                let mut taps = [0f32; 2 * HALF];
                for (j, t) in taps.iter_mut().enumerate() {
                    *t = kernel(frac - (j as f64 + 1.0 - HALF as f64), cut) as f32;
                }
                taps
            })
            .collect();
        Resampler {
            step,
            pos: HALF as f64,
            hist: vec![0.0; HALF],
            table,
        }
    }

    /// `input` in, what it gives out appended to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.hist.extend_from_slice(input);
        while self.pos + (HALF as f64) < self.hist.len() as f64 {
            let base = self.pos.floor() as usize;
            let at = (self.pos - base as f64) * PHASES as f64;
            let p = (at as usize).min(PHASES - 1);
            let w = (at - p as f64) as f32;
            let (t0, t1) = (&self.table[p], &self.table[p + 1]);
            let src = &self.hist[base + 1 - HALF..base + 1 + HALF];
            let mut acc = 0.0f32;
            for j in 0..2 * HALF {
                acc += src[j] * (t0[j] + (t1[j] - t0[j]) * w);
            }
            out.push(acc);
            self.pos += self.step;
        }
        let used = (self.pos.floor() as usize).saturating_sub(HALF);
        if used > 0 {
            self.hist.drain(..used);
            self.pos -= used as f64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(f: f32, rate: u32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * f * i as f32 / rate as f32).sin())
            .collect()
    }

    /// Amplitude of `f` in `x` at 48 kHz.
    fn amp(x: &[f32], f: f32) -> f32 {
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (n, v) in x.iter().enumerate() {
            let a = 2.0 * std::f64::consts::PI * f64::from(f) * n as f64 / 48_000.0;
            re += f64::from(*v) * a.cos();
            im -= f64::from(*v) * a.sin();
        }
        (2.0 * (re * re + im * im).sqrt() / x.len() as f64) as f32
    }

    /// 44.1 and 16 kHz to 48 kHz: the right number of samples, the tone at its level.
    #[test]
    fn rates_convert() {
        for rate in [44_100u32, 16_000, 96_000] {
            let mut rs = Resampler::new(rate, 48_000);
            let src = tone(1000.0, rate, rate as usize);
            let mut out = Vec::new();
            for c in src.chunks(441) {
                rs.process(c, &mut out);
            }
            // (Less the filter's half-length at the end, still waiting for what follows.)
            assert!(
                (out.len() as i64 - 48_000).abs() < 60,
                "{rate}: {}",
                out.len()
            );
            let a = amp(&out[4800..43_200], 1000.0);
            assert!((a - 0.5).abs() < 0.02, "{rate}: {a}");
        }
    }

    /// The table gives what the kernel worked out each time gave, to well under the
    /// 16-bit step.
    #[test]
    fn the_table_matches_the_kernel() {
        for (from, to) in [(44_100u32, 48_000u32), (16_000, 48_000), (48_000, 44_100)] {
            let rs = Resampler::new(from, to);
            let cut = (f64::from(to) / f64::from(from)).min(1.0) * 0.92;
            for i in 0..1000 {
                let frac = i as f64 / 1000.0;
                let at = frac * PHASES as f64;
                let p = (at as usize).min(PHASES - 1);
                let w = (at - p as f64) as f32;
                for j in 0..2 * HALF {
                    let x = frac - (j as f64 + 1.0 - HALF as f64);
                    let (t0, t1) = (rs.table[p][j], rs.table[p + 1][j]);
                    let got = t0 + (t1 - t0) * w;
                    assert!(
                        (got as f64 - kernel(x, cut)).abs() < 2e-5,
                        "{from}→{to} {frac} {j}"
                    );
                }
            }
        }
    }

    /// To a sound card's own rate, below and above 48 kHz: the right number of samples, the
    /// tone where it was and at its level.
    #[test]
    fn a_mix_is_made_the_sound_cards_rate() {
        for (from, to) in [(48_000u32, 44_100u32), (48_000, 96_000), (44_100, 96_000)] {
            let mut rs = Resampler::new(from, to);
            let mut out = Vec::new();
            for c in tone(1000.0, from, from as usize).chunks(441) {
                rs.process(c, &mut out);
            }
            let short = i64::from(to) - out.len() as i64;
            assert!((0..60).contains(&short), "{from} to {to}: {}", out.len());
            // (`amp` counts at 48 kHz: the tone as it is seen from there.)
            let whole = &out[to as usize / 10..to as usize / 10 * 9];
            let a = amp(whole, 1000.0 * 48_000.0 / to as f32);
            assert!((a - 0.5).abs() < 0.02, "{from} to {to}: {a}");
        }
    }

    /// What the lower rate can't hold is taken out, not folded down into what is heard.
    #[test]
    fn sound_above_the_lower_rates_half_is_taken_out() {
        let mut rs = Resampler::new(96_000, 48_000);
        let mut out = Vec::new();
        rs.process(&tone(36_000.0, 96_000, 96_000), &mut out);
        let peak = out[4_800..].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak < 0.005, "{peak}");
    }
}
