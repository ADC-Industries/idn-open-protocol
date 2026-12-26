//! The mix's arithmetic the desk and the phones share (idn-iem.md §I.8.3): a phone mixes
//! "as the desk's own", so the desk takes its pan law from here (idn-mixer's desk).

/// Levels: dB, −144 (off) to +10, as the desk keeps them.
pub const LEVEL_MIN: f32 = -144.0;
pub const LEVEL_MAX: f32 = 10.0;

/// dB as a gain ([`LEVEL_MIN`] and below: off), on the desk and the phones alike (the
/// desk's was off from −120 dB).
#[inline]
pub fn gain(db: f32) -> f32 {
    if !db.is_finite() || db <= LEVEL_MIN {
        0.0
    } else {
        // 10^(db/20), as a power of two (cheaper than powf; per sample in the desk's
        // dynamics).
        (db * (std::f32::consts::LOG2_10 / 20.0)).exp2()
    }
}

/// A level as it is kept: within [`LEVEL_MIN`] to [`LEVEL_MAX`], off when it is no number.
/// The desk's rule for its mixes, and the phone's for what a desk sends it.
pub fn level(db: f32) -> f32 {
    if db.is_finite() {
        db.clamp(LEVEL_MIN, LEVEL_MAX)
    } else {
        LEVEL_MIN
    }
}

/// A linear level (a peak, an RMS) in dB with one decimal, as meters are shown: from
/// [`LEVEL_MIN`] (silence, and anything not a number).
pub fn level_db(v: f32) -> f64 {
    let d = if v > 1e-7 && v.is_finite() {
        20.0 * f64::from(v).log10()
    } else {
        f64::from(LEVEL_MIN)
    };
    (d.max(f64::from(LEVEL_MIN)) * 10.0).round() / 10.0
}

/// The loudest sample a meter takes (+60 dB), so a block's sum stays finite.
pub const METER_SAMPLE_MAX: f32 = 1000.0;

/// The meters' ballistics, the desk's for the phones and the phone's own: a peak falls,
/// and the RMS averages, with this time constant (s).
pub const METER_TIME_S: f32 = 0.3;

/// What a meter keeps of itself over a block of `secs`, falling with time constant
/// `time_s`.
pub fn meter_fall(secs: f32, time_s: f32) -> f32 {
    (-secs / time_s).exp()
}

/// A block of `samples` into a meter: its `peak` (held, falling) and `mean_square`
/// (averaged), linear; `fall` is what each keeps of itself over the block
/// ([`meter_fall`]). A sample not a number is left out, a wild one clamped
/// ([`METER_SAMPLE_MAX`]): the levels stay finite. The desk's meters for the phones and
/// the phone's own output meter (idn-iem.md §I.7.1), one rule.
pub fn measure(
    peak: &mut f32,
    mean_square: &mut f32,
    samples: impl Iterator<Item = f32>,
    fall: f32,
) {
    let (mut top, mut sum, mut n) = (0f32, 0f32, 0usize);
    for v in samples {
        n += 1;
        if v.is_finite() {
            let a = v.abs().min(METER_SAMPLE_MAX);
            top = top.max(a);
            sum += a * a;
        }
    }
    let mean = (sum / n.max(1) as f32).min(METER_SAMPLE_MAX * METER_SAMPLE_MAX);
    *peak = top.max(*peak * fall);
    *mean_square = mean + (*mean_square - mean) * fall;
}

/// The equal-power pan law: (left, right) gains, −3 dB each at the centre; `p` from −1
/// (left) to +1 (right), anything not a number as the centre.
pub fn pan_law(p: f32) -> (f32, f32) {
    let p = if p.is_finite() {
        p.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let a = (p + 1.0) * std::f32::consts::FRAC_PI_4;
    (a.cos(), a.sin())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_pans() {
        assert_eq!(gain(LEVEL_MIN), 0.0);
        assert_eq!(gain(f32::NAN), 0.0);
        assert_eq!((level(300.0), level(-300.0)), (LEVEL_MAX, LEVEL_MIN));
        assert_eq!((level(-6.5), level(f32::INFINITY)), (-6.5, LEVEL_MIN));
        assert!((gain(-6.0) - 0.501).abs() < 0.001);
        let (l, r) = pan_law(0.0);
        assert!((l - r).abs() < 1e-6 && (l - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        let (l, r) = pan_law(-1.0);
        assert!((l - 1.0).abs() < 1e-6 && r.abs() < 1e-6);
        assert_eq!(pan_law(f32::NAN), pan_law(0.0));
        assert_eq!(level_db(0.0), -144.0);
        assert_eq!(level_db(f32::NAN), -144.0);
        assert_eq!(level_db(0.5), -6.0);
    }

    /// The meter: a NaN or infinity left out, a wild sample clamped, the levels finite;
    /// its peak holds and falls.
    #[test]
    fn a_meter_stays_finite_and_falls() {
        let (mut p, mut ms) = (0f32, 0f32);
        let wild = [f32::NAN, 0.5, f32::INFINITY, f32::MAX, -f32::MAX];
        for _ in 0..1000 {
            measure(&mut p, &mut ms, wild.iter().copied(), 0.9);
        }
        assert!(p.is_finite() && ms.is_finite(), "{p} {ms}");
        assert_eq!(p, METER_SAMPLE_MAX);
        measure(&mut p, &mut ms, [0.0f32; 4].into_iter(), 0.5);
        assert_eq!(p, METER_SAMPLE_MAX * 0.5);
    }
}
