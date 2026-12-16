//! A time-stretcher for the player's soundcheck loops: a multitrack passage slowed down
//! or sped up (0.5×–1.5×) with its pitch kept, every track on one timeline so the stems
//! of one performance stay in time with each other.
//!
//! A phase vocoder with locked phases: Hann frames of about 40 ms, four of them over each
//! output sample, read from the input at a hop of the output hop × the speed. Each
//! spectral peak's phase is carried on at the peak's own frequency, the bins around it
//! turned with it. An onset (spectral flux summed over all the tracks) gives the rising
//! peaks of every track the input's phases again in the same frame, and for a frame's
//! length after a track's own onset each bin is carried on by itself, which keeps a hit
//! one hit instead of a smear. At exactly 1× the input passes through untouched; a
//! change to or from 1× fades between the two over one hop.
//!
//! The output is aligned with the input: after a reset, output frame 0 is input frame 0,
//! with no silence ahead of it. The stretcher looks ahead by [`Stretch::latency`] input
//! frames and gives its output a hop at a time. Planar f32 in and out; nothing is
//! allocated after [`Stretch::new`] except when the input queue outgrows the second it
//! was made for (more input given than the output asked for).

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::f32::consts::TAU;
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// The slowest speed.
pub const SPEED_MIN: f64 = 0.5;
/// The fastest speed.
pub const SPEED_MAX: f64 = 1.5;

/// A frame's length, seconds, at least (rounded up to a power of two of frames).
const FRAME_SECS: f64 = 0.040;
/// Output hops to a frame.
const OVERLAP: usize = 4;
/// Input the queue is reserved for, seconds (beyond a frame's look-ahead).
const QUEUE_SECS: f64 = 1.0;
/// A frame whose samples are all smaller than this is silence: no work, no denormals.
const SILENT: f32 = 1e-20;
/// An onset: the frame's spectral flux is this share of its magnitudes, at least…
const ONSET_SHARE: f32 = 0.15;
/// …and this many times the recent average share.
const ONSET_RISE: f32 = 2.0;
/// How fast the average share follows, per frame.
const ONSET_AVG: f32 = 0.1;
/// At an onset, a peak whose magnitude grew this many times over takes the input's phase.
const PEAK_RISE: f32 = 2.0;
/// The FFTs' buffers are made by their plans.
const SIZED: &str = "FFT buffers sized by their plan";

/// A forward real FFT.
type Forward = Arc<dyn RealToComplex<f32>>;
/// An inverse real FFT.
type Inverse = Arc<dyn ComplexToReal<f32>>;

/// A frame's length and its two hops (in, out).
#[derive(Debug, Clone, Copy)]
struct Hops {
    n: usize,
    ha: usize,
    hs: usize,
}

/// One track's state.
struct Lane {
    /// Input not used yet, from `Stretch::q_off` on.
    queue: Vec<f32>,
    /// The overlap-add: output from the next block on, a frame long.
    acc: Vec<f32>,
    /// The block made last (a hop).
    ready: Vec<f32>,
    /// This frame's spectrum, the last frame's, and the last frame's output spectrum.
    x: Vec<Complex<f32>>,
    x_prev: Vec<Complex<f32>>,
    y_prev: Vec<Complex<f32>>,
    /// This frame's magnitudes and the last frame's.
    mag: Vec<f32>,
    mag_prev: Vec<f32>,
    /// This frame's spectral flux and summed magnitude.
    flux: f32,
    total: f32,
    /// This frame, and the last, were silence.
    silent: bool,
    silent_prev: bool,
    /// The input position of this track's last full phase reset.
    reset_at: f64,
}

impl Lane {
    fn new(n: usize, hs: usize, bins: usize, queue: usize) -> Lane {
        let zero = Complex::new(0.0, 0.0);
        Lane {
            queue: Vec::with_capacity(queue),
            acc: vec![0.0; n],
            ready: vec![0.0; hs],
            x: vec![zero; bins],
            x_prev: vec![zero; bins],
            y_prev: vec![zero; bins],
            mag: vec![0.0; bins],
            mag_prev: vec![0.0; bins],
            flux: 0.0,
            total: 0.0,
            silent: true,
            silent_prev: true,
            reset_at: f64::NEG_INFINITY,
        }
    }
}

/// A streaming time-stretcher for `channels` tracks on one timeline.
pub struct Stretch {
    /// Frame length, output hop, spectrum bins.
    n: usize,
    hs: usize,
    bins: usize,
    speed: f64,
    fwd: Forward,
    inv: Inverse,
    /// The analysis window, the synthesis window (scaled for unity gain), and what the
    /// frames before a block leave in the overlap-add at 1× (their squared windows
    /// summed, scaled).
    window: Vec<f32>,
    synth: Vec<f32>,
    tail: Vec<f32>,
    lanes: Vec<Lane>,
    /// Scratch shared by the tracks.
    time: Vec<f32>,
    spec: Vec<Complex<f32>>,
    fwd_scratch: Vec<Complex<f32>>,
    inv_scratch: Vec<Complex<f32>>,
    peaks: Vec<usize>,
    /// The input centres of the last four frames made (oldest first): frame `k` is
    /// centred on output `(k + 2) × hop`.
    centres: [f64; 4],
    /// The last frame made (the block of output it finished).
    made: i64,
    /// The queues' first live sample, its input frame, and the input's end.
    q_off: usize,
    q_start: i64,
    in_end: i64,
    /// The input's end once flushed.
    end: Option<i64>,
    /// Passing the input through (1×), and the frames in a row made at 1× by the vocoder.
    bypass: bool,
    ident: usize,
    /// The ready block's next frame, and its input position: `pos0 + at × pos_step`.
    ready_at: usize,
    pos0: f64,
    pos_step: f64,
    /// The recent average flux share, and the input position of the last onset.
    flux_avg: f32,
    onset_at: f64,
}

impl Stretch {
    /// `channels` tracks at `rate` Hz. Frames of about 40 ms (2048 at 44.1/48 kHz, 4096
    /// at 96 kHz), an output hop of a quarter of that.
    pub fn new(channels: usize, rate: u32) -> Stretch {
        let n = ((FRAME_SECS * f64::from(rate.max(8000))).ceil() as usize)
            .next_power_of_two()
            .max(256);
        let hs = n / OVERLAP;
        let bins = n / 2 + 1;
        let mut planner = RealFftPlanner::<f32>::new();
        let fwd = planner.plan_fft_forward(n);
        let inv = planner.plan_fft_inverse(n);
        let window: Vec<f32> = (0..n)
            .map(|i| (0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n as f64).cos()) as f32)
            .collect();
        // Squared Hann windows overlapped at a quarter frame sum to 1.5 everywhere; the
        // inverse FFT is unscaled.
        let sum = OVERLAP as f64 * 0.375;
        let synth = window
            .iter()
            .map(|&w| (f64::from(w) / (sum * n as f64)) as f32)
            .collect();
        let tail = (0..n)
            .map(|j| {
                let s: f64 = (1..OVERLAP)
                    .filter_map(|m| window.get(j + m * hs))
                    .map(|&w| f64::from(w) * f64::from(w))
                    .sum();
                (s / sum) as f32
            })
            .collect();
        let queue = (QUEUE_SECS * f64::from(rate)) as usize + 2 * n;
        let mut s = Stretch {
            n,
            hs,
            bins,
            speed: 1.0,
            time: fwd.make_input_vec(),
            spec: fwd.make_output_vec(),
            fwd_scratch: fwd.make_scratch_vec(),
            inv_scratch: inv.make_scratch_vec(),
            fwd,
            inv,
            window,
            synth,
            tail,
            lanes: (0..channels)
                .map(|_| Lane::new(n, hs, bins, queue))
                .collect(),
            peaks: Vec::with_capacity(bins),
            centres: [0.0; 4],
            made: 0,
            q_off: 0,
            q_start: 0,
            in_end: 0,
            end: None,
            bypass: true,
            ident: 0,
            ready_at: hs,
            pos0: 0.0,
            pos_step: 0.0,
            flux_avg: 0.0,
            onset_at: f64::NEG_INFINITY,
        };
        s.reset();
        s
    }

    /// The tracks.
    pub fn channels(&self) -> usize {
        self.lanes.len()
    }

    /// Speed from the next frame on (clamped to [`SPEED_MIN`]..=[`SPEED_MAX`]). 1.0 =
    /// unchanged (the input passed through).
    pub fn set_speed(&mut self, speed: f64) {
        self.speed = if speed.is_nan() {
            1.0
        } else {
            speed.clamp(SPEED_MIN, SPEED_MAX)
        };
        if self.made < -3 {
            // Nothing made yet: the timeline starts at this speed.
            self.start();
        }
    }

    /// The speed.
    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// Output frames made at a time (a quarter frame).
    pub fn hop(&self) -> usize {
        self.hs
    }

    /// The look-ahead, input frames: at 1×, output frame `o` (input frame `o`) comes out
    /// once input up to `o + latency()` has gone in. Output comes a hop at a time, so
    /// between `latency()` and `latency() + hop() - 1` frames are held.
    pub fn latency(&self) -> usize {
        self.n - self.hs
    }

    /// The input frame (from the last reset, fractional) the next output frame plays.
    pub fn position(&self) -> f64 {
        self.pos0 + self.ready_at as f64 * self.pos_step
    }

    /// Input frames wanted, beyond those held, before `out` more output frames can be
    /// given at the current speed.
    pub fn wanted(&self, out: usize) -> usize {
        if self.end.is_some() {
            return 0;
        }
        let have = if self.made >= 0 {
            self.hs - self.ready_at
        } else {
            0
        };
        if out <= have {
            return 0;
        }
        let last = self.made.max(-1) + (out - have).div_ceil(self.hs) as i64;
        let mut c = self.centres[3];
        for _ in self.made..last {
            c = self.next_centre(c);
        }
        let mut need = c.round() as i64 + (self.n / 2) as i64;
        if self.bypass && self.speed != 1.0 {
            need = need.max(self.centres[2].round() as i64 + self.n as i64);
        }
        (need - self.in_end).max(0) as usize
    }

    /// Takes `input` (one slice per track, equal lengths, any length) and writes as many
    /// output frames as are ready into `output` (one slice per track); returns the frames
    /// written. All the input is kept until it is used. After a flush, the input starts
    /// afresh (as after [`Stretch::reset`]). Generic so the player's `Vec<f32>` lanes and
    /// plain slices both fit.
    pub fn process<I: AsRef<[f32]>, O: AsMut<[f32]>>(
        &mut self,
        input: &[I],
        output: &mut [O],
    ) -> usize {
        assert_eq!(input.len(), self.lanes.len(), "one input slice per track");
        if self.end.is_some() {
            self.reset();
        }
        let len = input.iter().map(|c| c.as_ref().len()).min().unwrap_or(0);
        if len > 0 {
            let live = (self.in_end - self.q_start) as usize;
            let full = self
                .lanes
                .first()
                .is_some_and(|l| l.queue.len() + len > l.queue.capacity());
            if self.q_off > 0 && (self.q_off >= live || full) {
                for l in &mut self.lanes {
                    l.queue.drain(..self.q_off);
                }
                self.q_off = 0;
            }
            for (l, c) in self.lanes.iter_mut().zip(input) {
                l.queue.extend_from_slice(&c.as_ref()[..len]);
            }
            self.in_end += len as i64;
        }
        self.run(output)
    }

    /// No more input for this passage: what is held plays out (silence after it) up to
    /// the last input frame. Returns frames written; call until it gives 0.
    pub fn flush<O: AsMut<[f32]>>(&mut self, output: &mut [O]) -> usize {
        if self.end.is_none() {
            self.end = Some(self.in_end);
        }
        self.run(output)
    }

    /// Forgets everything held (a jump): the next input starts clean.
    pub fn reset(&mut self) {
        for l in &mut self.lanes {
            l.queue.clear();
            l.reset_at = f64::NEG_INFINITY;
        }
        self.q_off = 0;
        self.q_start = 0;
        self.in_end = 0;
        self.end = None;
        self.flux_avg = 0.0;
        self.onset_at = f64::NEG_INFINITY;
        self.start();
    }

    /// The timeline's start at the current speed: the frames before output 0 placed so
    /// that output frame 0 plays input frame 0 (frame `k` is centred on output
    /// `(k + 2) × hop`), all of them silence.
    fn start(&mut self) {
        let h = self.hs as f64 * self.speed;
        self.centres = [-5.0 * h, -4.0 * h, -3.0 * h, -2.0 * h];
        self.made = -4;
        self.bypass = self.speed == 1.0;
        self.ident = 0;
        self.ready_at = self.hs;
        self.pos0 = 0.0;
        self.pos_step = 0.0;
        for l in &mut self.lanes {
            l.acc.fill(0.0);
            l.silent_prev = true;
        }
    }

    /// The next frame's input centre after one at `prev`: on at the speed, or, at 1×, on
    /// a whole hop from a whole frame (so the pass-through is sample-exact).
    fn next_centre(&self, prev: f64) -> f64 {
        if self.speed == 1.0 {
            prev.round() + self.hs as f64
        } else {
            prev + self.hs as f64 * self.speed
        }
    }

    /// The input's end the next frame needs.
    fn need(&self) -> i64 {
        let c = self.next_centre(self.centres[3]);
        let mut need = c.round() as i64 + (self.n / 2) as i64;
        if self.bypass && self.speed != 1.0 {
            // Leaving the pass-through fills the overlap-add from a frame of input.
            need = need.max(self.centres[2].round() as i64 + self.n as i64);
        }
        need
    }

    /// Ready output into `output`, making blocks while the input allows.
    fn run<O: AsMut<[f32]>>(&mut self, output: &mut [O]) -> usize {
        assert_eq!(output.len(), self.lanes.len(), "one output slice per track");
        if self.end.is_some_and(|e| self.position() >= e as f64) {
            return 0;
        }
        let room = output
            .iter_mut()
            .map(|o| o.as_mut().len())
            .min()
            .unwrap_or(0);
        let mut done = 0;
        while done < room {
            if self.ready_at < self.hs {
                let mut take = (self.hs - self.ready_at).min(room - done);
                let mut over = false;
                if let Some(end) = self.end {
                    let end = end as f64;
                    let mut t = 0;
                    while t < take && self.pos0 + (self.ready_at + t) as f64 * self.pos_step < end {
                        t += 1;
                    }
                    over = t < take;
                    take = t;
                }
                let at = self.ready_at;
                for (l, o) in self.lanes.iter().zip(output.iter_mut()) {
                    o.as_mut()[done..done + take].copy_from_slice(&l.ready[at..at + take]);
                }
                self.ready_at += take;
                done += take;
                if over {
                    break;
                }
            } else if self.end.is_some() || self.need() <= self.in_end {
                self.next_block();
            } else {
                break;
            }
        }
        done
    }

    /// Makes the next frame and the block of output it finishes.
    fn next_block(&mut self) {
        let (n, hs) = (self.n, self.hs);
        let unity = self.speed == 1.0;
        let c = self.next_centre(self.centres[3]);
        self.centres = [self.centres[1], self.centres[2], self.centres[3], c];
        self.made += 1;
        let k = self.made;
        let [_, c2, c1, c0] = self.centres;
        // The block's output starts at frame k − 2's centre: its input there.
        let at = c2.round() as i64;
        if self.bypass && unity {
            if k >= 0 {
                for l in &mut self.lanes {
                    read(&l.queue[self.q_off..], self.q_start, at, &mut l.ready);
                }
            }
        } else {
            let from_bypass = self.bypass;
            if from_bypass {
                self.warm(c2, c1);
                self.bypass = false;
                self.ident = 0;
            } else if unity {
                self.ident += 1;
            } else {
                self.ident = 0;
            }
            self.frame(c0, c1, unity);
            // Four frames in a row at 1× from the input's own phases: the overlap-add is
            // the input again, so the pass-through takes over.
            let to_bypass = self.ident >= OVERLAP;
            if to_bypass {
                self.bypass = true;
                self.ident = 0;
            }
            for l in &mut self.lanes {
                if k >= 0 {
                    if from_bypass || to_bypass {
                        read(&l.queue[self.q_off..], self.q_start, at, &mut l.ready);
                        for (j, (r, a)) in l.ready.iter_mut().zip(&l.acc).enumerate() {
                            let g = (j as f32 + 0.5) / hs as f32;
                            let g = if from_bypass { g } else { 1.0 - g };
                            *r += (a - *r) * g;
                        }
                    } else {
                        l.ready.copy_from_slice(&l.acc[..hs]);
                    }
                }
                l.acc.copy_within(hs.., 0);
                l.acc[n - hs..].fill(0.0);
            }
        }
        if k >= 0 {
            self.ready_at = 0;
            self.pos0 = c2;
            self.pos_step = (c1 - c2) / hs as f64;
        }
        // What the next block can still need: frame k − 1's centre (pass-through) and
        // frame k's start (the next frame's last one, leaving the pass-through).
        let keep = (c1.round() as i64)
            .min(c0.round() as i64 - (n / 2) as i64)
            .clamp(self.q_start, self.in_end);
        self.q_off += (keep - self.q_start) as usize;
        self.q_start = keep;
    }

    /// Leaving the pass-through before frame `k`: the overlap-add as frames `k − 3..k`
    /// at 1× would have left it (input from frame k − 2's centre `c2` on, by the summed
    /// squared windows), and frame `k − 1` (centred on `c1`) analysed, its phases the
    /// output's.
    fn warm(&mut self, c2: f64, c1: f64) {
        let base = c2.round() as i64;
        let a = c1.round() as i64 - (self.n / 2) as i64;
        for l in &mut self.lanes {
            let q = &l.queue[self.q_off..];
            read(q, self.q_start, base, &mut l.acc);
            for (v, t) in l.acc.iter_mut().zip(&self.tail) {
                *v *= t;
            }
            read(q, self.q_start, a, &mut self.time);
            l.silent_prev = self.time.iter().all(|v| v.abs() < SILENT);
            if l.silent_prev {
                continue;
            }
            for (t, w) in self.time.iter_mut().zip(&self.window) {
                *t *= w;
            }
            self.fwd
                .process_with_scratch(&mut self.time, &mut l.x_prev, &mut self.fwd_scratch)
                .expect(SIZED);
            for (m, x) in l.mag_prev.iter_mut().zip(&l.x_prev) {
                *m = x.norm();
            }
            l.y_prev.copy_from_slice(&l.x_prev);
        }
    }

    /// A frame centred on input `c` (the last on `c_prev`) into every track's overlap-add.
    /// `identity`: made at 1× from the input's own phases.
    fn frame(&mut self, c: f64, c_prev: f64, identity: bool) {
        let n = self.n;
        let a = c.round() as i64 - (n / 2) as i64;
        let h = Hops {
            n,
            ha: ((c.round() - c_prev.round()) as i64).max(1) as usize,
            hs: self.hs,
        };
        // Analysis, and the flux over all the tracks.
        let (mut flux, mut total) = (0.0f32, 0.0f32);
        for l in &mut self.lanes {
            read(&l.queue[self.q_off..], self.q_start, a, &mut self.time);
            l.silent = self.time.iter().all(|v| v.abs() < SILENT);
            if l.silent {
                continue;
            }
            for (t, w) in self.time.iter_mut().zip(&self.window) {
                *t *= w;
            }
            self.fwd
                .process_with_scratch(&mut self.time, &mut l.x, &mut self.fwd_scratch)
                .expect(SIZED);
            for (m, x) in l.mag.iter_mut().zip(&l.x) {
                *m = x.norm();
            }
            if !identity {
                l.total = l.mag.iter().sum();
                l.flux = if l.silent_prev {
                    l.total
                } else {
                    l.mag
                        .iter()
                        .zip(&l.mag_prev)
                        .map(|(m, p)| (m - p).max(0.0))
                        .sum()
                };
                total += l.total;
                flux += l.flux;
            }
        }
        let onset = !identity && {
            let share = if total > 0.0 { flux / total } else { 0.0 };
            let onset = share > ONSET_SHARE
                && share > ONSET_RISE * self.flux_avg
                && c - self.onset_at >= n as f64;
            self.flux_avg += (share - self.flux_avg) * ONSET_AVG;
            onset
        };
        if onset {
            self.onset_at = c;
        }
        // Synthesis.
        let last = self.bins - 1;
        for l in &mut self.lanes {
            if l.silent {
                l.silent_prev = true;
                continue;
            }
            let whole = onset && l.flux > ONSET_SHARE * l.total;
            if identity || l.silent_prev || whole {
                self.spec.copy_from_slice(&l.x);
                if !identity {
                    l.reset_at = c;
                }
            } else {
                let loose = c - l.reset_at < n as f64;
                lock(l, &mut self.spec, &mut self.peaks, onset, loose, h);
            }
            self.spec[0].im = 0.0;
            self.spec[last].im = 0.0;
            l.y_prev.copy_from_slice(&self.spec);
            self.inv
                .process_with_scratch(&mut self.spec, &mut self.time, &mut self.inv_scratch)
                .expect(SIZED);
            for ((v, t), w) in l.acc.iter_mut().zip(&self.time).zip(&self.synth) {
                *v += t * w;
            }
            std::mem::swap(&mut l.x, &mut l.x_prev);
            std::mem::swap(&mut l.mag, &mut l.mag_prev);
            l.silent_prev = false;
        }
    }
}

/// Input frames `from..from + dst.len()` into `dst` from `queue` (which starts at input
/// frame `start`); silence outside it.
fn read(queue: &[f32], start: i64, from: i64, dst: &mut [f32]) {
    let lo = from.max(start);
    let hi = (from + dst.len() as i64).min(start + queue.len() as i64);
    if lo >= hi {
        dst.fill(0.0);
        return;
    }
    let (a, b) = ((lo - from) as usize, (hi - from) as usize);
    dst[..a].fill(0.0);
    dst[a..b].copy_from_slice(&queue[(lo - start) as usize..(hi - start) as usize]);
    dst[b..].fill(0.0);
}

/// `m` × 2π / `n`, wrapped: bin `m / hop`'s phase turn over a hop.
fn turn_of(m: usize, n: usize) -> f32 {
    TAU * (m % n) as f32 / n as f32
}

/// A phase wrapped into −π..π.
fn wrap(p: f32) -> f32 {
    p - TAU * (p / TAU).round()
}

/// A track's output spectrum for this frame into `spec`: each peak's phase carried on
/// from the last output frame at the peak's own frequency, the bins down to the troughs
/// either side turned with it. `onset`: peaks that rose sharply take the input's phase
/// instead. `loose`: every bin is carried on by itself (just after a reset, where a hit
/// is still in the frame).
fn lock(
    l: &Lane,
    spec: &mut [Complex<f32>],
    peaks: &mut Vec<usize>,
    onset: bool,
    loose: bool,
    h: Hops,
) {
    let scale = h.hs as f32 / h.ha as f32;
    let turn = |p: usize| -> Complex<f32> {
        let x = l.x[p];
        if onset && l.mag[p] > PEAK_RISE * l.mag_prev[p] {
            return Complex::new(1.0, 0.0);
        }
        let dev = wrap((x * l.x_prev[p].conj()).arg() - turn_of(p * h.ha, h.n));
        let advance = turn_of(p * h.hs, h.n) + dev * scale;
        Complex::from_polar(1.0, (l.y_prev[p] * x.conj()).arg() + advance)
    };
    if loose {
        for (b, (s, x)) in spec.iter_mut().zip(&l.x).enumerate() {
            *s = *x * turn(b);
        }
        return;
    }
    let m = &l.mag;
    let bins = m.len();
    peaks.clear();
    for (b, &v) in m.iter().enumerate() {
        let left = m[b.saturating_sub(2)..b].iter().all(|&u| v > u);
        let right = m[b + 1..(b + 3).min(bins)].iter().all(|&u| v >= u);
        if v > 0.0 && left && right {
            peaks.push(b);
        }
    }
    if peaks.is_empty() {
        spec.copy_from_slice(&l.x);
        return;
    }
    let mut from = 0;
    for (i, &p) in peaks.iter().enumerate() {
        let to = match peaks.get(i + 1) {
            Some(&q) => (p + 1..q)
                .min_by(|&a, &b| m[a].total_cmp(&m[b]))
                .unwrap_or(q),
            None => bins,
        };
        let r = turn(p);
        for (s, x) in spec[from..to].iter_mut().zip(&l.x[from..to]) {
            *s = *x * r;
        }
        from = to;
    }
}
