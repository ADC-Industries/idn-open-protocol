//! The mix's arithmetic the desk and the phones share (idn-iem.md §I.8.3): a phone mixes
//! "as the desk's own", so the desk takes its pan law from here (idn-mixer's desk).

/// Levels: dB, −144 (off) to +10, as the desk keeps them.
pub const LEVEL_MIN: f32 = -144.0;
pub const LEVEL_MAX: f32 = 10.0;

/// dB as a gain ([`LEVEL_MIN`] and below: off).
pub fn gain(db: f32) -> f32 {
    if !db.is_finite() || db <= LEVEL_MIN {
        0.0
    } else {
        10f32.powf(db / 20.0)
    }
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
        assert!((gain(-6.0) - 0.501).abs() < 0.001);
        let (l, r) = pan_law(0.0);
        assert!((l - r).abs() < 1e-6 && (l - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        let (l, r) = pan_law(-1.0);
        assert!((l - 1.0).abs() < 1e-6 && r.abs() < 1e-6);
        assert_eq!(pan_law(f32::NAN), pan_law(0.0));
    }
}
