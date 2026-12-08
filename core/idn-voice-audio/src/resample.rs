//! A streaming sample-rate converter (windowed sinc, 32 taps): a microphone at another rate
//! made 48 kHz for Opus (idn-voice-client), a phone mix made its sound card's rate (idn-iem).

/// A streaming sample-rate converter (windowed sinc, 32 taps): one channel.
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// The next output's place in `hist`.
    pos: f64,
    hist: Vec<f32>,
    /// The filter's cut-off (of the input's Nyquist).
    cut: f64,
}

const HALF: usize = 16;

impl Resampler {
    pub fn new(from: u32, to: u32) -> Resampler {
        let step = f64::from(from.max(1)) / f64::from(to.max(1));
        Resampler {
            step,
            pos: HALF as f64,
            hist: vec![0.0; HALF],
            cut: (1.0 / step).min(1.0) * 0.92,
        }
    }

    fn kernel(&self, x: f64) -> f64 {
        let a = x.abs();
        if a >= HALF as f64 {
            return 0.0;
        }
        let y = std::f64::consts::PI * x * self.cut;
        let sinc = if y.abs() < 1e-9 { 1.0 } else { y.sin() / y };
        // (Blackman over the taps.)
        let t = (x / HALF as f64 + 1.0) * 0.5;
        let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * t).cos()
            + 0.08 * (4.0 * std::f64::consts::PI * t).cos();
        self.cut * sinc * w
    }

    /// `input` in, what it gives out appended to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.hist.extend_from_slice(input);
        while self.pos + (HALF as f64) < self.hist.len() as f64 {
            let base = self.pos.floor() as usize;
            let frac = self.pos - base as f64;
            let mut acc = 0.0f64;
            for j in 0..2 * HALF {
                let k = base + j + 1 - HALF;
                acc += f64::from(self.hist[k]) * self.kernel(frac - (j as f64 + 1.0 - HALF as f64));
            }
            out.push(acc as f32);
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
}
