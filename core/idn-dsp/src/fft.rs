//! A small complex FFT (radix 2, decimation in time) for the short frames of
//! [`crate::low_delay`]: its tables made once, nothing allocated when it runs.

/// The tables for one power-of-two length.
#[derive(Clone)]
pub(crate) struct Fft {
    /// cos and sin of 2πk/n, for k below n/2.
    cos: Vec<f32>,
    sin: Vec<f32>,
    /// Where each sample goes before the first pass (its number's bits reversed).
    place: Vec<usize>,
}

impl Fft {
    /// For `n` points, a power of two (another is taken as the next one up).
    pub(crate) fn new(n: usize) -> Fft {
        let n = n.next_power_of_two().max(2);
        let turn = |k: usize| std::f64::consts::TAU * k as f64 / n as f64;
        let bits = n.trailing_zeros();
        Fft {
            cos: (0..n / 2).map(|k| turn(k).cos() as f32).collect(),
            sin: (0..n / 2).map(|k| turn(k).sin() as f32).collect(),
            place: (0..n)
                .map(|k| k.reverse_bits() >> (usize::BITS - bits))
                .collect(),
        }
    }

    /// The points it takes.
    pub(crate) fn len(&self) -> usize {
        self.place.len()
    }

    /// The transform of `re + i·im` in place, not scaled. With the two swapped it is the
    /// inverse (times the length). Both hold [`Fft::len`] points.
    pub(crate) fn run(&self, re: &mut [f32], im: &mut [f32]) {
        self.place(re, im);
        let mut half = 1;
        while half < self.len() {
            half = self.pass(re, im, half);
        }
    }

    /// [`Fft::run`]'s first step alone: each point put where the passes want it. For a long
    /// transform done a piece at a time: this, then [`Fft::pass`] from 1 until it gives
    /// [`Fft::len`].
    pub(crate) fn place(&self, re: &mut [f32], im: &mut [f32]) {
        let n = self.len();
        let (re, im) = (&mut re[..n], &mut im[..n]);
        for (k, &to) in self.place.iter().enumerate() {
            if k < to {
                re.swap(k, to);
                im.swap(k, to);
            }
        }
    }

    /// One pass of [`Fft::run`], which joins halves of `half` points: the next pass's `half`
    /// (the length once all are done).
    #[allow(clippy::needless_range_loop)] // six lists at once
    pub(crate) fn pass(&self, re: &mut [f32], im: &mut [f32], half: usize) -> usize {
        let n = self.len();
        let (re, im) = (&mut re[..n], &mut im[..n]);
        let stride = n / (2 * half);
        for (re, im) in re
            .chunks_exact_mut(2 * half)
            .zip(im.chunks_exact_mut(2 * half))
        {
            let (re_a, re_b) = re.split_at_mut(half);
            let (im_a, im_b) = im.split_at_mut(half);
            for k in 0..half {
                let (c, s) = (self.cos[k * stride], self.sin[k * stride]);
                // The second half's point turned by −2πk/(2·half).
                let r = re_b[k] * c + im_b[k] * s;
                let i = im_b[k] * c - re_b[k] * s;
                (re_b[k], im_b[k]) = (re_a[k] - r, im_a[k] - i);
                (re_a[k], im_a[k]) = (re_a[k] + r, im_a[k] + i);
            }
        }
        2 * half
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against the sum it stands for, on a signal with every bin in it.
    #[test]
    fn it_is_the_discrete_fourier_transform() {
        let n = 32;
        let x: Vec<f32> = (0..n).map(|k| ((k * k) as f32 * 0.37).sin()).collect();
        let (mut re, mut im) = (x.clone(), vec![0.0f32; n]);
        Fft::new(n).run(&mut re, &mut im);
        for k in 0..n {
            let (mut a, mut b) = (0.0f64, 0.0f64);
            for (t, &v) in x.iter().enumerate() {
                let w = std::f64::consts::TAU * (k * t) as f64 / n as f64;
                a += f64::from(v) * w.cos();
                b -= f64::from(v) * w.sin();
            }
            assert!((f64::from(re[k]) - a).abs() < 1e-4, "bin {k}");
            assert!((f64::from(im[k]) - b).abs() < 1e-4, "bin {k}");
        }
    }

    /// There and back (the two parts swapped) gives the signal, times the length.
    #[test]
    fn swapped_it_is_the_inverse() {
        for n in [2usize, 256, 512] {
            let f = Fft::new(n);
            assert_eq!(f.len(), n);
            let x: Vec<f32> = (0..n).map(|k| (k as f32 * 1.7).sin()).collect();
            let (mut re, mut im) = (x.clone(), vec![0.0f32; n]);
            f.run(&mut re, &mut im);
            f.run(&mut im, &mut re);
            for (a, b) in re.iter().zip(&x) {
                assert!((a / n as f32 - b).abs() < 1e-5, "{n} points");
            }
        }
    }
}
