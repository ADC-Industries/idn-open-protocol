//! What a sound is made of: a tone's distortion and noise, a path's response.
//!
//! Levels are in decibels where a sine that just reaches full scale is 0 dB.

use super::fft::{self, Complex, Window};
use super::level::db;
use std::f64::consts::TAU;
use std::ops::RangeInclusive;

/// The spectrum of a buffer.
#[derive(Clone, Debug, PartialEq)]
pub struct Spectrum {
    /// The level of each bin in dB, from 0 Hz up to and including half the rate. A sine
    /// at full scale reads 0 dB whatever the window, if it sits on a bin.
    pub bins: Vec<f64>,
    /// How far apart two bins are.
    pub bin_hz: f64,
}

impl Spectrum {
    /// The level of the bin nearest to `hz`. `None` outside the spectrum.
    ///
    /// A tone between two bins reads low, by at most 0.01 dB with [`Window::FlatTop`],
    /// 0.5 dB with [`Window::BlackmanHarris7`] and 1.5 dB with [`Window::Hann`].
    pub fn level_at(&self, hz: f64) -> Option<f64> {
        let bin = (hz / self.bin_hz).round();
        (bin >= 0.0)
            .then(|| self.bins.get(bin as usize).copied())
            .flatten()
    }

    /// The highest bin whose frequency lies in `range`: its frequency and its level.
    /// `None` if there is no bin in the range.
    pub fn peak_in(&self, range: RangeInclusive<f64>) -> Option<(f64, f64)> {
        self.bins
            .iter()
            .enumerate()
            .map(|(k, &level)| (k as f64 * self.bin_hz, level))
            .filter(|(hz, _)| range.contains(hz))
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }
}

/// The spectrum of `buf`, taken at `rate`.
///
/// It uses the first samples only, as many as the largest power of two that fits: give a
/// buffer of such a length to use all of it. An empty buffer gives no bins.
pub fn spectrum(buf: &[f32], rate: f64, window: Window) -> Spectrum {
    let n = match buf.len() {
        0 => 0,
        len => 1 << len.ilog2(),
    };
    let shaped: Vec<f64> = buf[..n]
        .iter()
        .zip(window.values(n))
        .map(|(&x, w)| f64::from(x) * w)
        .collect();
    let bins = fft::forward_real(&shaped);
    let last = bins.len().saturating_sub(1);
    let full = n as f64 * window.gain();
    let bins = bins
        .iter()
        .enumerate()
        .map(|(k, b)| {
            // Half of a tone is in the mirrored bin, except at both ends.
            let halves = if k == 0 || k == last { 1.0 } else { 2.0 };
            db(halves * b.length() / full)
        })
        .collect();
    Spectrum {
        bins,
        bin_hz: rate / n.max(1) as f64,
    }
}

/// One component of a sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spur {
    /// Its frequency, right to half a bin.
    pub hz: f64,
    /// Its level against the tone, in dB.
    pub db: f64,
}

/// What a path did to a pure tone. See [`tone_quality`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneQuality {
    /// The tone's own frequency as found.
    pub hz: f64,
    /// The tone's level, where a sine at full scale is 0 dB.
    pub level_db: f64,
    /// The harmonics together (twice the tone's frequency, three times, and so on up to
    /// half the rate) against the tone. Noise under them counts as theirs.
    pub thd_db: f64,
    /// Everything but the tone and a constant offset, against the tone.
    pub thd_n_db: f64,
    /// The tone against everything but itself, its harmonics and a constant offset. A
    /// positive figure, larger is better.
    pub snr_db: f64,
    /// The largest single component that is not the tone, harmonics included. `None` if
    /// there is nothing at all but the tone.
    pub worst_spur: Option<Spur>,
    /// The largest single component that is neither the tone nor a harmonic. This is
    /// where a rate converter's images and aliases show.
    pub worst_other: Option<Spur>,
    /// The noise alone, without any single components, over the whole band from 0 to half
    /// the rate, where a sine at full scale is 0 dB. It is worked out from the middle
    /// one of all bins that belong to no tone or harmonic, for noise that is white.
    pub noise_floor_db: f64,
}

// A component's peak under the window in use fills this many bins on either side.
const LOBE: usize = 8;

// The tone must be at least this many bins above 0, so that its harmonics leave free
// bins between them.
const LEAST_BIN: usize = 4 * LOBE + 2;

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Offset,
    Tone,
    Harmonic,
    Other,
}

/// Measures a pure tone of about `hz` after it went through a path. `rate` is the rate of
/// `buf`, the path's output.
///
/// It looks for the tone within 3 bins or a thousandth of `hz`, whichever is more, so a
/// clock that is a little off does not matter. The tone must be steady: cut off any
/// start, end and silence first. It uses the first samples only, as many as the largest
/// power of two that fits. 65536 samples are a good length: every doubling lowers the
/// noise that hides a small component by 3 dB.
///
/// The window has side lobes below -165 dB, so the figures are limited by the samples
/// themselves. A clean tone in 32-bit samples reads below -140 dB for `thd_n_db`. A
/// component well above the noise is read within 0.1 dB, wherever it lies, if it is more
/// than 16 bins away from any other. Harmonics that a path folds back below half the
/// rate count as other components.
///
/// `None` if there is nothing near `hz`, or if the tone is less than 34 bins above 0 or
/// 8 bins below half the rate. A bin is the rate divided by the samples used.
pub fn tone_quality(buf: &[f32], rate: f64, hz: f64) -> Option<ToneQuality> {
    let spectrum = spectrum(buf, rate, Window::BlackmanHarris7);
    // The square of each bin's height.
    let power: Vec<f64> = spectrum
        .bins
        .iter()
        .map(|level| 10f64.powf(level / 10.0))
        .collect();
    let last = power.len().checked_sub(1)?;
    let top = last.checked_sub(LOBE)?;
    let wanted = hz / spectrum.bin_hz;
    if !(LEAST_BIN as f64..=top as f64).contains(&wanted) {
        return None;
    }
    let search = (wanted * 0.001).max(3.0);
    let from = ((wanted - search).round() as usize).max(LEAST_BIN);
    let to = ((wanted + search).round() as usize).min(top);
    let peak = (from..=to).max_by(|&a, &b| power[a].total_cmp(&power[b]))?;
    // Also turns away samples that are not numbers.
    if power[peak].is_nan() || power[peak] <= 0.0 {
        return None;
    }

    let mut parts = vec![Part::Other; power.len()];
    parts[..=LOBE].fill(Part::Offset);
    let tone_bins = peak - LOBE..=peak + LOBE;
    parts[tone_bins.clone()].fill(Part::Tone);
    // The middle of the peak's energy is the tone's place between the bins.
    let energy: f64 = power[tone_bins.clone()].iter().sum();
    let place = tone_bins.map(|k| k as f64 * power[k]).sum::<f64>() / energy;
    for times in 2u32.. {
        let middle = (place * f64::from(times)).round() as usize;
        if middle > last {
            break;
        }
        for part in &mut parts[middle - LOBE..=(middle + LOBE).min(last)] {
            if *part == Part::Other {
                *part = Part::Harmonic;
            }
        }
    }

    let bandwidth = Window::BlackmanHarris7.noise_bandwidth();
    let sum_of = |wanted: Part| -> f64 {
        let own = power.iter().zip(&parts).filter(|(_, p)| **p == wanted);
        own.map(|(x, _)| x).sum::<f64>() / bandwidth
    };
    let tone = sum_of(Part::Tone);
    let harmonics = sum_of(Part::Harmonic);
    let other = sum_of(Part::Other);
    let against = |x: f64| 10.0 * (x / tone).log10();

    let worst = |among: &[Part]| -> Option<Spur> {
        let own = |k: &usize| among.contains(&parts[*k]);
        let top = (0..=last)
            .filter(own)
            .max_by(|&a, &b| power[a].total_cmp(&power[b]))?;
        // All of its peak, so that a place between two bins makes no difference.
        let around = top.saturating_sub(LOBE)..=(top + LOBE).min(last);
        let whole: f64 = around.filter(own).map(|k| power[k]).sum();
        (whole > 0.0).then(|| Spur {
            hz: top as f64 * spectrum.bin_hz,
            db: against(whole / bandwidth),
        })
    };

    let mut rest: Vec<f64> = power
        .iter()
        .zip(&parts)
        .filter(|(_, p)| **p == Part::Other)
        .map(|(x, _)| *x)
        .collect();
    rest.sort_by(f64::total_cmp);
    let middle = rest.get(rest.len() / 2).copied().unwrap_or(0.0);
    // In noise the bins' energies lie so that the middle one is ln 2 of their mean.
    let noise = middle / std::f64::consts::LN_2 * power.len() as f64 / bandwidth;

    Some(ToneQuality {
        hz: place * spectrum.bin_hz,
        level_db: 10.0 * tone.log10(),
        thd_db: against(harmonics),
        thd_n_db: against(harmonics + other),
        snr_db: -against(other),
        worst_spur: worst(&[Part::Harmonic, Part::Other]),
        worst_other: worst(&[Part::Other]),
        noise_floor_db: 10.0 * noise.log10(),
    })
}

/// The level of a tone at exactly `hz`, in dB where a sine at full scale is 0 dB. `rate`
/// is the rate of `buf`.
///
/// It uses the whole buffer, of any length, and looks at that one frequency, so nothing
/// is lost between bins. The reading is exact to rounding errors if the tone is steady
/// throughout and every other component, 0 Hz and half the rate included, is at least 7
/// times `rate / buf.len()` away. A tone that is a tenth of `rate / buf.len()` off reads
/// 0.02 dB low.
///
/// `None` for an empty buffer, or if `hz` is not above 0 and below half the rate.
pub fn tone_level(buf: &[f32], rate: f64, hz: f64) -> Option<f64> {
    if buf.is_empty() || hz.is_nan() || hz <= 0.0 || hz >= rate / 2.0 {
        return None;
    }
    let window = Window::BlackmanHarris7;
    let n = buf.len() as f64;
    let mut sum = Complex::default();
    for (i, &x) in buf.iter().enumerate() {
        let cycles = hz * i as f64 / rate;
        let shape = window.around(2.0 * i as f64 / n - 1.0);
        sum = sum + Complex::turn(-TAU * cycles.fract()).scale(f64::from(x) * shape);
    }
    Some(db(2.0 * sum.length() / (n * window.gain())))
}

/// A path's response at one frequency.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResponsePoint {
    /// The frequency.
    pub hz: f64,
    /// The level there, in dB. What 0 dB means depends on the function that made it.
    pub db: f64,
    /// How late this frequency comes, in samples, where that was measured. It is read
    /// from the phase, so it is right only while it is less than half a cycle.
    pub delay: Option<f64>,
}

/// The response of a path from one wide sound: how much of each frequency in `sent` is in
/// `heard`. 0 dB means unchanged.
///
/// Both buffers must have the same rate, `rate`, and must be lined up first: find the
/// delay with [`super::delay::delay`] and cut it off the front of `heard`. Send noise, a
/// sweep or a click. `points` says how many figures to give, evenly spaced from 0 to half
/// the rate; each is the mean over its share of the band. Fewer are given where the sent
/// sound holds nothing (less than -90 dB of its strongest part).
///
/// It compares the whole of both buffers at once. That is exact to rounding errors if
/// `heard` holds everything the path made of `sent`: let `sent` begin and end with
/// silence, longer than the path rings. If the sound runs to the end of the buffers
/// instead, a second of noise is good to about 0.05 dB. Other sound mixed in adds errors
/// that more bins to a point (a longer sound or fewer points) make smaller.
///
/// For a path that changes the rate use [`response_of_tones`]. Empty if either buffer is
/// empty or silent, or if `points` is 0.
pub fn response(sent: &[f32], heard: &[f32], rate: f64, points: usize) -> Vec<ResponsePoint> {
    if sent.is_empty() || heard.is_empty() || points == 0 {
        return Vec::new();
    }
    let n = sent.len().max(heard.len()).next_power_of_two();
    let bins_of = |buf: &[f32]| {
        let mut long: Vec<f64> = buf.iter().map(|&x| f64::from(x)).collect();
        long.resize(n, 0.0);
        fft::forward_real(&long)
    };
    let (from, to) = (bins_of(sent), bins_of(heard));
    let last = from.len() - 1;
    // For each point: its frequency in bins, the sent energy, and sent times heard.
    let shares: Vec<(f64, f64, Complex)> = (0..points)
        .map(|p| {
            let edge = |p: usize| p as f64 / points as f64 * last as f64;
            let low = (edge(p).ceil() as usize).min(last);
            let high = (edge(p + 1).ceil() as usize).clamp(low + 1, last + 1);
            let (mut energy, mut both) = (0.0, Complex::default());
            for (s, h) in from[low..high].iter().zip(&to[low..high]) {
                energy += s.power();
                both = both + s.conj() * *h;
            }
            let bins = (high - low) as f64;
            let middle = (low + high - 1) as f64 / 2.0;
            (middle, energy / bins, both.scale(1.0 / bins))
        })
        .collect();
    let strongest = shares.iter().map(|s| s.1).fold(0.0, f64::max);
    if strongest <= 0.0 || to.iter().all(|b| b.power() == 0.0) {
        return Vec::new();
    }
    shares
        .into_iter()
        .filter(|(_, energy, _)| *energy > strongest * 1e-9)
        .map(|(middle, energy, both)| {
            let ratio = both.scale(1.0 / energy);
            let turn = TAU * middle / n as f64;
            ResponsePoint {
                hz: middle * rate / n as f64,
                db: db(ratio.length()),
                delay: (turn > 0.0).then(|| -ratio.angle() / turn),
            }
        })
        .collect()
}

/// The level of each of the tones `hz` in `heard`, by [`tone_level`], in dB where a sine
/// at full scale is 0 dB. No delay is given.
///
/// This serves paths that change the rate: send a [`crate::signal::multitone`] at the
/// path's input rate, and give here what came out and its own rate, `rate`. Subtract the
/// level the tones were sent at. The tones must be 7 times `rate / heard.len()` apart or
/// more. Cut off the start and the end, where the tones are not steady.
///
/// Frequencies that `rate` cannot carry are left out. Empty for an empty buffer.
pub fn response_of_tones(heard: &[f32], rate: f64, hz: &[f64]) -> Vec<ResponsePoint> {
    hz.iter()
        .filter_map(|&hz| {
            tone_level(heard, rate, hz).map(|db| ResponsePoint {
                hz,
                db,
                delay: None,
            })
        })
        .collect()
}

/// How uneven a response is between two frequencies, both included: its highest level
/// less its lowest, in dB. `None` if it has no point there.
pub fn ripple(response: &[ResponsePoint], from_hz: f64, to_hz: f64) -> Option<f64> {
    let mut span: Option<(f64, f64)> = None;
    for point in response {
        if (from_hz..=to_hz).contains(&point.hz) {
            let (low, high) = span.unwrap_or((point.db, point.db));
            span = Some((low.min(point.db), high.max(point.db)));
        }
    }
    span.map(|(low, high)| high - low)
}

/// The frequency where a response has first fallen by `db_down` dB (a positive figure)
/// below its first point, on a straight line between the two points beside it. `None` if
/// it does not fall that far.
///
/// The points must be in order of frequency, and the first must lie where the path is
/// flat. The figure is as fine as the points are close.
pub fn edge(response: &[ResponsePoint], db_down: f64) -> Option<f64> {
    let limit = response.first()?.db - db_down;
    let below = response.iter().position(|p| p.db <= limit)?;
    let there = response[below];
    let Some(before) = below.checked_sub(1).map(|i| response[i]) else {
        return Some(there.hz);
    };
    // The level may be minus infinity, where no line can be drawn.
    if !there.db.is_finite() {
        return Some(there.hz);
    }
    let part = (before.db - limit) / (before.db - there.db);
    Some(before.hz + part * (there.hz - before.hz))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measure::level::from_db;
    use crate::rng::Rng;
    use crate::signal::{
        click, multitone, noise, on_bin, on_bins, silence, sweep, tone, tone_from,
    };

    const N: usize = 65_536;

    fn mix(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(x, y)| x + y).collect()
    }

    // A short filter that is easy to work out: half of this sample, half of the last.
    fn halves(buf: &[f32]) -> Vec<f32> {
        let mut last = 0.0;
        buf.iter()
            .map(|&x| {
                let y = 0.5 * x + 0.5 * last;
                last = x;
                y
            })
            .collect()
    }

    #[test]
    fn a_sine_at_full_scale_reads_nought_whatever_the_window() {
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            let hz = on_bin(rate, 4_096, 5_000.0);
            for window in [
                Window::Rectangle,
                Window::Hann,
                Window::BlackmanHarris4,
                Window::BlackmanHarris7,
                Window::FlatTop,
            ] {
                let s = spectrum(&tone(rate, hz, 1.0, 5_000), rate, window);
                assert_eq!(s.bins.len(), 2_049);
                let level = s.level_at(hz).unwrap();
                assert!(level.abs() < 1e-5, "{window:?} {level}");
                let (at, height) = s.peak_in(0.0..=rate).unwrap();
                assert!((at - hz).abs() < 1e-6 && height == level);
                assert!(s.level_at(hz * 2.0).unwrap() < -80.0);
            }
            // Between two bins the flat top still reads it right.
            let between = hz + 0.5 * rate / 4_096.0;
            let s = spectrum(&tone(rate, between, 1.0, 4_096), rate, Window::FlatTop);
            assert!(s.level_at(between).unwrap().abs() < 0.015);
        }
        let constant = spectrum(&[0.5; 64], 48_000.0, Window::Hann);
        assert!((constant.level_at(0.0).unwrap() - db(0.5)).abs() < 1e-9);
        assert_eq!(constant.level_at(-1_000.0), None);
        assert_eq!(constant.level_at(25_000.0), None);
        assert_eq!(constant.peak_in(1.0..=2.0), None);
    }

    #[test]
    fn a_clean_tone_reads_as_clean_as_its_samples() {
        for (rate, hz) in [(44_100.0, 997.0), (48_000.0, 1_000.0), (96_000.0, 19_000.0)] {
            // Once on a bin and once wherever it falls.
            for hz in [on_bin(rate, N, hz), hz] {
                let q = tone_quality(&tone(rate, hz, 0.9, N), rate, hz).unwrap();
                assert!((q.level_db - db(0.9)).abs() < 1e-4, "{q:?}");
                assert!((q.hz - hz).abs() < 0.01, "{q:?}");
                assert!(q.thd_n_db < -130.0, "{q:?}");
                assert!(q.thd_db < -130.0, "{q:?}");
                assert!(q.snr_db > 130.0, "{q:?}");
                assert!(q.noise_floor_db < -130.0, "{q:?}");
            }
        }
    }

    #[test]
    fn a_harmonic_and_a_spur_are_read_at_their_levels() {
        let rate = 48_000.0;
        let main = tone(rate, 1_000.0, 0.5, N);
        let third = tone_from(rate, 3_000.0, 0.5 * from_db(-80.0), 1.0, N);
        let spur = tone(rate, 7_300.0, 0.5 * from_db(-100.0), N);
        let q = tone_quality(&mix(&mix(&main, &third), &spur), rate, 1_000.0).unwrap();
        assert!((q.thd_db + 80.0).abs() < 0.5, "{q:?}");
        assert!((q.thd_n_db + 79.96).abs() < 0.5, "{q:?}");
        assert!((q.snr_db - 100.0).abs() < 0.5, "{q:?}");
        let worst = q.worst_spur.unwrap();
        assert!((worst.hz - 3_000.0).abs() < 1.0, "{q:?}");
        assert!((worst.db + 80.0).abs() < 0.5, "{q:?}");
        let other = q.worst_other.unwrap();
        assert!((other.hz - 7_300.0).abs() < 1.0, "{q:?}");
        assert!((other.db + 100.0).abs() < 0.5, "{q:?}");
        assert!(q.noise_floor_db < -130.0, "{q:?}");
    }

    #[test]
    fn noise_is_read_at_its_level_and_an_offset_does_not_count() {
        let rate = 48_000.0;
        // Even noise up to 0.001 has the energy of a sine of 0.001·√(2/3).
        let hiss = noise(&mut Rng::new(1), 0.001, N);
        let expected = db(0.001 * (2f64 / 3.0).sqrt());
        let buf: Vec<f32> = mix(&tone(rate, 1_000.0, 0.5, N), &hiss)
            .iter()
            .map(|x| x + 0.1)
            .collect();
        let q = tone_quality(&buf, rate, 1_000.0).unwrap();
        assert!((q.noise_floor_db - expected).abs() < 0.3, "{q:?}");
        assert!((q.thd_n_db - (expected - db(0.5))).abs() < 0.3, "{q:?}");
    }

    #[test]
    fn a_tone_a_little_off_is_still_found() {
        let rate = 48_000.0;
        let q = tone_quality(&tone(rate, 10_001.0, 0.5, N), rate, 10_000.0).unwrap();
        assert!((q.hz - 10_001.0).abs() < 0.01, "{q:?}");
        assert!(q.thd_n_db < -130.0, "{q:?}");
    }

    #[test]
    fn a_tone_that_cannot_be_measured_gives_nothing() {
        let rate = 48_000.0;
        assert_eq!(tone_quality(&[], rate, 1_000.0), None);
        assert_eq!(tone_quality(&silence(N), rate, 1_000.0), None);
        assert_eq!(
            tone_quality(&tone(rate, 1_000.0, 0.5, 256), rate, 1_000.0),
            None
        );
        let t = tone(rate, 1_000.0, 0.5, 8_192);
        for hz in [0.0, -1.0, 10.0, 23_999.0, 50_000.0, f64::NAN] {
            assert_eq!(tone_quality(&t, rate, hz), None);
        }
        let empty = spectrum(&[], rate, Window::Hann);
        assert!(empty.bins.is_empty());
        assert_eq!(empty.level_at(0.0), None);
        assert_eq!(empty.peak_in(0.0..=rate), None);
    }

    #[test]
    fn the_response_of_a_known_filter_is_exact() {
        let rate = 48_000.0;
        let mut hiss = noise(&mut Rng::new(2), 0.5, 30_000);
        hiss.resize(32_000, 0.0);
        let mut glide = sweep(rate, 20.0, 23_000.0, 0.5, 30_000);
        glide.resize(32_000, 0.0);
        for sent in [hiss, glide, click(1_000, 10)] {
            let r = response(&sent, &halves(&sent), rate, 200);
            assert!(r.len() > 185, "{}", r.len());
            for p in r.iter().filter(|p| p.hz > 100.0 && p.hz < 20_000.0) {
                // Its level is a cosine and its delay half a sample throughout.
                let expected = db((std::f64::consts::PI * p.hz / rate).cos());
                assert!((p.db - expected).abs() < 0.05, "{p:?} {expected}");
                // At low frequencies a point's band is wide against its frequency.
                if p.hz > 1_000.0 {
                    assert!((p.delay.unwrap() - 0.5).abs() < 0.02, "{p:?}");
                }
            }
            let down = ripple(&r, 100.0, 12_000.0).unwrap();
            assert!((down - 3.0).abs() < 0.1, "{down}");
            // The cosine is 3 dB down at a quarter of the rate.
            let at = edge(&r, 3.0103).unwrap();
            assert!((at - 12_000.0).abs() < 30.0, "{at}");
        }
    }

    #[test]
    fn a_response_can_run_to_the_end_of_the_buffer() {
        let sent = noise(&mut Rng::new(3), 0.5, 48_000);
        let quieter: Vec<f32> = sent.iter().map(|x| x * 0.5).collect();
        let r = response(&sent, &quieter, 48_000.0, 100);
        assert_eq!(r.len(), 100);
        assert!(ripple(&r, 0.0, 24_000.0).unwrap() < 1e-9);
        assert!((r[50].db - db(0.5)).abs() < 1e-9);
        assert_eq!(edge(&r, 3.0), None);
    }

    #[test]
    fn a_response_from_nothing_is_empty() {
        let sound = click(100, 0);
        assert!(response(&[], &sound, 48_000.0, 10).is_empty());
        assert!(response(&sound, &[], 48_000.0, 10).is_empty());
        assert!(response(&silence(100), &sound, 48_000.0, 10).is_empty());
        assert!(response(&sound, &silence(100), 48_000.0, 10).is_empty());
        assert!(response(&sound, &sound, 48_000.0, 0).is_empty());
        // More points than there are bins, and a buffer of one sample.
        assert_eq!(response(&sound, &sound, 48_000.0, 500).len(), 500);
        assert_eq!(response(&[1.0], &[1.0], 48_000.0, 2).len(), 2);
        assert_eq!(ripple(&[], 0.0, 1.0), None);
        assert_eq!(edge(&[], 3.0), None);
    }

    #[test]
    fn tones_are_read_one_by_one_at_the_rate_they_were_heard() {
        for rate in [44_100.0, 48_000.0] {
            let hz = [100.0, 1_000.0, 1_234.5, 19_999.0];
            // A length that is no power of two.
            let heard = multitone(rate, &hz, 0.2, 30_001);
            let r = response_of_tones(&heard, rate, &hz);
            assert_eq!(r.len(), 4);
            for (p, f) in r.iter().zip(hz) {
                assert_eq!(p.hz, f);
                assert!((p.db - db(0.2)).abs() < 1e-5, "{p:?}");
                assert_eq!(p.delay, None);
            }
            assert!(tone_level(&heard, rate, 5_000.0).unwrap() < -130.0);
        }
        let hz = on_bins(48_000.0, 4_096, &[1_000.0, 23_000.0]);
        let r = response_of_tones(&multitone(48_000.0, &hz, 0.2, 4_096), 44_100.0, &hz);
        assert_eq!(r.len(), 1);
        assert_eq!(tone_level(&[], 48_000.0, 1_000.0), None);
        assert_eq!(tone_level(&[0.0; 9], 48_000.0, 0.0), None);
        assert_eq!(
            tone_level(&[0.0; 9], 48_000.0, 1_000.0),
            Some(f64::NEG_INFINITY)
        );
    }

    #[test]
    fn the_edge_is_drawn_between_two_points() {
        let points: Vec<ResponsePoint> = [(100.0, 0.0), (200.0, -1.0), (300.0, -5.0)]
            .iter()
            .map(|&(hz, db)| ResponsePoint {
                hz,
                db,
                delay: None,
            })
            .collect();
        assert_eq!(edge(&points, 3.0), Some(250.0));
        assert_eq!(edge(&points, 6.0), None);
        assert_eq!(ripple(&points, 150.0, 300.0), Some(4.0));
        assert_eq!(ripple(&points, 400.0, 500.0), None);
    }
}
