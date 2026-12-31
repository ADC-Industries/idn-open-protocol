//! Steps, clicks, gaps and fades.

use super::fft::Complex;
use std::f64::consts::PI;
use std::ops::Range;

/// A jump from one sample to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Step {
    /// The position of the later of the two samples.
    pub at: usize,
    /// How far apart the two are, without a sign.
    pub size: f64,
}

/// The largest difference between two neighbouring samples (the first, if several are
/// equal). `None` for fewer than two samples.
///
/// Sound itself has steps: compare the figure with the largest one the sound may have,
/// for a tone [`tone_step`].
pub fn largest_step(buf: &[f32]) -> Option<Step> {
    let mut largest: Option<Step> = None;
    for (i, pair) in buf.windows(2).enumerate() {
        let size = (f64::from(pair[1]) - f64::from(pair[0])).abs();
        if largest.is_none_or(|l| size > l.size) {
            largest = Some(Step { at: i + 1, size });
        }
    }
    largest
}

/// The largest difference two neighbouring samples of an undisturbed tone can have.
///
/// While the tone fades in or out in a straight line over `n` samples, `amplitude / n`
/// comes on top at most.
pub fn tone_step(rate: f64, hz: f64, amplitude: f64) -> f64 {
    2.0 * amplitude * (PI * hz / rate).sin().abs()
}

/// A place where a steady tone does not go on as it should.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fault {
    /// The first sample that is off, or, for a disturbance of several samples, the one
    /// that is furthest off.
    pub at: usize,
    /// How large the fault is, as a linear height. For a click: how far the sample is
    /// from where the tone puts it. For a jump: the height of the difference between the
    /// tone before it and the tone after it, whatever the moment within the cycle.
    pub size: f64,
}

// A fault must be this many times as large as what the fits beside it leave over. A fade
// leaves something over too, and never came near this in trials; a true jump leaves
// nothing.
const CLEAR: f64 = 12.0;

// How often the sliding sums are taken afresh, so that rounding errors cannot pile up.
const REFRESH: usize = 4096;

/// Finds clicks, gaps, dropped or repeated samples and sudden jumps of level or phase in
/// a tone of the known frequency `hz`. Gives them in order.
///
/// For each position the tone is fitted by least squares to the half `window` before it
/// and, apart from that, to the half `window` after it. Each fit has a height, a phase,
/// and a steady change of both. Where the two fits do not meet, there is a jump. Samples
/// that follow neither fit, with a clean tone on both sides, are a click or a gap. A
/// fault counts if it is larger than `threshold` (linear) and stands clear of what the
/// fits leave over.
///
/// What this means in use:
///
/// - A fade, straight or rounded, that takes `window` samples or longer is no fault, nor
///   is a crossfade between two phases of the tone. A faster one may count as one.
/// - Half a window is at least one cycle and at least 8 samples, whatever `window` says.
///   For a low tone, a fade must then take two cycles or more to pass.
/// - The place of a jump is right within 3 samples on a clean tone; noise makes it less
///   sure. The place of a click is exact.
/// - A dropped or repeated sample has the size `2·height·sin(π·hz/rate)`. A tone with
///   whole cycles in the dropped piece shows nothing at all.
/// - Steady noise hides faults that are less than about 25 times its root mean square.
///   So does a tone whose frequency is off by much more than 100 parts in a million.
/// - A gap or burst is found if it is shorter than half a window. A longer stretch of
///   silence or of another level shows as a jump at each end. A longer stretch of other
///   sound may not show: see [`tone_remainder`] and [`silences`] for these.
/// - Faults less than a cycle apart are given as one, with the largest size. Of two
///   jumps within a quarter window, the smaller may be missed.
/// - A sample that is infinite or not a number is a fault of infinite size.
/// - The first and the last half window are not checked, except for such samples.
///
/// Empty if the buffer is shorter than two halves of the window, or if `hz` is not above
/// 0 and below half the rate.
pub fn tone_faults(buf: &[f32], rate: f64, hz: f64, window: usize, threshold: f64) -> Vec<Fault> {
    let Some((turn, cycle)) = pace(rate, hz) else {
        return Vec::new();
    };
    let side = (window / 2).max(cycle).max(8);
    let n = buf.len();
    if n / 2 < side {
        return Vec::new();
    }
    let forth: Vec<f64> = buf
        .iter()
        .map(|&x| if x.is_finite() { f64::from(x) } else { 0.0 })
        .collect();
    let back: Vec<f64> = forth.iter().rev().copied().collect();
    let (Some(before), Some(after)) = (fits(&forth, turn, side), fits(&back, turn, side)) else {
        return Vec::new();
    };
    let both = Sides {
        buf: &forth,
        turn,
        side,
        before,
        after,
    };
    let mut faults = both.jumps(threshold);
    faults.extend(both.breaks(threshold));
    let broken = buf.iter().enumerate().filter(|(_, x)| !x.is_finite());
    faults.extend(broken.map(|(at, _)| Fault {
        at,
        size: f64::INFINITY,
    }));
    faults.sort_by_key(|f| f.at);
    merge(faults, cycle)
}

// The angle the tone turns by each sample, and the length of a cycle in samples.
fn pace(rate: f64, hz: f64) -> Option<(f64, usize)> {
    let sound = rate.is_finite() && hz > 0.0 && hz < rate / 2.0;
    sound.then(|| (2.0 * PI * hz / rate, (rate / hz).ceil() as usize))
}

fn merge(faults: Vec<Fault>, near: usize) -> Vec<Fault> {
    let mut merged: Vec<Fault> = Vec::new();
    let mut last = 0;
    for fault in faults {
        match merged.last_mut() {
            Some(one) if fault.at - last <= near => {
                if fault.size > one.size {
                    *one = fault;
                }
            }
            _ => merged.push(fault),
        }
        last = fault.at;
    }
    merged
}

// The tone fitted to a stretch, seen from the sample just after the stretch: k samples
// back it is (at.re + slope.re·k/len)·cos(turn·k) + (at.im + slope.im·k/len)·sin(turn·k).
#[derive(Clone, Copy)]
struct Fit {
    at: Complex,
    slope: Complex,
    // The root mean square of what the fit leaves over.
    rest: f64,
}

struct Sides<'a> {
    buf: &'a [f64],
    turn: f64,
    side: usize,
    // Entry j is fitted to the samples from j up to j + side.
    before: Vec<Fit>,
    // The same for the buffer back to front.
    after: Vec<Fit>,
}

impl Sides<'_> {
    // The fit to the samples that end just before `i`.
    fn before(&self, i: usize) -> Fit {
        self.before[i - self.side]
    }

    // The fit to the samples that start at `i`. It is seen from `i - 1`, and counts
    // forward from there.
    fn after(&self, i: usize) -> Fit {
        self.after[self.buf.len() - i - self.side]
    }

    // The value of a fit `k` samples into its stretch; negative k is outside it.
    fn value(&self, fit: Fit, k: f64) -> f64 {
        let to = Complex::turn(self.turn * k);
        let along = fit.at + fit.slope.scale(k / self.side as f64);
        along.re * to.re + along.im * to.im
    }

    // Places where the tone before and the tone after are both clean but do not meet.
    fn jumps(&self, threshold: f64) -> Vec<Fault> {
        let first = self.side;
        let places = first..self.buf.len() - self.side + 1;
        // For each place, the distance between the two tones and what the fits leave.
        let gaps: Vec<(f64, f64)> = places
            .map(|b| {
                let (l, r) = (self.before(b), self.after(b));
                // Turn both into the tone's height and phase at the sample b.
                let start = r.at + r.slope.scale(1.0 / self.side as f64);
                let after = start.conj() * Complex::turn(self.turn);
                ((l.at - after).length(), l.rest + r.rest)
            })
            .collect();
        let reach = self.side / 2;
        let mut found = Vec::new();
        for (j, &(size, rest)) in gaps.iter().enumerate() {
            if size <= threshold || size <= CLEAR * rest {
                continue;
            }
            let from = j.saturating_sub(reach);
            let around = &gaps[from..gaps.len().min(j + reach + 1)];
            // A fade gives its largest distance where the fits are poor. So only the
            // largest one near by counts.
            if around.iter().any(|&(other, _)| other > size) {
                continue;
            }
            // The distance hardly changes near its top. The fits do: only at the jump
            // itself does neither of them hold a sample from the other side.
            let cleanest = around
                .iter()
                .enumerate()
                .filter(|(_, (other, _))| *other >= 0.8 * size)
                .min_by(|(_, (_, a)), (_, (_, b))| a.total_cmp(b));
            if let Some((offset, _)) = cleanest {
                let at = first + from + offset;
                found.push(Fault { at, size });
            }
        }
        found
    }

    // Short stretches that follow neither the tone before nor the tone after.
    fn breaks(&self, threshold: f64) -> Vec<Fault> {
        let end = self.buf.len() - self.side;
        let mut found = Vec::new();
        for i in self.side..end {
            let l = self.before(i);
            let off = (self.buf[i] - l.at.re).abs();
            if off <= threshold || off <= CLEAR * l.rest {
                continue;
            }
            // The tone before is clean and stops here. Look for where it goes on.
            for len in 1..=self.side.min(end - i) {
                let r = self.after(i + len);
                if off <= CLEAR * r.rest {
                    continue;
                }
                let mut worst = Fault { at: i, size: 0.0 };
                for k in 0..len {
                    let x = self.buf[i + k];
                    let from_before = (x - self.value(l, -(k as f64))).abs();
                    let from_after = (x - self.value(r, -((len - 1 - k) as f64))).abs();
                    let size = from_before.min(from_after);
                    if size > worst.size {
                        worst = Fault { at: i + k, size };
                    }
                }
                // The further a fit is carried beyond its stretch, the less it is worth.
                let far = 1.0 + 2.0 * len as f64 / self.side as f64;
                let least = CLEAR * far * far * (l.rest + r.rest);
                if worst.size > threshold && worst.size > least {
                    found.push(worst);
                    break;
                }
                if least <= threshold {
                    // Both sides are clean: this was the answer, and it is no.
                    break;
                }
            }
        }
        found
    }
}

// The fits to every stretch of `len` samples. `None` if the tone is too close to 0 or to
// half the rate to be told from a constant.
fn fits(buf: &[f64], turn: f64, len: usize) -> Option<Vec<Fit>> {
    let scale = 1.0 / len as f64;
    let mut squares = [[0.0; 4]; 4];
    for k in 1..=len {
        let (to, along) = (Complex::turn(turn * k as f64), k as f64 * scale);
        let shapes = [to.re, to.im, along * to.re, along * to.im];
        for (row, a) in squares.iter_mut().zip(shapes) {
            for (cell, b) in row.iter_mut().zip(shapes) {
                *cell += a * b;
            }
        }
    }
    let solve = invert(squares)?;
    let mut out = Vec::with_capacity((buf.len() + 1).saturating_sub(len));
    sliding(buf, turn, len, |sums| {
        let given = [
            sums.plain.re,
            sums.plain.im,
            sums.along.re * scale,
            sums.along.im * scale,
        ];
        let found = solve.map(|row| dot(&row, &given));
        let rest = (sums.energy - dot(&found, &given)).max(0.0);
        out.push(Fit {
            at: Complex::new(found[0], found[1]),
            slope: Complex::new(found[2], found[3]),
            rest: (rest * scale).sqrt(),
        });
    });
    Some(out)
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

// The inverse of a small matrix, by elimination. `None` if it has none worth using.
fn invert<const N: usize>(mut m: [[f64; N]; N]) -> Option<[[f64; N]; N]> {
    let mut out = [[0.0; N]; N];
    for (i, row) in out.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    let largest = m.iter().flatten().fold(0.0, |a: f64, x| a.max(x.abs()));
    for col in 0..N {
        let pivot = (col..N).max_by(|&a, &b| m[a][col].abs().total_cmp(&m[b][col].abs()))?;
        if m[pivot][col].abs() <= 1e-9 * largest {
            return None;
        }
        m.swap(col, pivot);
        out.swap(col, pivot);
        let by = 1.0 / m[col][col];
        m[col] = m[col].map(|x| x * by);
        out[col] = out[col].map(|x| x * by);
        let (from_m, from_out) = (m[col], out[col]);
        for (i, (row, out_row)) in m.iter_mut().zip(out.iter_mut()).enumerate() {
            if i == col {
                continue;
            }
            let by = row[col];
            for (x, y) in row.iter_mut().zip(from_m) {
                *x -= by * y;
            }
            for (x, y) in out_row.iter_mut().zip(from_out) {
                *x -= by * y;
            }
        }
    }
    Some(out)
}

// Sums over one stretch of samples, where k counts back from the sample after it.
#[derive(Clone, Copy, Default)]
struct Sums {
    // Σ x·e^(i·turn·k)
    plain: Complex,
    // Σ k·x·e^(i·turn·k)
    along: Complex,
    // Σ x²
    energy: f64,
}

// Calls `each` with the sums of every stretch of `len` samples, from the first on. The
// cost does not depend on `len`: each stretch comes from the one before it.
fn sliding(buf: &[f64], turn: f64, len: usize, mut each: impl FnMut(Sums)) {
    if len == 0 || buf.len() < len {
        return;
    }
    let turns: Vec<Complex> = (1..=len).map(|k| Complex::turn(turn * k as f64)).collect();
    let (one, all) = (turns[0], turns[len - 1]);
    let mut sums = Sums::default();
    for start in 0..=buf.len() - len {
        if start % REFRESH == 0 {
            sums = Sums::default();
            let stretch = buf[start..start + len].iter().rev();
            for (i, (&x, to)) in stretch.zip(&turns).enumerate() {
                sums.plain = sums.plain + to.scale(x);
                sums.along = sums.along + to.scale(x * (i + 1) as f64);
                sums.energy += x * x;
            }
        } else {
            let (old, new) = (buf[start - 1], buf[start + len - 1]);
            let new_one = Complex::new(new, 0.0);
            let plain = sums.plain + new_one - all.scale(old);
            let along = sums.along + sums.plain + new_one - all.scale(old * (len + 1) as f64);
            sums.plain = plain * one;
            sums.along = along * one;
            sums.energy += new * new - old * old;
        }
        each(sums);
    }
}

// For every stretch of `len` samples, the tone of a steady height and phase that fits it
// best: k samples back from the sample after the stretch it is re·cos(turn·k) +
// im·sin(turn·k).
fn steady_fits(buf: &[f32], turn: f64, len: usize) -> Option<Vec<Complex>> {
    let mut squares = [[0.0; 2]; 2];
    for k in 1..=len {
        let to = Complex::turn(turn * k as f64);
        squares[0][0] += to.re * to.re;
        squares[0][1] += to.re * to.im;
        squares[1][1] += to.im * to.im;
    }
    squares[1][0] = squares[0][1];
    let solve = invert(squares)?;
    let buf: Vec<f64> = buf.iter().map(|&x| f64::from(x)).collect();
    let mut out = Vec::with_capacity((buf.len() + 1).saturating_sub(len));
    sliding(&buf, turn, len, |sums| {
        let given = [sums.plain.re, sums.plain.im];
        out.push(Complex::new(dot(&solve[0], &given), dot(&solve[1], &given)));
    });
    Some(out)
}

/// What is left of a tone of the known frequency `hz` when the tone is taken out: for
/// each sample, its distance from the sine of steady height and phase that fits the
/// `window` samples round it best, by least squares. It has the length of the buffer.
///
/// Noise, distortion, clicks and other tones stay. So does a part of every change of the
/// tone itself: near a sudden jump up to half its size, and in a fade up to an eighth of
/// the height it changes by within one window. Use [`tone_faults`] to tell a jump from a
/// fade.
///
/// Near the ends the first and the last full window are used. The window is made at least
/// one cycle long. Empty if the buffer is shorter than the window, or if `hz` is not
/// above 0 and below half the rate.
pub fn tone_remainder(buf: &[f32], rate: f64, hz: f64, window: usize) -> Vec<f32> {
    let Some((turn, cycle)) = pace(rate, hz) else {
        return Vec::new();
    };
    let len = window.max(cycle).max(4);
    let n = buf.len();
    if n < len {
        return Vec::new();
    }
    let Some(fits) = steady_fits(buf, turn, len) else {
        return Vec::new();
    };
    buf.iter()
        .enumerate()
        .map(|(i, &x)| {
            let end = (i + len / 2 + 1).clamp(len, n);
            let (fit, to) = (fits[end - len], Complex::turn(turn * (end - i) as f64));
            (f64::from(x) - fit.re * to.re - fit.im * to.im) as f32
        })
        .collect()
}

/// The stretches where every sample is at or below `threshold` without its sign, and that
/// last at least `min_len` samples. In order.
///
/// A loud sound is near 0 for a moment too, twice a cycle: choose `min_len` longer than
/// that. With a `threshold` of 0 only samples that are exactly 0 count.
pub fn silences(buf: &[f32], threshold: f32, min_len: usize) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut start = 0;
    for (i, x) in buf.iter().enumerate() {
        if x.abs() <= threshold {
            continue;
        }
        if i - start >= min_len.max(1) {
            found.push(start..i);
        }
        start = i + 1;
    }
    if buf.len() - start >= min_len.max(1) {
        found.push(start..buf.len());
    }
    found
}

/// The height of a tone at one moment of a fade.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Height {
    /// The middle of the samples it was taken from.
    pub at: usize,
    /// The tone's height there, linear.
    pub height: f64,
}

/// The height of a tone of the known frequency `hz` over time: the shape of its fades.
///
/// One figure for every `hop` samples, each fitted by least squares to `window` samples.
/// While the tone changes, a figure is the mean over its window, so the shape comes out
/// rounded by one window. Take the window much shorter than the fade; it is made at least
/// one cycle long. A steady tone reads right to rounding errors. Other sound near `hz`
/// adds to it.
///
/// Empty if the buffer is shorter than the window, or if `hz` is not above 0 and below
/// half the rate. A `hop` of 0 counts as 1.
pub fn fade_shape(buf: &[f32], rate: f64, hz: f64, window: usize, hop: usize) -> Vec<Height> {
    let Some((turn, cycle)) = pace(rate, hz) else {
        return Vec::new();
    };
    let len = window.max(cycle).max(4);
    let fits = steady_fits(buf, turn, len).unwrap_or_default();
    fits.iter()
        .enumerate()
        .step_by(hop.max(1))
        .map(|(start, fit)| Height {
            at: start + len / 2,
            height: fit.length(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measure::level::{from_db, peak};
    use crate::rng::Rng;
    use crate::signal::{noise, silence, tone, tone_from};

    const RATE: f64 = 48_000.0;
    const WINDOW: usize = 480;
    // -66 dB: half of the smallest click the tests look for.
    const THRESHOLD: f64 = 0.0005;

    fn faults(buf: &[f32], hz: f64) -> Vec<Fault> {
        tone_faults(buf, RATE, hz, WINDOW, THRESHOLD)
    }

    // The tone times a gain that goes from 0 to 1 over `len` samples from 2000 on.
    fn faded(tone: &[f32], len: usize, gain: impl Fn(f64) -> f64) -> Vec<f32> {
        tone.iter()
            .enumerate()
            .map(|(i, &x)| {
                let done = (i as f64 - 2_000.0) / len as f64;
                x * gain(done.clamp(0.0, 1.0)) as f32
            })
            .collect()
    }

    fn rounded(done: f64) -> f64 {
        0.5 - 0.5 * (PI * done).cos()
    }

    fn one_near(found: &[Fault], at: usize, size: f64, what: &str) {
        assert_eq!(found.len(), 1, "{what}: {found:?}");
        assert!(found[0].at.abs_diff(at) <= 3, "{what}: {found:?}");
        assert!(
            (found[0].size / size - 1.0).abs() < 0.1,
            "{what}: {found:?}"
        );
    }

    #[test]
    fn the_largest_step_is_found() {
        let step = largest_step(&[0.0, 0.25, -0.5, -0.25]).unwrap();
        assert_eq!((step.at, step.size), (2, 0.75));
        assert_eq!(largest_step(&[]), None);
        assert_eq!(largest_step(&[1.0]), None);
        assert_eq!(largest_step(&silence(5)).unwrap().size, 0.0);
        let most = tone_step(RATE, 1_000.0, 0.5);
        let step = largest_step(&tone(RATE, 1_000.0, 0.5, 4_800)).unwrap();
        assert!(step.size <= most + 1e-6 && step.size > most * 0.99);
    }

    #[test]
    fn a_clean_tone_has_no_faults() {
        for hz in [100.0, 997.0, 1_000.0, 5_000.0, 15_000.0] {
            assert!(faults(&tone(RATE, hz, 0.5, 10_000), hz).is_empty());
        }
        // Nor has one whose clock is 50 parts in a million off, with a little noise.
        let hiss = noise(&mut Rng::new(1), 1e-5, 10_000);
        let real: Vec<f32> = tone(RATE, 1_000.05, 0.5, 10_000)
            .iter()
            .zip(hiss)
            .map(|(a, b)| a + b)
            .collect();
        assert!(faults(&real, 1_000.0).is_empty());
    }

    #[test]
    fn a_fade_as_long_as_the_window_or_longer_is_no_fault() {
        for hz in [997.0, 1_000.0, 5_000.0] {
            for phase in [0.0, 1.0, 1.6] {
                let t = tone_from(RATE, hz, 0.5, phase, 6_000);
                let other = tone_from(RATE, hz, 0.5, phase + 2.0, 6_000);
                for len in [WINDOW, 700, 1_440] {
                    let up = faded(&t, len, rounded);
                    let straight = faded(&t, len, |d| d);
                    let down = faded(&t, len, |d| 1.0 - rounded(d));
                    let part = faded(&t, len, |d| 1.0 - 0.7 * d);
                    let across: Vec<f32> = faded(&t, len, |d| 1.0 - d)
                        .iter()
                        .zip(faded(&other, len, |d| d))
                        .map(|(a, b)| a + b)
                        .collect();
                    for (what, buf) in [
                        ("up", up),
                        ("straight", straight),
                        ("down", down),
                        ("part", part),
                        ("across", across),
                    ] {
                        let found = faults(&buf, hz);
                        assert!(found.is_empty(), "{what} {hz} {phase} {len}: {found:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_dropped_or_repeated_sample_a_click_and_a_jump_are_found() {
        for hz in [997.0, 1_000.0, 5_000.0] {
            for phase in [0.0, 1.0, 1.6] {
                let t = tone_from(RATE, hz, 0.5, phase, 6_000);
                let slip = tone_step(RATE, hz, 0.5);

                let mut dropped = t.clone();
                dropped.remove(3_000);
                one_near(&faults(&dropped, hz), 3_000, slip, "dropped");

                let mut repeated = t.clone();
                repeated.insert(3_000, t[3_000]);
                one_near(&faults(&repeated, hz), 3_001, slip, "repeated");

                let mut clicked = t.clone();
                clicked[3_000] += from_db(-60.0) as f32;
                let found = faults(&clicked, hz);
                one_near(&found, 3_000, 0.001, "click");
                assert_eq!(found[0].at, 3_000);

                let louder: Vec<f32> = t
                    .iter()
                    .enumerate()
                    .map(|(i, x)| {
                        if i < 3_000 {
                            *x
                        } else {
                            x * from_db(1.0) as f32
                        }
                    })
                    .collect();
                let jump = 0.5 * (from_db(1.0) - 1.0);
                one_near(&faults(&louder, hz), 3_000, jump, "level");
            }
        }
    }

    #[test]
    fn faults_far_apart_are_told_apart() {
        let mut t = tone(RATE, 1_000.0, 0.5, 8_000);
        t[3_000] += 0.01;
        t[3_020] += 0.02;
        t[5_000] -= 0.01;
        let found = faults(&t, 1_000.0);
        let places: Vec<usize> = found.iter().map(|f| f.at).collect();
        assert_eq!(places, [3_020, 5_000], "{found:?}");
    }

    #[test]
    fn a_gap_and_a_burst_are_found() {
        for len in [5, 20, 100, 200, 1_000] {
            let mut t = tone_from(RATE, 1_000.0, 0.5, 1.0, 8_000);
            t[3_000..3_000 + len].fill(0.0);
            let found = faults(&t, 1_000.0);
            assert!(!found.is_empty(), "{len}");
            assert!(
                found.iter().all(|f| (2_995..=3_005 + len).contains(&f.at)),
                "{len}: {found:?}"
            );
        }
        let mut t = tone(RATE, 1_000.0, 0.5, 8_000);
        t[3_000..3_050].copy_from_slice(&noise(&mut Rng::new(2), 0.5, 50));
        let found = faults(&t, 1_000.0);
        assert!(!found.is_empty());
        assert!(found.iter().all(|f| (2_995..3_055).contains(&f.at)));
    }

    #[test]
    fn a_sample_that_is_no_number_is_a_fault() {
        let mut t = tone(RATE, 1_000.0, 0.5, 4_000);
        t[1_500] = f32::NAN;
        t[3_999] = f32::INFINITY;
        let found = faults(&t, 1_000.0);
        let places: Vec<usize> = found.iter().map(|f| f.at).collect();
        assert_eq!(places, [1_500, 3_999]);
        assert!(found.iter().all(|f| f.size == f64::INFINITY));
    }

    #[test]
    fn the_remainder_shows_what_is_not_the_tone() {
        let mut t = tone_from(RATE, 997.0, 0.5, 1.0, 5_000);
        let rest = tone_remainder(&t, RATE, 997.0, WINDOW);
        assert_eq!(rest.len(), t.len());
        assert!(peak(&rest) < 1e-6, "{}", peak(&rest));
        for at in [0, 2_000, 4_999] {
            t[at] += 0.1;
        }
        let rest = tone_remainder(&t, RATE, 997.0, WINDOW);
        for at in [0, 2_000, 4_999] {
            assert!((rest[at] - 0.1).abs() < 0.002, "{at}: {}", rest[at]);
        }
        assert!(rest[1_000].abs() < 1e-6);
    }

    #[test]
    fn silences_are_listed() {
        let buf = [0.0, 0.0, 1.0, 0.0, -1.0, 0.1, 0.0, -0.1];
        assert_eq!(silences(&buf, 0.1, 2), [0..2, 5..8]);
        assert_eq!(silences(&buf, 0.0, 0), [0..2, 3..4, 6..7]);
        assert_eq!(silences(&silence(4), 0.0, 4).first(), Some(&(0..4)));
        assert!(silences(&silence(4), 0.0, 5).is_empty());
        assert!(silences(&[], 0.0, 0).is_empty());
    }

    #[test]
    fn a_fade_shows_its_shape() {
        let t = tone_from(RATE, 1_000.0, 0.5, 1.0, 8_000);
        let shape = fade_shape(&faded(&t, 2_400, rounded), RATE, 1_000.0, 48, 24);
        assert_eq!((shape[0].at, shape[1].at), (24, 48));
        for h in &shape {
            let done = ((h.at as f64 - 2_000.0) / 2_400.0).clamp(0.0, 1.0);
            assert!((h.height - 0.5 * rounded(done)).abs() < 0.002, "{h:?}");
        }
    }

    #[test]
    fn short_or_silent_buffers_have_no_faults() {
        for buf in [Vec::new(), silence(10), tone(RATE, 1_000.0, 0.5, 90)] {
            assert!(faults(&buf, 1_000.0).is_empty());
            assert!(tone_remainder(&buf, RATE, 1_000.0, WINDOW).is_empty());
            assert!(fade_shape(&buf, RATE, 1_000.0, WINDOW, 1).is_empty());
        }
        let quiet = silence(2_000);
        assert!(faults(&quiet, 1_000.0).is_empty());
        assert_eq!(tone_remainder(&quiet, RATE, 1_000.0, WINDOW), quiet);
        // A frequency that is none.
        for hz in [0.0, -5.0, 24_000.0, f64::NAN] {
            assert!(faults(&quiet, hz).is_empty());
            assert!(tone_remainder(&quiet, RATE, hz, WINDOW).is_empty());
            assert!(fade_shape(&quiet, RATE, hz, WINDOW, 1).is_empty());
        }
    }
}
