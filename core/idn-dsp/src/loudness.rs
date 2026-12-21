//! Loudness (ITU-R BS.1770 / EBU R128): the desk's meters and its exports, and the level of
//! each talk IDN Voice records. K-weighted (the standard's two filters at the sound's
//! rate), mean square per 100 ms; momentary over the last 400 ms, short-term over the last
//! 3 s and integrated (gated) since the last reset, in LUFS.

/// The integrated meter's bins: −70 to +5 LUFS in 0.05 LU.
const GATE_BINS: usize = 1500;

/// Below this an integrated loudness is silence (the standard's absolute gate), LUFS.
pub const SILENCE_LUFS: f32 = -70.0;

/// A loudness meter of a stereo signal (mono: the same on both sides).
#[derive(Clone)]
pub struct Loudness {
    /// Per side, the two biquads' state (x1, x2, y1, y2).
    z: [[[f64; 4]; 2]; 2],
    /// The sum of squares and samples of the 100 ms being filled.
    acc: f64,
    count: usize,
    /// The last 30 blocks' mean squares (both sides summed), newest last.
    blocks: std::collections::VecDeque<f64>,
    /// Integrated loudness: every 400 ms gating block (one each 100 ms) above −70 LUFS,
    /// by its loudness in 0.05 LU bins from −70: (blocks, their mean squares' sum). Fixed
    /// memory however long it runs.
    gates: Vec<(u64, f64)>,
    /// The K-weighting at the sound's rate ([`k_weight`]) and samples in 100 ms.
    k: [[f64; 5]; 2],
    block: usize,
}

impl Loudness {
    /// A meter for sound at `rate` Hz.
    pub fn at(rate: u32) -> Loudness {
        Loudness {
            z: [[[0.0; 4]; 2]; 2],
            acc: 0.0,
            count: 0,
            // (Room for its 30 from the start: none made while it runs.)
            blocks: std::collections::VecDeque::with_capacity(32),
            gates: vec![(0, 0.0); GATE_BINS],
            k: k_weight(rate),
            block: (rate / 10) as usize,
        }
    }

    /// Takes a block of the left and right channels.
    pub fn take(&mut self, l: &[f32], r: &[f32]) {
        for k in 0..l.len().min(r.len()) {
            let mut sq = 0.0;
            for (side, x) in [l[k], r[k]].into_iter().enumerate() {
                let mut v = f64::from(x);
                for (stage, c) in self.k.iter().enumerate() {
                    let z = &mut self.z[side][stage];
                    let y = c[0] * v + c[1] * z[0] + c[2] * z[1] - c[3] * z[2] - c[4] * z[3];
                    (z[1], z[0], z[3], z[2]) = (z[0], v, z[2], y);
                    v = y;
                }
                sq += v * v;
            }
            self.acc += sq;
            self.count += 1;
            if self.count == self.block {
                self.blocks.push_back(self.acc / self.block as f64);
                if self.blocks.len() > 30 {
                    self.blocks.pop_front();
                }
                // A 400 ms gating block (75% overlapping the last), for the integrated
                // loudness: kept above the absolute gate.
                if self.blocks.len() >= 4 {
                    let ms = self.blocks.iter().rev().take(4).sum::<f64>() / 4.0;
                    let lk = -0.691 + 10.0 * ms.max(1e-20).log10();
                    if lk > f64::from(SILENCE_LUFS) {
                        let bin = (((lk + 70.0) * 20.0) as usize).min(GATE_BINS - 1);
                        self.gates[bin].0 += 1;
                        self.gates[bin].1 += ms;
                    }
                }
                (self.acc, self.count) = (0.0, 0);
            }
        }
    }

    fn over(&self, n: usize) -> f32 {
        let take = self.blocks.len().min(n);
        if take == 0 {
            return -144.0;
        }
        let ms: f64 = self.blocks.iter().rev().take(take).sum::<f64>() / take as f64;
        if ms <= 1e-15 {
            -144.0
        } else {
            (-0.691 + 10.0 * ms.log10()) as f32
        }
    }

    /// The last 400 ms, LUFS.
    pub fn momentary(&self) -> f32 {
        self.over(4)
    }

    /// The last 3 s, LUFS.
    pub fn short_term(&self) -> f32 {
        self.over(30)
    }

    /// Since the last reset (EBU R128, BS.1770-4): the gating blocks above −70 LUFS, then
    /// those within 10 LU of their mean, LUFS (−144 before any).
    pub fn integrated(&self) -> f32 {
        let mean = |from: usize| {
            let (n, sum) = self.gates[from..]
                .iter()
                .fold((0u64, 0.0f64), |(n, s), &(k, v)| (n + k, s + v));
            (n > 0).then(|| -0.691 + 10.0 * (sum / n as f64).log10())
        };
        let Some(abs) = mean(0) else {
            return -144.0;
        };
        let rel = ((abs - 10.0 + 70.0) * 20.0).max(0.0) as usize;
        mean(rel.min(GATE_BINS - 1)).unwrap_or(abs) as f32
    }

    /// Starts the integrated loudness again (a new service).
    pub fn reset_integrated(&mut self) {
        self.gates.iter_mut().for_each(|g| *g = (0, 0.0));
    }

    /// Starts the whole meter again (one turned off and on): nothing made or freed.
    pub fn reset(&mut self) {
        self.z = [[[0.0; 4]; 2]; 2];
        (self.acc, self.count) = (0.0, 0);
        self.blocks.clear();
        self.reset_integrated();
    }
}

/// BS.1770's K-weighting at `rate` Hz: the high shelf and the high-pass from their
/// analogue prototypes (the standard's frequencies, gains and Qs), bilinear; at 48 kHz
/// the standard's own values. Each (b0, b1, b2, a1, a2).
pub fn k_weight(rate: u32) -> [[f64; 5]; 2] {
    let fs = f64::from(rate.max(8000));
    let shelf = {
        let (f0, g, q) = (
            1_681.974_450_955_533,
            3.999_843_853_973_347,
            0.707_175_236_955_419_6,
        );
        let k = (std::f64::consts::PI * f0 / fs).tan();
        let vh = 10f64.powf(g / 20.0);
        let vb = vh.powf(0.499_666_774_154_541_6);
        let a0 = 1.0 + k / q + k * k;
        [
            (vh + vb * k / q + k * k) / a0,
            2.0 * (k * k - vh) / a0,
            (vh - vb * k / q + k * k) / a0,
            2.0 * (k * k - 1.0) / a0,
            (1.0 - k / q + k * k) / a0,
        ]
    };
    let high_pass = {
        let (f0, q) = (38.135_470_876_024_44, 0.500_327_037_323_877_3);
        let k = (std::f64::consts::PI * f0 / fs).tan();
        let a0 = 1.0 + k / q + k * k;
        [
            1.0,
            -2.0,
            1.0,
            2.0 * (k * k - 1.0) / a0,
            (1.0 - k / q + k * k) / a0,
        ]
    };
    [shelf, high_pass]
}

/// A mono sound's integrated loudness (counted as the same sound on both sides, as it
/// plays), LUFS; `None` for silence, or sound too short for one gating block (400 ms).
pub fn integrated_mono(rate: u32, samples: &[f32]) -> Option<f32> {
    let mut m = Loudness::at(rate);
    m.take(samples, samples);
    Some(m.integrated()).filter(|l| *l > SILENCE_LUFS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `secs` of a `hz` sine at `db` dBFS, at 48 kHz.
    fn sine(hz: f32, db: f32, secs: f32) -> Vec<f32> {
        let a = 10f32.powf(db / 20.0);
        (0..(secs * 48_000.0) as usize)
            .map(|i| a * (2.0 * std::f32::consts::PI * hz * i as f32 / 48_000.0).sin())
            .collect()
    }

    /// EBU Tech 3341's reference: a 1 kHz sine at −23 dBFS on both channels reads −23
    /// LUFS (±0.1) momentary, short-term and integrated.
    #[test]
    fn the_reference_tone_reads_its_level() {
        let x = sine(1000.0, -23.0, 4.0);
        let mut l = Loudness::at(48_000);
        for c in x.chunks(96) {
            l.take(c, c);
        }
        assert!((l.momentary() + 23.0).abs() < 0.1, "{}", l.momentary());
        assert!((l.short_term() + 23.0).abs() < 0.1, "{}", l.short_term());
        assert!((l.integrated() + 23.0).abs() < 0.2, "{}", l.integrated());
        // In one piece: the same.
        let once = integrated_mono(48_000, &x).unwrap();
        assert!((once - l.integrated()).abs() < 0.01);
    }

    /// A long quiet stretch below the relative gate doesn't pull the integrated loudness
    /// down; reset, it reads nothing.
    #[test]
    fn integrated_loudness_gates() {
        let mut m = Loudness::at(48_000);
        let loud = sine(997.0, -23.0, 10.0);
        m.take(&loud, &loud);
        let quiet = sine(997.0, -50.0, 20.0);
        m.take(&quiet, &quiet);
        assert!((m.integrated() + 23.0).abs() < 0.2, "{}", m.integrated());
        m.reset_integrated();
        assert_eq!(m.integrated(), -144.0);
        m.reset();
        assert_eq!(m.momentary(), -144.0);
    }

    /// Silence, and sound shorter than a gating block, have no loudness.
    #[test]
    fn silence_has_none() {
        assert_eq!(integrated_mono(48_000, &[0.0; 96_000]), None);
        assert_eq!(integrated_mono(48_000, &sine(1000.0, -20.0, 0.3)), None);
        assert!(integrated_mono(48_000, &sine(1000.0, -20.0, 0.5)).is_some());
    }

    /// At 48 kHz the standard's own coefficients; at another rate the shelf's pole moves.
    #[test]
    fn k_weighting_is_the_standards_at_48k() {
        let k = k_weight(48_000);
        assert!((k[0][0] - 1.535_124_859_586_97).abs() < 1e-6);
        assert!((k[1][3] + 1.990_047_454_833_98).abs() < 1e-6);
        assert!((k_weight(96_000)[0][3] - k[0][3]).abs() > 0.05);
    }
}
