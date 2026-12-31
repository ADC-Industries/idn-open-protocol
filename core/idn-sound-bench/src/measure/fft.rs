//! The Fourier transform and the windows that go before it.

use std::f64::consts::{PI, TAU};
use std::ops::{Add, Mul, Sub};

/// A complex number.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Complex {
    /// The real part.
    pub re: f64,
    /// The imaginary part.
    pub im: f64,
}

impl Complex {
    /// The number `re + i·im`.
    pub fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    /// The number of length 1 at the angle `angle` (radians).
    pub fn turn(angle: f64) -> Self {
        let (im, re) = angle.sin_cos();
        Self { re, im }
    }

    /// The same number with its imaginary part negated.
    pub fn conj(self) -> Self {
        Self::new(self.re, -self.im)
    }

    /// The number times the real factor `by`.
    pub fn scale(self, by: f64) -> Self {
        Self::new(self.re * by, self.im * by)
    }

    /// The square of its length.
    pub fn power(self) -> f64 {
        self.re * self.re + self.im * self.im
    }

    /// Its length.
    pub fn length(self) -> f64 {
        self.re.hypot(self.im)
    }

    /// Its angle in radians, from -π to π.
    pub fn angle(self) -> f64 {
        self.im.atan2(self.re)
    }
}

impl Add for Complex {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self::new(self.re + other.re, self.im + other.im)
    }
}

impl Sub for Complex {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self::new(self.re - other.re, self.im - other.im)
    }
}

impl Mul for Complex {
    type Output = Self;

    fn mul(self, other: Self) -> Self {
        Self::new(
            self.re * other.re - self.im * other.im,
            self.re * other.im + self.im * other.re,
        )
    }
}

/// The forward transform: `X[k] = Σ x[i]·e^(-2πi·i·k/n)`, not scaled.
///
/// The input is first filled up with zeros to the next power of two; the result has that
/// length. An empty input gives an empty result.
pub fn forward(data: Vec<Complex>) -> Vec<Complex> {
    transform(data, -1.0)
}

/// The inverse transform, scaled by `1/n`, so that it undoes [`forward`]. It fills up
/// with zeros in the same way.
pub fn inverse(data: Vec<Complex>) -> Vec<Complex> {
    let mut data = transform(data, 1.0);
    let by = 1.0 / data.len().max(1) as f64;
    for x in &mut data {
        *x = x.scale(by);
    }
    data
}

/// The forward transform of real input: the bins from 0 up to and including half the
/// rate, `n/2 + 1` of them, where `n` is the input's length filled up to a power of two.
/// The other bins would only mirror these. An empty input gives an empty result.
pub fn forward_real(data: &[f64]) -> Vec<Complex> {
    let mut bins = forward(data.iter().map(|&x| Complex::new(x, 0.0)).collect());
    bins.truncate(bins.len() / 2 + 1);
    bins
}

// Radix two, in place, after sorting the input by its reversed index bits. Each factor
// comes from its own sine and cosine, not from a product of others, so no error grows.
fn transform(mut data: Vec<Complex>, sign: f64) -> Vec<Complex> {
    if data.len() < 2 {
        return data;
    }
    let n = data.len().next_power_of_two();
    data.resize(n, Complex::default());
    let shift = usize::BITS - n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> shift;
        if i < j {
            data.swap(i, j);
        }
    }
    let factors: Vec<Complex> = (0..n / 2)
        .map(|k| Complex::turn(sign * TAU * k as f64 / n as f64))
        .collect();
    let mut half = 1;
    while half < n {
        let stride = n / (2 * half);
        for block in data.chunks_exact_mut(2 * half) {
            let (low, high) = block.split_at_mut(half);
            let factors = factors.iter().step_by(stride);
            for ((a, b), w) in low.iter_mut().zip(high).zip(factors) {
                let turned = *b * *w;
                *b = *a - turned;
                *a = *a + turned;
            }
        }
        half *= 2;
    }
    data
}

/// The shape a buffer is multiplied by before its transform, so that a tone does not
/// smear over the whole spectrum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// No shape at all. Only for sounds that fit the buffer in whole cycles.
    Rectangle,
    /// Hann: narrow peaks, smear falling quickly from -31 dB.
    Hann,
    /// Blackman-Harris with four terms: smear below -92 dB.
    BlackmanHarris4,
    /// Blackman-Harris with seven terms: smear below -165 dB, for the finest readings.
    BlackmanHarris7,
    /// Flat top: wide peaks whose height is right within 0.01 dB wherever the tone sits
    /// between two bins. Smear below -88 dB.
    FlatTop,
}

impl Window {
    // The window is a sum of cosines; these are their heights.
    fn terms(self) -> &'static [f64] {
        match self {
            Self::Rectangle => &[1.0],
            Self::Hann => &[0.5, 0.5],
            Self::BlackmanHarris4 => &[0.35875, 0.48829, 0.14128, 0.01168],
            Self::BlackmanHarris7 => &[
                0.271_051_400_693_42,
                0.433_297_939_234_48,
                0.218_122_999_543_11,
                0.065_925_446_388_03,
                0.010_811_742_098_37,
                0.000_776_584_825_22,
                0.000_013_887_217_35,
            ],
            Self::FlatTop => &[
                0.215_578_95,
                0.416_631_58,
                0.277_263_158,
                0.083_578_947,
                0.006_947_368,
            ],
        }
    }

    /// The window's height at `place`, where 0 is its middle and -1 and 1 are its ends.
    /// Outside its ends it is 0.
    pub fn around(self, place: f64) -> f64 {
        if place.abs() > 1.0 {
            return 0.0;
        }
        let terms = self.terms().iter().enumerate();
        terms.map(|(k, a)| a * (PI * k as f64 * place).cos()).sum()
    }

    /// The window as `n` factors, for a transform of `n` samples. (The factor that would
    /// follow the last equals the first, as a transform wants it.)
    pub fn values(self, n: usize) -> Vec<f64> {
        (0..n)
            .map(|i| self.around(2.0 * i as f64 / n as f64 - 1.0))
            .collect()
    }

    /// The coherent gain: the mean of the window. A tone's bin reads this much of its
    /// true height.
    pub fn gain(self) -> f64 {
        self.terms()[0]
    }

    /// The noise bandwidth in bins: how many bins' worth of white noise one bin takes in.
    pub fn noise_bandwidth(self) -> f64 {
        let terms = self.terms();
        let sides: f64 = terms[1..].iter().map(|a| a * a / 2.0).sum();
        1.0 + sides / (terms[0] * terms[0])
    }

    /// Half the width of a tone's peak: the bins from its middle to its first zero.
    pub fn half_width(self) -> usize {
        self.terms().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;

    fn random(n: usize) -> Vec<Complex> {
        let mut rng = Rng::new(11);
        (0..n)
            .map(|_| Complex::new(rng.normal(), rng.normal()))
            .collect()
    }

    fn direct(x: &[Complex]) -> Vec<Complex> {
        let n = x.len();
        (0..n)
            .map(|k| {
                x.iter()
                    .enumerate()
                    .fold(Complex::default(), |sum, (i, &v)| {
                        sum + v * Complex::turn(-TAU * (i * k % n) as f64 / n as f64)
                    })
            })
            .collect()
    }

    #[test]
    fn it_equals_the_transform_done_the_long_way() {
        for n in [1, 2, 4, 8, 64, 128] {
            let x = random(n);
            let fast = forward(x.clone());
            assert_eq!(fast.len(), n);
            for (a, b) in fast.iter().zip(direct(&x)) {
                assert!((*a - b).length() < 1e-11, "{n}: {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn the_inverse_gives_the_input_back() {
        let x = random(1024);
        for (a, b) in inverse(forward(x.clone())).iter().zip(&x) {
            assert!((*a - *b).length() < 1e-13);
        }
    }

    #[test]
    fn a_length_between_powers_of_two_is_filled_up_with_zeros() {
        let x = random(5);
        let mut filled = x.clone();
        filled.resize(8, Complex::default());
        assert_eq!(forward(x), forward(filled));
        assert!(forward(Vec::new()).is_empty());
        assert!(inverse(Vec::new()).is_empty());
        assert!(forward_real(&[]).is_empty());
        assert_eq!(forward_real(&[3.0]), [Complex::new(3.0, 0.0)]);
    }

    #[test]
    fn a_tone_on_a_bin_lands_in_that_bin_only() {
        let n = 256;
        let x: Vec<f64> = (0..n)
            .map(|i| (TAU * 9.0 * i as f64 / n as f64).cos())
            .collect();
        let bins = forward_real(&x);
        assert_eq!(bins.len(), 129);
        for (k, b) in bins.iter().enumerate() {
            let expected = if k == 9 { 128.0 } else { 0.0 };
            assert!((b.length() - expected).abs() < 1e-11, "{k}: {b:?}");
        }
        assert!(bins[9].angle().abs() < 1e-12);
    }

    #[test]
    fn each_window_has_the_gain_the_bandwidth_and_the_smear_it_says() {
        for (window, smear_db) in [
            (Window::Rectangle, -13.0),
            (Window::Hann, -31.0),
            (Window::BlackmanHarris4, -91.5),
            (Window::BlackmanHarris7, -165.0),
            (Window::FlatTop, -88.0),
        ] {
            let n = 64;
            let w = window.values(n);
            let sum: f64 = w.iter().sum();
            let squares: f64 = w.iter().map(|x| x * x).sum();
            assert!((sum / n as f64 - window.gain()).abs() < 1e-12);
            let bandwidth = n as f64 * squares / (sum * sum);
            assert!(
                (bandwidth - window.noise_bandwidth()).abs() < 1e-12,
                "{window:?} {bandwidth}"
            );

            // Zeros behind the window show its spectrum between the bins.
            let fine = 32;
            let mut long = w;
            long.resize(n * fine, 0.0);
            let bins = forward_real(&long);
            let side = bins[window.half_width() * fine..]
                .iter()
                .map(|b| b.length())
                .fold(0.0, f64::max);
            let db = 20.0 * (side / sum).log10();
            assert!(db < smear_db, "{window:?} {db}");
        }
        assert!(Window::Hann.values(0).is_empty());
    }
}
