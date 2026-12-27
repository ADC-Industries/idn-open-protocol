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

/// How long before its first sound a part may start, ms: a word's soft beginning is under
/// the level.
const LEAD_MS: i64 = 200;

/// Where the part of `s` (at 16 kHz) from `start_ms` to `end_ms` begins to sound, ms: its
/// start, or [`LEAD_MS`] before the first fiftieth of a second in it at `quiet` or louder
/// when that is later. (whisper starts a part where the one before ended, or where the
/// sound it was given starts, also with seconds of quiet before the first word.) A part
/// with no sound in it keeps its start.
pub(crate) fn sound_from(s: &[f32], start_ms: i64, end_ms: i64, quiet: f32) -> i64 {
    let step = RATE as usize / 50;
    let at = |ms: i64| (ms.max(0) as usize * RATE as usize / 1000).min(s.len());
    let (from, to) = (at(start_ms), at(end_ms));
    if from >= to {
        return start_ms;
    }
    match s[from..to].chunks(step).position(|c| rms(c) >= quiet) {
        Some(n) => start_ms.max(start_ms + n as i64 * 20 - LEAD_MS),
        None => start_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_starts_where_its_sound_does() {
        let r = RATE as usize;
        // 5 s of quiet, then 3 s of sound.
        let mut s = vec![0.0; 8 * r];
        s[5 * r..].fill(0.1);
        assert_eq!(sound_from(&s, 0, 6720, 0.01), 4800);
        // Sound from its start, or within the lead: as it is.
        assert_eq!(sound_from(&s, 5000, 8000, 0.01), 5000);
        assert_eq!(sound_from(&s, 4900, 8000, 0.01), 4900);
        assert_eq!(sound_from(&s, 4700, 8000, 0.01), 4800);
        // No sound in it, an empty part, one past the end: as it is.
        assert_eq!(sound_from(&s, 1000, 4000, 0.01), 1000);
        assert_eq!(sound_from(&s, 6000, 6000, 0.01), 6000);
        assert_eq!(sound_from(&s, 9000, 9500, 0.01), 9000);
        assert_eq!(sound_from(&[], 0, 1000, 0.01), 0);
    }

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
