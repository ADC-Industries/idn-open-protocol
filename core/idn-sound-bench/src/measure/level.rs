//! How loud a buffer is.
//!
//! Full scale is a sample of 1.0 or -1.0.

use super::fft::Window;

/// A linear figure in decibels: 1.0 is 0 dB, 0.5 is about -6 dB. The sign is dropped.
/// 0 gives minus infinity.
pub fn db(linear: f64) -> f64 {
    20.0 * linear.abs().log10()
}

/// The linear figure for so many decibels: the reverse of [`db`].
pub fn from_db(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// The largest sample, without its sign. 0 for an empty buffer.
///
/// It looks at the samples only. The wave between them may go higher: see [`true_peak`].
pub fn peak(buf: &[f32]) -> f64 {
    buf.iter().map(|x| f64::from(x.abs())).fold(0.0, f64::max)
}

/// [`peak`] in decibels below full scale. Minus infinity for silence.
pub fn peak_db(buf: &[f32]) -> f64 {
    db(peak(buf))
}

/// The root of the mean square. 0 for an empty buffer.
///
/// A constant offset counts too. A sine of height `a` reads `a/√2`, exactly so when the
/// buffer holds whole cycles.
pub fn rms(buf: &[f32]) -> f64 {
    if buf.is_empty() {
        return 0.0;
    }
    let sum: f64 = buf.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (sum / buf.len() as f64).sqrt()
}

/// [`rms`] in decibels, where a constant 1.0 is 0 dB. A sine that just reaches full
/// scale therefore reads -3.01 dB. Minus infinity for silence.
pub fn rms_db(buf: &[f32]) -> f64 {
    db(rms(buf))
}

/// The mean of the samples: the constant offset. 0 for an empty buffer.
///
/// A tone that does not fill the buffer in whole cycles leaves a small rest here.
pub fn offset(buf: &[f32]) -> f64 {
    if buf.is_empty() {
        return 0.0;
    }
    buf.iter().map(|&x| f64::from(x)).sum::<f64>() / buf.len() as f64
}

/// How many samples are at full scale or above it, on either side.
pub fn clips(buf: &[f32]) -> usize {
    buf.iter().filter(|x| x.abs() >= 1.0).count()
}

// How many samples on each side a point between two samples is worked out from.
const REACH: usize = 32;

/// The highest point of the wave the samples describe, estimated at four times the rate.
/// 0 for an empty buffer.
///
/// Three points between every two samples are worked out with a windowed sinc of 64
/// samples. Beyond both ends of the buffer it assumes silence, so a sound cut off hard
/// there may read higher than its samples.
///
/// The top of the wave may fall between two of the points: the reading is then too low,
/// by at most 0.2 dB up to a quarter of the rate and at most 0.5 dB up to 0.42 of it
/// (20 kHz at 48 kHz). Above 0.43 of the rate the estimate falls off.
pub fn true_peak(buf: &[f32]) -> f64 {
    let mut highest = peak(buf);
    for quarter in 1u8..4 {
        let part = f64::from(quarter) / 4.0;
        // Factor k belongs to the sample k - (REACH - 1) after the point's left neighbour.
        let mut factors: Vec<f64> = (0..2 * REACH)
            .map(|k| {
                let away = k as f64 - (REACH - 1) as f64 - part;
                sinc(away) * Window::BlackmanHarris4.around(away / REACH as f64)
            })
            .collect();
        let sum: f64 = factors.iter().sum();
        for f in &mut factors {
            *f /= sum;
        }
        for left in 0..buf.len() {
            // The first factors fall before the buffer when the point is near its start.
            let skip = (REACH - 1).saturating_sub(left);
            let from = (left + skip) - (REACH - 1);
            let point: f64 = factors[skip..]
                .iter()
                .zip(&buf[from..])
                .map(|(f, &x)| f * f64::from(x))
                .sum();
            highest = highest.max(point.abs());
        }
    }
    highest
}

/// `sin(πx)/(πx)`, and 1 at 0.
pub(crate) fn sinc(x: f64) -> f64 {
    let angle = std::f64::consts::PI * x;
    if angle.abs() < 1e-9 {
        1.0
    } else {
        angle.sin() / angle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::{silence, tone, tone_from};
    use std::f64::consts::{FRAC_PI_4, SQRT_2};

    #[test]
    fn decibels_go_both_ways() {
        assert_eq!(db(1.0), 0.0);
        assert!((db(-0.1) + 20.0).abs() < 1e-12);
        assert_eq!(db(0.0), f64::NEG_INFINITY);
        assert!((from_db(-60.0) - 0.001).abs() < 1e-15);
        assert_eq!(from_db(f64::NEG_INFINITY), 0.0);
    }

    #[test]
    fn a_sine_reads_its_height_and_its_root_mean_square() {
        // 1 kHz at 48 kHz: 100 whole cycles, with samples on the very top.
        let t = tone(48_000.0, 1_000.0, 0.5, 4_800);
        assert!((peak(&t) - 0.5).abs() < 1e-7);
        assert!((peak_db(&t) + 6.0206).abs() < 1e-3);
        assert!((rms(&t) - 0.5 / SQRT_2).abs() < 1e-7);
        assert!((rms_db(&t) + 9.031).abs() < 1e-3);
        assert!(offset(&t).abs() < 1e-8);
        assert_eq!(clips(&t), 0);
    }

    #[test]
    fn an_offset_and_clips_are_counted() {
        let buf = [0.25, 1.0, -1.0, 1.5, 0.999];
        assert_eq!(clips(&buf), 3);
        assert_eq!(peak(&buf), 1.5);
        let moved: Vec<f32> = tone(48_000.0, 1_000.0, 0.5, 4_800)
            .iter()
            .map(|x| x + 0.125)
            .collect();
        assert!((offset(&moved) - 0.125).abs() < 1e-7);
    }

    #[test]
    fn the_true_peak_finds_a_top_between_two_samples() {
        // A quarter of the rate, an eighth of a cycle late: every sample is at 0.707 of
        // the top. Soft ends keep the cut from adding a peak of its own.
        let n = 2_000;
        let t: Vec<f32> = tone_from(48_000.0, 12_000.0, 1.0, FRAC_PI_4, n)
            .iter()
            .zip(Window::Hann.values(n))
            .map(|(x, w)| x * w as f32)
            .collect();
        assert!((peak(&t) - 1.0 / SQRT_2).abs() < 1e-3);
        assert!((true_peak(&t) - 1.0).abs() < 2e-3, "{}", true_peak(&t));
    }

    #[test]
    fn nothing_and_silence_read_nothing() {
        for buf in [Vec::new(), silence(100)] {
            assert_eq!(
                (peak(&buf), rms(&buf), offset(&buf), true_peak(&buf)),
                (0.0, 0.0, 0.0, 0.0)
            );
            assert_eq!(peak_db(&buf), f64::NEG_INFINITY);
            assert_eq!(rms_db(&buf), f64::NEG_INFINITY);
            assert_eq!(clips(&buf), 0);
        }
        assert!((true_peak(&[0.5]) - 0.5).abs() < 1e-7);
    }
}
