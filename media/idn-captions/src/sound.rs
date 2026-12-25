//! How loud sound is: what is told from quiet, for captions and transcripts alike.

use crate::RATE;

/// The level (RMS) of `s`; 0 for none.
pub(crate) fn rms(s: &[f32]) -> f32 {
    if s.is_empty() {
        return 0.0;
    }
    (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt()
}

/// The levels of `s` (at 16 kHz), a tenth of a second at a time.
pub(crate) fn levels(s: &[f32]) -> impl Iterator<Item = f32> + '_ {
    s.chunks(RATE as usize / 10).map(rms)
}

/// Whether any tenth of a second of `s` (at 16 kHz) is at `quiet` or louder: something to
/// listen to.
pub(crate) fn heard(s: &[f32], quiet: f32) -> bool {
    levels(s).any(|l| l >= quiet)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_is_told_from_sound() {
        assert_eq!(rms(&[]), 0.0);
        assert!((rms(&[0.5, -0.5]) - 0.5).abs() < 1e-6);
        let tenth = RATE as usize / 10;
        let mut s = vec![0.0; 5 * tenth];
        assert!(!heard(&s, 0.01) && !heard(&[], 0.01));
        // One loud tenth among quiet ones is enough; the quiet itself is a level.
        s[3 * tenth..4 * tenth].fill(0.1);
        assert!(heard(&s, 0.01));
        assert!(!heard(&s, 0.2));
        assert_eq!(levels(&s).count(), 5);
        assert!(heard(&[0.0], 0.0));
    }
}
