//! Test sounds: clicks, tones, sweeps and noise.
//!
//! The functions fill buffers at a steady rate. The [`Sound`]s are defined at every
//! moment instead, so that a card whose clock drifts, or two cards at different rates,
//! can each take samples of the same sound at their own times.
//!
//! Rates are in samples a second, frequencies in cycles a second. A tone must stay below
//! half the rate, else it folds back to another frequency; nothing here checks that.

use crate::measure::fft::Window;
use crate::measure::level::sinc;
use crate::rng::Rng;
use std::f64::consts::TAU;

/// `n` samples of silence.
pub fn silence(n: usize) -> Vec<f32> {
    vec![0.0; n]
}

/// `n` samples, all 0 but the one at `at`, which is 1. Silence if `at` is not below `n`.
pub fn click(n: usize, at: usize) -> Vec<f32> {
    let mut buf = silence(n);
    if let Some(x) = buf.get_mut(at) {
        *x = 1.0;
    }
    buf
}

/// `n` samples with a click of one sample at `first` and then at every `every` samples.
/// If `every` is 0 there is only the first.
pub fn clicks(n: usize, every: usize, first: usize) -> Vec<f32> {
    if every == 0 {
        return click(n, first);
    }
    let mut buf = silence(n);
    for x in buf.iter_mut().skip(first).step_by(every) {
        *x = 1.0;
    }
    buf
}

/// A sine of the height `amplitude` that starts at 0 and rises.
pub fn tone(rate: f64, hz: f64, amplitude: f64, n: usize) -> Vec<f32> {
    tone_from(rate, hz, amplitude, 0.0, n)
}

/// A sine of the height `amplitude` that starts at the angle `phase`, in radians.
pub fn tone_from(rate: f64, hz: f64, amplitude: f64, phase: f64, n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| (amplitude * sine(hz * i as f64 / rate, phase)) as f32)
        .collect()
}

// Only the part of a cycle goes into the sine, so an hour in is as exact as the start.
fn sine(cycles: f64, phase: f64) -> f64 {
    (TAU * cycles.fract() + phase).sin()
}

/// Several sines together, each of the height `amplitude_each` and each starting at 0.
/// The sum may reach as many times that height as there are tones.
pub fn multitone(rate: f64, hz: &[f64], amplitude_each: f64, n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| {
            let sum: f64 = hz.iter().map(|f| sine(f * i as f64 / rate, 0.0)).sum();
            (amplitude_each * sum) as f32
        })
        .collect()
}

/// A sine that glides from `from_hz` to `to_hz` over the whole buffer, taking the same
/// time for every octave.
///
/// Both frequencies must be above 0; otherwise the result is silence.
pub fn sweep(rate: f64, from_hz: f64, to_hz: f64, amplitude: f64, n: usize) -> Vec<f32> {
    if from_hz <= 0.0 || to_hz <= 0.0 {
        return silence(n);
    }
    let octaves = (to_hz / from_hz).ln();
    if octaves.abs() < 1e-9 {
        return tone(rate, from_hz, amplitude, n);
    }
    let seconds = n as f64 / rate;
    (0..n)
        .map(|i| {
            let done = i as f64 / n as f64;
            // The frequency, summed up from the start until now.
            let cycles = from_hz * seconds / octaves * (octaves * done).exp_m1();
            (amplitude * sine(cycles, 0.0)) as f32
        })
        .collect()
}

/// White noise: every sample is drawn evenly between `-amplitude` and `amplitude`,
/// whatever the ones before it. Its root mean square is `amplitude/√3`.
pub fn noise(rng: &mut Rng, amplitude: f64, n: usize) -> Vec<f32> {
    (0..n)
        .map(|_| rng.range(-amplitude, amplitude) as f32)
        .collect()
}

/// A burst that a delay measurement finds easily: every sample is `amplitude` or
/// `-amplitude`, at random but always the same for the same `seed`.
///
/// It matches itself at one position only, and it carries the most energy a peak of
/// `amplitude` allows. Its spectrum is flat, so it still has a sharp match after a filter
/// or a rate converter. 500 samples or more are found with ease. For two rates, use a
/// [`ClickTrain`] sampled at each instead.
pub fn marker(seed: u64, amplitude: f64, n: usize) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    (0..n)
        .map(|_| {
            let up = rng.chance(0.5);
            (if up { amplitude } else { -amplitude }) as f32
        })
        .collect()
}

/// `n` samples of silence with a soft click whose middle is at `at`, which may lie
/// between two samples. Its height there is 1.
///
/// It holds nothing above `below_hz` (at least 85 dB down), so it can be placed to any
/// part of a sample and passes through a filter that is flat up to there unchanged.
pub fn fine_click(rate: f64, n: usize, at: f64, below_hz: f64) -> Vec<f32> {
    (0..n)
        .map(|i| pulse((i as f64 - at) / rate, below_hz) as f32)
        .collect()
}

// Half the length of a soft click, in cycles of the frequency it stays below.
const PULSE_CYCLES: f64 = 16.0;

// A sinc under a window. The window widens the sinc's edge by 2 / (half its length), so
// the sinc itself stops that much lower.
fn pulse(seconds: f64, below_hz: f64) -> f64 {
    let place = seconds * below_hz / PULSE_CYCLES;
    if place.abs() >= 1.0 {
        return 0.0;
    }
    let edge_hz = below_hz * (1.0 - 2.0 / PULSE_CYCLES);
    sinc(2.0 * edge_hz * seconds) * Window::BlackmanHarris4.around(place)
}

/// The frequency nearest to `hz` that fits a buffer of `n` samples in a whole, odd number
/// of cycles, and lies above 0 and below half the rate.
///
/// Such a tone sits on one bin of a transform of `n` samples, which gives the most exact
/// spectrum. If `n` is a power of two, as the measurements use, an odd number of cycles
/// also means that no sample repeats, so rounding errors spread as noise. If `n` is
/// below 4, `hz` comes back unchanged.
pub fn on_bin(rate: f64, n: usize, hz: f64) -> f64 {
    let half = n / 2;
    if half < 2 {
        return hz;
    }
    let odd = 2.0 * ((hz * n as f64 / rate - 1.0) / 2.0).round() + 1.0;
    // The highest odd number below half.
    let top = half - 1 - usize::from(half % 2 == 1);
    odd.clamp(1.0, top as f64) * rate / n as f64
}

/// [`on_bin`] for each of several frequencies. Two that are less than two bins apart may
/// come out the same.
pub fn on_bins(rate: f64, n: usize, hz: &[f64]) -> Vec<f64> {
    hz.iter().map(|&f| on_bin(rate, n, f)).collect()
}

/// A sound that has a value at every moment, not only at the samples of one rate.
pub trait Sound {
    /// The sound's value `seconds` after its start. Times before the start are allowed.
    fn at(&self, seconds: f64) -> f32;
}

/// The sound as heard at each of the `times`, in seconds: what a card records whose
/// clock ticks at those times.
pub fn sample<S: Sound + ?Sized>(sound: &S, times: impl Iterator<Item = f64>) -> Vec<f32> {
    times.map(|t| sound.at(t)).collect()
}

/// `n` samples of the sound at a steady rate, the first at time 0.
pub fn sample_steady<S: Sound + ?Sized>(sound: &S, rate: f64, n: usize) -> Vec<f32> {
    sample(sound, (0..n).map(|i| i as f64 / rate))
}

/// Silence, as a [`Sound`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quiet;

impl Sound for Quiet {
    fn at(&self, _seconds: f64) -> f32 {
        0.0
    }
}

/// An endless sine, as a [`Sound`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tone {
    /// Its frequency.
    pub hz: f64,
    /// Its height.
    pub amplitude: f64,
    /// Its angle at time 0, in radians.
    pub phase: f64,
}

impl Tone {
    /// A sine that is at 0 and rising at time 0.
    pub fn new(hz: f64, amplitude: f64) -> Self {
        Self {
            hz,
            amplitude,
            phase: 0.0,
        }
    }

    fn value(&self, seconds: f64) -> f64 {
        self.amplitude * sine(self.hz * seconds, self.phase)
    }
}

impl Sound for Tone {
    fn at(&self, seconds: f64) -> f32 {
        self.value(seconds) as f32
    }
}

/// Several sines together, as a [`Sound`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tones(pub Vec<Tone>);

impl Sound for Tones {
    fn at(&self, seconds: f64) -> f32 {
        self.0.iter().map(|t| t.value(seconds)).sum::<f64>() as f32
    }
}

/// Soft clicks at given times, as a [`Sound`].
///
/// Each is the click of [`fine_click`], so the train holds nothing above the frequency
/// it was made for. A card may take samples of it at any moments, as long as its rate is
/// above twice that frequency.
#[derive(Clone, Debug, PartialEq)]
pub struct ClickTrain {
    times: Vec<f64>,
    below_hz: f64,
    amplitude: f64,
}

impl ClickTrain {
    /// Clicks of the height `amplitude` whose middles are at the `times`, in seconds and
    /// in any order, holding nothing above `below_hz`.
    pub fn new(mut times: Vec<f64>, below_hz: f64, amplitude: f64) -> Self {
        times.sort_by(f64::total_cmp);
        Self {
            times,
            below_hz,
            amplitude,
        }
    }

    /// `count` clicks of height 1, the first at `first` seconds and then one every
    /// `every` seconds.
    pub fn steady(first: f64, every: f64, count: usize, below_hz: f64) -> Self {
        let times = (0..count).map(|i| first + every * i as f64).collect();
        Self::new(times, below_hz, 1.0)
    }

    /// The times of the clicks' middles, in order.
    pub fn times(&self) -> &[f64] {
        &self.times
    }
}

impl Sound for ClickTrain {
    fn at(&self, seconds: f64) -> f32 {
        let reach = PULSE_CYCLES / self.below_hz;
        let from = self.times.partition_point(|&t| t < seconds - reach);
        let sum: f64 = self.times[from..]
            .iter()
            .take_while(|&&t| t <= seconds + reach)
            .map(|&t| pulse(seconds - t, self.below_hz))
            .sum();
        (self.amplitude * sum) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measure::level::{offset, peak, rms};
    use crate::measure::spectrum::spectrum;

    #[test]
    fn clicks_are_where_they_were_asked_for() {
        assert_eq!(click(5, 2), [0.0, 0.0, 1.0, 0.0, 0.0]);
        assert_eq!(click(2, 2), [0.0, 0.0]);
        assert_eq!(clicks(7, 3, 1), [0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert_eq!(clicks(3, 0, 1), [0.0, 1.0, 0.0]);
        assert_eq!(clicks(3, 1, 9), [0.0; 3]);
        assert!(clicks(0, 3, 0).is_empty());
    }

    #[test]
    fn a_tone_goes_through_its_cycle() {
        let t = tone(8.0, 1.0, 0.5, 8);
        for (i, expected) in [(0, 0.0), (2, 0.5), (4, 0.0), (6, -0.5)] {
            assert!((t[i] - expected).abs() < 1e-7, "{i}: {}", t[i]);
        }
        let quarter_on = tone_from(8.0, 1.0, 0.5, TAU / 4.0, 8);
        assert!((quarter_on[0] - 0.5).abs() < 1e-7);
        let two = multitone(8.0, &[1.0, 2.0], 0.5, 8);
        assert!((two[1] - (t[1] + 0.5)).abs() < 1e-6);
    }

    #[test]
    fn a_sweep_starts_and_ends_at_its_frequencies() {
        let (rate, n) = (48_000.0, 96_000);
        let s = sweep(rate, 100.0, 10_000.0, 0.5, n);
        assert_eq!(s.len(), n);
        let crossings = |part: &[f32]| {
            part.windows(2)
                .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
                .count()
        };
        // In the middle of the time it has done half the octaves: 1 kHz.
        let middle = crossings(&s[n / 2 - 2_400..n / 2 + 2_400]);
        assert!((95..=105).contains(&middle), "{middle}");
        let end = crossings(&s[n - 480..]);
        assert!((95..=101).contains(&end), "{end}");
        assert_eq!(sweep(rate, 0.0, 100.0, 0.5, 4), [0.0; 4]);
        assert_eq!(
            sweep(rate, 500.0, 500.0, 0.5, 64),
            tone(rate, 500.0, 0.5, 64)
        );
        assert!(sweep(rate, 1.0, 2.0, 0.5, 0).is_empty());
    }

    #[test]
    fn noise_and_markers_have_the_height_asked_for() {
        let n = noise(&mut Rng::new(5), 0.5, 100_000);
        assert!(peak(&n) <= 0.5 && peak(&n) > 0.499);
        assert!((rms(&n) - 0.5 / 3f64.sqrt()).abs() < 0.002);
        assert!(offset(&n).abs() < 0.005);
        let m = marker(5, 0.25, 1_000);
        assert!(m.iter().all(|x| x.abs() == 0.25));
        assert!(offset(&m).abs() < 0.03);
        assert_eq!(m, marker(5, 0.25, 1_000));
        assert_ne!(m, marker(6, 0.25, 1_000));
    }

    #[test]
    fn a_soft_click_holds_nothing_above_its_frequency() {
        let c = fine_click(48_000.0, 4_096, 2_000.25, 12_000.0);
        assert!(peak(&c) > 0.9 && peak(&c) < 1.0);
        let s = spectrum(&c, 48_000.0, Window::Rectangle);
        let (_, inside) = s.peak_in(0.0..=9_000.0).unwrap();
        let (_, outside) = s.peak_in(12_000.0..=24_000.0).unwrap();
        assert!(outside < inside - 85.0, "{inside} {outside}");
    }

    #[test]
    fn a_tone_on_a_bin_fits_the_buffer_in_an_odd_number_of_cycles() {
        for (rate, n, hz) in [
            (44_100.0, 65_536, 1_000.0),
            (48_000.0, 4_096, 19_999.0),
            (96_000.0, 6, 40_000.0),
            (48_000.0, 1_024, 0.0),
            (48_000.0, 1_024, 24_000.0),
        ] {
            let f = on_bin(rate, n, hz);
            let cycles = f * n as f64 / rate;
            assert!((cycles - cycles.round()).abs() < 1e-9, "{cycles}");
            assert_eq!(cycles.round() as usize % 2, 1);
            assert!(f > 0.0 && f < rate / 2.0);
        }
        let f = on_bin(48_000.0, 65_536, 1_000.0);
        assert!((f - 1_000.0).abs() <= 48_000.0 / 65_536.0);
        assert_eq!(on_bin(48_000.0, 3, 1_000.0), 1_000.0);
        assert_eq!(on_bins(48_000.0, 65_536, &[1_000.0]), [f]);
    }

    #[test]
    fn a_sound_sampled_steadily_equals_its_buffer() {
        let t = sample_steady(&Tone::new(1_000.0, 0.5), 48_000.0, 500);
        for (a, b) in t.iter().zip(tone(48_000.0, 1_000.0, 0.5, 500)) {
            assert!((a - b).abs() < 1e-6);
        }
        let two = Tones(vec![Tone::new(100.0, 0.5), Tone::new(200.0, 0.5)]);
        let buf = multitone(48_000.0, &[100.0, 200.0], 0.5, 500);
        for (a, b) in sample_steady(&two, 48_000.0, 500).iter().zip(buf) {
            assert!((a - b).abs() < 1e-6);
        }
        assert_eq!(sample_steady(&Quiet, 48_000.0, 3), [0.0; 3]);
    }

    #[test]
    fn a_click_train_has_its_tops_at_the_times_given() {
        let train = ClickTrain::new(vec![0.02, 0.01], 10_000.0, 0.5);
        assert_eq!(train.times(), [0.01, 0.02]);
        assert!((train.at(0.01) - 0.5).abs() < 1e-6);
        assert!((train.at(0.02) - 0.5).abs() < 1e-6);
        assert_eq!(train.at(0.015), 0.0);
        assert_eq!(train.at(-1.0), 0.0);
        let steady = ClickTrain::steady(0.5, 0.25, 3, 10_000.0);
        assert_eq!(steady.times(), [0.5, 0.75, 1.0]);
        let (a, b) = (
            sample_steady(&steady, 48_000.0, 48_000),
            fine_click(48_000.0, 30_000, 24_000.0, 10_000.0),
        );
        for (x, y) in a.iter().zip(&b) {
            assert!((x - y).abs() < 1e-6);
        }
    }
}
