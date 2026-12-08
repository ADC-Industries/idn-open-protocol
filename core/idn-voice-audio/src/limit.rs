//! Talkers summed at unity may pass full scale: held under it, never wrapped or
//! hard-clipped. A desk input's sum goes through a smoothed limiter ([`Limiter`]); a
//! handset's speaker mix through an instant soft clip ([`soft_clip`]).

/// The limiter's threshold: a sum above it is brought down to it (−3 dBFS); one talker
/// below it passes unchanged.
pub const LIMIT_THRESHOLD: f32 = 0.708;
/// The limiter's ceiling: the output is never above it (−1 dBFS).
pub const LIMIT_CEILING: f32 = 0.891;
/// The limiter's attack and release, ms.
pub const LIMIT_ATTACK_MS: f32 = 1.0;
pub const LIMIT_RELEASE_MS: f32 = 150.0;
/// Where the soft clip starts bending (and the most it gives is a tenth above it).
pub const SOFT_CLIP_KNEE: f32 = 0.9;

/// The sum held under [`LIMIT_CEILING`] without hard clipping: a smoothed gain (peak
/// envelope, [`LIMIT_ATTACK_MS`] attack, [`LIMIT_RELEASE_MS`] release, at 48 kHz) brings
/// the sum down to [`LIMIT_THRESHOLD`], and a soft knee (tanh) above the threshold takes
/// what the attack lets through, approaching the ceiling and never above it. One talker
/// below the threshold passes unchanged.
pub struct Limiter {
    env: f32,
    attack: f32,
    release: f32,
}

impl Default for Limiter {
    fn default() -> Self {
        let coef = |ms: f32| 1.0 - (-1.0 / (48.0 * ms)).exp();
        Limiter {
            env: 0.0,
            attack: coef(LIMIT_ATTACK_MS),
            release: coef(LIMIT_RELEASE_MS),
        }
    }
}

/// The soft knee: linear to the threshold, then tanh towards the ceiling (smooth at the
/// threshold: the same slope).
fn knee(x: f32) -> f32 {
    let a = x.abs();
    if a <= LIMIT_THRESHOLD {
        return x;
    }
    let room = LIMIT_CEILING - LIMIT_THRESHOLD;
    (LIMIT_THRESHOLD + room * ((a - LIMIT_THRESHOLD) / room).tanh()).copysign(x)
}

impl Limiter {
    /// A stereo block, in place (anything not a number as silence).
    pub fn run(&mut self, l: &mut [f32], r: &mut [f32]) {
        for (a, b) in l.iter_mut().zip(r.iter_mut()) {
            if !a.is_finite() {
                *a = 0.0;
            }
            if !b.is_finite() {
                *b = 0.0;
            }
            let p = a.abs().max(b.abs());
            let c = if p > self.env {
                self.attack
            } else {
                self.release
            };
            self.env += (p - self.env) * c;
            let g = if self.env > LIMIT_THRESHOLD {
                LIMIT_THRESHOLD / self.env
            } else {
                1.0
            };
            *a = knee(*a * g);
            *b = knee(*b * g);
        }
    }
}

/// Samples above [`SOFT_CLIP_KNEE`] bent softly (tanh) towards full scale, in place.
pub fn soft_clip(x: &mut [f32]) {
    let room = 1.0 - SOFT_CLIP_KNEE;
    for m in x.iter_mut() {
        if m.abs() > SOFT_CLIP_KNEE {
            *m = m.signum() * (SOFT_CLIP_KNEE + room * ((m.abs() - SOFT_CLIP_KNEE) / room).tanh());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two full-scale talkers at once stay under the ceiling, without hard clipping (no
    /// flat tops: hardly any samples at the ceiling); one talker below the threshold
    /// passes unchanged.
    #[test]
    fn the_limiter_holds_two_full_scale_talkers() {
        let sine = |f: f32, a: f32| -> Vec<f32> {
            (0..48_000)
                .map(|i| a * (i as f32 * 2.0 * std::f32::consts::PI * f / 48_000.0).sin())
                .collect()
        };
        let a = sine(300.0, 1.0);
        let b = sine(440.0, 1.0);
        let mut l: Vec<f32> = a.iter().zip(&b).map(|(x, y)| x + y).collect();
        let mut r = l.clone();
        let mut lim = Limiter::default();
        for (cl, cr) in l.chunks_mut(960).zip(r.chunks_mut(960)) {
            lim.run(cl, cr);
        }
        let peak = l.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak < LIMIT_CEILING, "peak {peak}");
        let near = l.iter().filter(|v| v.abs() > 0.98 * LIMIT_CEILING).count();
        assert!(near < l.len() / 100, "{near} samples at the ceiling");
        // No flat tops: neighbours near the peak still differ.
        let flat = l
            .windows(3)
            .filter(|w| w[0].abs() > 0.8 && w[0] == w[1] && w[1] == w[2])
            .count();
        assert_eq!(flat, 0);
        // One talker at −3.1 dBFS: unchanged.
        let one = sine(440.0, 0.7);
        let (mut l, mut r) = (one.clone(), one.clone());
        let mut lim = Limiter::default();
        lim.run(&mut l, &mut r);
        assert_eq!(l, one);
    }

    #[test]
    fn the_soft_clip_bends_only_above_its_knee() {
        let mut x = [0.5, -0.9, 1.5, -3.0];
        soft_clip(&mut x);
        assert_eq!(&x[..2], &[0.5, -0.9]);
        assert!(x[2] > 0.9 && x[2] < 1.0, "{}", x[2]);
        assert!(x[3] < -0.9 && x[3] >= -1.0, "{}", x[3]);
    }
}
