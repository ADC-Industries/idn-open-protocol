//! How late a sound comes out, and how two sources line up.

use super::fft::{self, Complex, Window};
use super::level::sinc;
use std::ops::Range;

/// How far one sound is behind another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Delay {
    /// The lag in whole samples at which the two match best. Negative means earlier.
    pub samples: i64,
    /// The finer position of the best match, counted from `samples`: the whole delay is
    /// `samples + fraction`. It is usually from -0.5 to 0.5.
    ///
    /// It comes from the correlation between whole lags, drawn with a windowed sinc. For
    /// a sound that is wide in frequency and holds nothing above 0.43 of the rate it is
    /// good to 0.001 of a sample. For white noise, clicks of one sample and markers it is
    /// 0 when the delay is whole, and good to about 0.01 when a filter took off the very
    /// top. Other sound mixed in makes it worse. A path that delays low and high
    /// frequencies differently has no single delay; this is then a mean.
    pub fraction: f64,
    /// How loud the sound was heard against how it was sent, at the lag `samples`: 0.5 is
    /// half as high, a negative figure is turned upside down.
    ///
    /// It is the best fit over the samples that overlap. If the true delay lies between
    /// two samples it reads low for high frequencies.
    pub gain: f64,
    /// How clear the match is: the correlation's height at the best lag against its
    /// largest height at any other lag more than [`NEAR`] samples away. 1 would mean that
    /// two lags match equally well. It is held to [`MOST_CONFIDENCE`], which it also
    /// shows when no other lag was looked at.
    pub confidence: f64,
}

impl Delay {
    /// The whole delay, `samples + fraction`.
    pub fn exact(&self) -> f64 {
        self.samples as f64 + self.fraction
    }
}

/// Lags this close to the best one belong to the same match.
pub const NEAR: usize = 8;

/// A match below this [`Delay::confidence`] is not reported. A steady tone stays near 1,
/// since it matches itself again a cycle later.
pub const LEAST_CONFIDENCE: f64 = 1.5;

/// The highest [`Delay::confidence`] that is given.
pub const MOST_CONFIDENCE: f64 = 1e6;

// Two sounds with nothing in common still correlate a little by chance: about 1/√n for
// n samples. A match must be this many times as strong, or plain to see on its own.
const LEAST_ABOVE_CHANCE: f64 = 5.0;
const PLAIN_MATCH: f64 = 0.5;

// How many lags on each side the correlation between two lags is drawn from.
const REACH: usize = 32;

/// How far `heard` is behind `sent`, looking at lags up to `max_lag` samples either way.
///
/// Both buffers must have the same rate, and both must start at the same moment; they may
/// differ in length. The result is exact to the sample for a click, a marker, noise and
/// any other sound that is wide in frequency, also when it is heard quieter, upside down
/// or with other sound added.
///
/// `None` when either buffer is empty, silent or holds a sample that is not a number, and
/// when no lag stands out: below [`LEAST_CONFIDENCE`], no stronger than chance, or still
/// rising at `max_lag`. A steady tone, and clicks at a steady distance shorter than
/// `max_lag`, have no single delay and give `None` or, if few, a low confidence.
pub fn delay(sent: &[f32], heard: &[f32], max_lag: usize) -> Option<Delay> {
    let sent_energy = energy(sent)?;
    let heard_energy = energy(heard)?;
    let longest = sent.len().max(heard.len());
    let span = max_lag.min(longest);
    let reach = span + REACH + 1;
    // Entry `reach + lag` is the match at that lag: 1 for the same sound throughout.
    let matches = correlation(
        sent,
        1.0 / sent_energy.sqrt(),
        heard,
        1.0 / heard_energy.sqrt(),
        reach,
    );
    let (first, last) = (reach - span, reach + span);
    let mut best = first;
    for i in first..=last {
        if matches[i].abs() > matches[best].abs() {
            best = i;
        }
    }
    let height = matches[best].abs();
    if (best == first && matches[first - 1].abs() > height)
        || (best == last && matches[last + 1].abs() > height)
        || (height < PLAIN_MATCH && height * (longest as f64).sqrt() < LEAST_ABOVE_CHANCE)
    {
        return None;
    }
    let other = (first..=last)
        .filter(|&i| i.abs_diff(best) > NEAR)
        .map(|i| matches[i].abs())
        .fold(0.0, f64::max);
    let confidence = if other * MOST_CONFIDENCE <= height {
        MOST_CONFIDENCE
    } else {
        height / other
    };
    if confidence < LEAST_CONFIDENCE {
        return None;
    }
    let samples = best as i64 - reach as i64;
    Some(Delay {
        samples,
        fraction: finer(&matches, best),
        gain: gain(sent, heard, samples),
        confidence,
    })
}

/// How far `b` is behind `a`: [`delay`] for two sources that carry the same sound and
/// were recorded together. Negative means `b` comes first.
///
/// Two sources line up when `samples` is 0 and `fraction` is near 0. The gain is `b`'s
/// level against `a`'s. If each source was recorded with the other mixed in, both lags
/// show up and the measurement cannot tell them apart: keep the two in separate buffers.
pub fn line_up(a: &[f32], b: &[f32], max_lag: usize) -> Option<Delay> {
    delay(a, b, max_lag)
}

fn energy(buf: &[f32]) -> Option<f64> {
    let sum: f64 = buf.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (sum.is_finite() && sum > 0.0).then_some(sum)
}

// Σ a[i]·b[i + lag] for the lags from -reach to reach. Both real buffers go through one
// transform, as the real and the imaginary part, and are parted again after it.
fn correlation(a: &[f32], a_scale: f64, b: &[f32], b_scale: f64, reach: usize) -> Vec<f64> {
    // Long enough that no lag within reach wraps round onto another.
    let n = (a.len().max(b.len()) + reach + 1).next_power_of_two();
    let mut both = vec![Complex::default(); n];
    for (z, &x) in both.iter_mut().zip(a) {
        z.re = f64::from(x) * a_scale;
    }
    for (z, &x) in both.iter_mut().zip(b) {
        z.im = f64::from(x) * b_scale;
    }
    let bins = fft::forward(both);
    let product = (0..n)
        .map(|k| {
            let (z, mirror) = (bins[k], bins[(n - k) % n].conj());
            let of_a = (z + mirror).scale(0.5);
            let of_b = (z - mirror) * Complex::new(0.0, -0.5);
            of_a.conj() * of_b
        })
        .collect();
    let lags = fft::inverse(product);
    (0..=2 * reach)
        .map(|i| lags[(n + i - reach) % n].re)
        .collect()
}

// Where the correlation is highest within a sample of `best`, by narrowing in on it.
fn finer(matches: &[f64], best: usize) -> f64 {
    let sign = matches[best].signum();
    let near = &matches[best - REACH..=best + REACH];
    let height = |x: f64| -> f64 {
        near.iter()
            .enumerate()
            .map(|(i, m)| {
                let away = x - (i as f64 - REACH as f64);
                let shape = Window::BlackmanHarris4.around(away / (REACH + 1) as f64);
                sign * m * sinc(away) * shape
            })
            .sum()
    };
    let (mut low, mut high) = (-1.0, 1.0);
    for _ in 0..50 {
        let third = (high - low) / 3.0;
        if height(low + third) < height(high - third) {
            low += third;
        } else {
            high -= third;
        }
    }
    (low + high) / 2.0
}

fn gain(sent: &[f32], heard: &[f32], lag: i64) -> f64 {
    let skip = lag.unsigned_abs() as usize;
    let (s, h) = if lag >= 0 {
        (sent, heard.get(skip..).unwrap_or(&[]))
    } else {
        (sent.get(skip..).unwrap_or(&[]), heard)
    };
    let (mut product, mut square) = (0.0, 0.0);
    for (&x, &y) in s.iter().zip(h) {
        product += f64::from(x) * f64::from(y);
        square += f64::from(x) * f64::from(x);
    }
    if square > 0.0 { product / square } else { 0.0 }
}

/// The first sample whose height, without its sign, is above `threshold`. `None` if there
/// is none.
///
/// A path that filters starts to sound a little before the middle of a click, so this may
/// come before the delay that [`delay`] gives.
pub fn first_sound(buf: &[f32], threshold: f32) -> Option<usize> {
    buf.iter().position(|x| x.abs() > threshold)
}

/// Samples above the threshold that are at most this far apart belong to one click.
pub const ONE_CLICK: usize = 32;

/// Where the clicks are: for every stretch of samples above `threshold` that has no gap
/// longer than [`ONE_CLICK`], the position of its highest sample (the first of them, if
/// several are equal).
///
/// So the ringing a filter puts round a click does not count as more clicks, but clicks
/// closer together than that count as one.
pub fn click_positions(buf: &[f32], threshold: f32) -> Vec<usize> {
    let mut found: Vec<usize> = Vec::new();
    let mut last_above = 0;
    for (i, x) in buf.iter().enumerate() {
        if x.abs() <= threshold || x.is_nan() {
            continue;
        }
        match found.last_mut() {
            Some(top) if i - last_above <= ONE_CLICK => {
                if x.abs() > buf[*top].abs() {
                    *top = i;
                }
            }
            _ => found.push(i),
        }
        last_above = i;
    }
    found
}

/// The delay of each of several clicks: how a delay moves over time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClickDelays {
    /// One figure for each click sent, in whole samples. `None` for a click not heard.
    pub delays: Vec<Option<i64>>,
    /// The smallest of them. `None` if no click was heard.
    pub min: Option<i64>,
    /// The largest of them. `None` if no click was heard.
    pub max: Option<i64>,
    /// Their mean. `None` if no click was heard.
    pub mean: Option<f64>,
}

/// Follows a delay from click to click. `sent_positions` says where the clicks were sent,
/// `heard` is what came out at the same rate, and `lags` is the range of delays that can
/// be: the end is not included, and a negative start allows for clicks that come early.
///
/// For each click sent, the highest sample above `threshold` within `lags` after it is
/// taken as its arrival. The clicks must therefore be further apart than `lags` is long,
/// or one may be taken for another. Whole samples only.
pub fn delays_of_clicks(
    sent_positions: &[usize],
    heard: &[f32],
    lags: Range<i64>,
    threshold: f32,
) -> ClickDelays {
    let end = heard.len() as i64;
    let delays: Vec<Option<i64>> = sent_positions
        .iter()
        .map(|&sent| {
            let sent = sent as i64;
            let from = sent.saturating_add(lags.start).clamp(0, end);
            let to = sent.saturating_add(lags.end).clamp(from, end);
            let mut top: Option<(i64, f32)> = None;
            for (at, x) in (from..to).zip(&heard[from as usize..to as usize]) {
                if x.abs() > top.map_or(threshold, |(_, height)| height) {
                    top = Some((at, x.abs()));
                }
            }
            top.map(|(at, _)| at - sent)
        })
        .collect();
    let heard: Vec<i64> = delays.iter().flatten().copied().collect();
    let sum: f64 = heard.iter().map(|&d| d as f64).sum();
    ClickDelays {
        min: heard.iter().min().copied(),
        max: heard.iter().max().copied(),
        mean: (!heard.is_empty()).then(|| sum / heard.len() as f64),
        delays,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;
    use crate::signal::{
        ClickTrain, click, clicks, fine_click, marker, noise, sample_steady, silence, tone,
    };

    // `sound` after `lag` samples of silence, `gain` times as high, cut to `n` samples.
    fn late(sound: &[f32], lag: usize, gain: f32, n: usize) -> Vec<f32> {
        let mut out = silence(lag);
        out.extend(sound.iter().map(|x| x * gain));
        out.resize(n, 0.0);
        out
    }

    #[test]
    fn a_click_a_marker_and_noise_are_found_to_the_sample() {
        let n = 20_000;
        let sounds = [
            click(n, 100),
            late(&marker(1, 0.5, 512), 50, 1.0, n),
            noise(&mut Rng::new(2), 0.5, n),
        ];
        for sent in &sounds {
            for (lag, gain) in [(0, 1.0), (1, 0.5), (777, -0.25), (4_000, 0.001)] {
                let heard = late(sent, lag, gain, n);
                let d = delay(sent, &heard, 4_800).unwrap();
                assert_eq!(d.samples, lag as i64);
                assert!(d.fraction.abs() < 0.001, "{d:?}");
                assert!((d.gain / f64::from(gain) - 1.0).abs() < 1e-5, "{d:?}");
                assert!(d.confidence > 3.0, "{d:?}");

                // The other way round it is early by as much.
                let early = delay(&heard, sent, 4_800).unwrap();
                assert_eq!(early.samples, -(lag as i64));
            }
        }
    }

    #[test]
    fn other_sound_mixed_in_does_not_move_it() {
        let n = 48_000;
        let sent = noise(&mut Rng::new(3), 0.25, n);
        let hum = tone(48_000.0, 100.0, 0.25, n);
        let hiss = noise(&mut Rng::new(4), 0.25, n);
        let heard: Vec<f32> = late(&sent, 1_234, 0.5, n)
            .iter()
            .zip(hum.iter().zip(&hiss))
            .map(|(a, (b, c))| a + b + c)
            .collect();
        let d = delay(&sent, &heard, 9_600).unwrap();
        assert_eq!(d.samples, 1_234);
        assert!(d.fraction.abs() < 0.05, "{d:?}");
        assert!((d.gain - 0.5).abs() < 0.05, "{d:?}");
    }

    #[test]
    fn a_delay_between_two_samples_is_read_finely() {
        for part in [-0.4, 0.0, 0.1, 0.25, 0.49] {
            let sent = fine_click(48_000.0, 4_000, 500.0, 20_000.0);
            let heard = fine_click(48_000.0, 4_000, 800.0 + part, 20_000.0);
            let d = delay(&sent, &heard, 1_000).unwrap();
            assert_eq!(d.samples, 300);
            assert!((d.fraction - part).abs() < 0.001, "{part}: {d:?}");
            assert!((d.exact() - 300.0 - part).abs() < 0.001);
        }
    }

    #[test]
    fn one_sound_taken_at_two_rates_shows_the_delay_at_the_second() {
        // What a converter should give is the same sound sampled at its output rate.
        let train = ClickTrain::new(vec![0.05, 0.13, 0.17], 18_000.0, 0.5);
        let wanted = sample_steady(&train, 48_000.0, 12_000);
        let shifted: Vec<f64> = train.times().iter().map(|t| t + 0.001).collect();
        let heard = sample_steady(&ClickTrain::new(shifted, 18_000.0, 0.5), 48_000.0, 12_000);
        let d = delay(&wanted, &heard, 480).unwrap();
        assert_eq!(d.samples, 48);
        assert!(d.fraction.abs() < 0.001, "{d:?}");
    }

    #[test]
    fn short_buffers_of_different_lengths_work() {
        let d = delay(&click(10, 2), &click(12, 9), 11).unwrap();
        assert_eq!((d.samples, d.gain), (7, 1.0));
        let d = delay(&[1.0], &[0.5], 0).unwrap();
        assert_eq!((d.samples, d.gain), (0, 0.5));
        assert_eq!(d.confidence, MOST_CONFIDENCE);
        let d = delay(&click(10, 9), &click(4, 0), usize::MAX).unwrap();
        assert_eq!(d.samples, -9);
    }

    #[test]
    fn no_clear_match_gives_nothing() {
        let n = 20_000;
        let sound = noise(&mut Rng::new(5), 0.5, n);
        assert_eq!(delay(&[], &sound, 100), None);
        assert_eq!(delay(&sound, &[], 100), None);
        assert_eq!(delay(&silence(n), &sound, 100), None);
        assert_eq!(delay(&sound, &silence(n), 100), None);
        let other = noise(&mut Rng::new(6), 0.5, n);
        assert_eq!(delay(&sound, &other, 4_800), None);
        let steady = tone(48_000.0, 1_000.0, 0.5, n);
        assert_eq!(delay(&steady, &steady, 4_800), None);
        // Later than it was told to look.
        assert_eq!(delay(&click(n, 0), &click(n, 500), 499), None);
        assert_eq!(delay(&sound, &late(&sound, 500, 1.0, n), 400), None);
        let mut broken = sound.clone();
        broken[7] = f32::NAN;
        assert_eq!(delay(&sound, &broken, 100), None);
    }

    #[test]
    fn two_sources_that_line_up_read_nought() {
        let a = noise(&mut Rng::new(7), 0.5, 9_600);
        let same = line_up(&a, &a, 480).unwrap();
        assert_eq!(same.samples, 0);
        assert!(same.fraction.abs() < 1e-5 && (same.gain - 1.0).abs() < 1e-9);
        let behind = line_up(&a, &late(&a, 1, 1.0, 9_600), 480).unwrap();
        assert_eq!(behind.samples, 1);
    }

    #[test]
    fn the_first_sound_and_the_clicks_are_found() {
        let c = clicks(1_000, 300, 50);
        assert_eq!(first_sound(&c, 0.5), Some(50));
        assert_eq!(first_sound(&c, 1.0), None);
        assert_eq!(first_sound(&[], 0.0), None);
        assert_eq!(click_positions(&c, 0.5), [50, 350, 650, 950]);
        assert!(click_positions(&[], 0.5).is_empty());
        // The ringing of a soft click is part of it.
        let soft = fine_click(48_000.0, 1_000, 400.0, 10_000.0);
        assert_eq!(click_positions(&soft, 0.01), [400]);
    }

    #[test]
    fn a_delay_that_steps_is_followed_from_click_to_click() {
        let sent = [100, 1_100, 2_100, 3_100, 4_100];
        let mut heard = silence(4_200);
        for (at, lag) in [(100, 48), (1_100, 48), (3_100, 60), (4_100, -3)] {
            heard[(at + lag) as usize] = 0.5;
        }
        let d = delays_of_clicks(&sent, &heard, -10..480, 0.1);
        assert_eq!(d.delays, [Some(48), Some(48), None, Some(60), Some(-3)]);
        assert_eq!((d.min, d.max), (Some(-3), Some(60)));
        assert!((d.mean.unwrap() - 38.25).abs() < 1e-9);

        let none = delays_of_clicks(&[5, 9_999], &silence(100), 0..50, 0.1);
        assert_eq!(none.delays, [None, None]);
        assert_eq!((none.min, none.max, none.mean), (None, None, None));
        assert_eq!(
            delays_of_clicks(&[], &heard, 0..50, 0.1),
            ClickDelays::default()
        );
    }
}
