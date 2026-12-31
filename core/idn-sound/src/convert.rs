//! The rate converter for a foreign edge.
//!
//! Sound on the site clock is never converted. A converter runs only where sound crosses
//! to equipment that is not on that clock: a card that cannot follow it, a phone, a
//! stream from elsewhere. There it changes the nominal rate and follows the drift, both
//! in one step.
//!
//! **Position-driven.** The input is a row of numbered samples. An output sample is the
//! value of the sound at a [`Position`] in that row, which may lie between two samples.
//! The next output sample lies one step further on, and
//!
//! `step = input rate / output rate * (1 + correction)`
//!
//! A new correction changes the step only. The position goes on from where it is, so
//! nothing jumps. The caller may read the position and may set it ([`Converter::seek`]).
//! Positions are whole numbers with 64 binary places, so they do not lose exactness
//! however long a run lasts.
//!
//! **Delay.** An output sample needs [`Converter::look_ahead`] input samples after its
//! position, half of the filter's span. This is the whole delay, and it is exact: the
//! filter is symmetric. Used as a stream ([`Converter::push`], [`Converter::pull`]) the
//! first output sample lies that far before the first input sample, so output comes with
//! the very first input. Nothing waits for a block to fill.
//!
//! **Filter.** A sinc under a Kaiser window. Its length is set in samples of the lower
//! of the two rates: 64 on each side by default, 128 in all. Going down, the filter is
//! therefore defined at the output's rate and spans more input samples: 256 from 96 to
//! 48 kHz. Each side is rounded up to a multiple of 4 input samples. The delay is 1.33 ms
//! if the lower rate is 48 kHz, and 1.45 to 1.5 ms if it is 44.1 kHz.
//!
//! The filter is kept as a table of 128 phases for each input sample. Between phases a
//! cubic through four of them is taken, which is off by less than -150 dB. (A straight
//! line would need 1024 phases to come near -130 dB at 19 kHz.) Table and sums are in
//! `f32`: rounding leaves noise 133 to 142 dB below a tone.
//!
//! **What this length cannot do.** The filter needs about 2.7 to 2.9 kHz to go from
//! fully open to fully closed. At 48 kHz that fits between 20 and 24 kHz, and everything
//! that would fold back is 115 dB down or more. At 44.1 kHz there is only 2.05 kHz
//! between 20 kHz and the half rate. There the slope is laid so that 20 kHz loses 0.04 dB
//! and sound just above the half rate (the first 200 Hz or so) is only 60 to 100 dB
//! down. It folds back to just below 22.05 kHz, where nobody hears it. A longer filter
//! wins both, for more delay.
//!
//! One converter serves one channel. Channels that belong together are fed alike and
//! steered alike, and then stay together exactly ([`Converter::another`]).
//!
//! After it is made, a converter allocates nothing, locks nothing and waits for nothing.

use crate::time::{Ns, SampleNo};
use std::f64::consts::PI;
use std::sync::Arc;

/// The most a converter may be steered off its nominal ratio, in parts in a million,
/// either way.
pub const MOST_CORRECTION_PPM: f64 = 50_000.0;

/// The largest ratio between the two rates, either way.
pub const MOST_RATIO: u32 = 64;

/// The table holds `1 << PHASE_BITS` phases for each input sample.
const PHASE_BITS: u32 = 7;
const PHASES: usize = 1 << PHASE_BITS;

/// One sample, as positions and steps count: 64 binary places.
const ONE: i128 = 1 << 64;
/// A second in nanoseconds.
const SECOND: i128 = 1_000_000_000;
/// The same as a float.
const ONE_F: f64 = 18_446_744_073_709_551_616.0;

/// Sums are taken in this many lanes side by side, which the compiler turns into vector
/// instructions. The filter's length is a multiple of it.
const LANES: usize = 8;

/// The top of what is heard: it passes where the rates allow it.
const HEARD_HZ: f64 = 20_000.0;
/// The share of the half rate that passes where the rates are too low for
/// [`HEARD_HZ`]: the same as 20 kHz has at 44.1 kHz.
const HEARD_SHARE: f64 = 20_000.0 / 22_050.0;
/// How far below its middle the filter's slope has lost 0.04 dB, as a share of the
/// slope's width.
const OPEN: f64 = 0.35;

/// A place in the input: a sample's number and a part of the way to the next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position(pub(crate) i128);

impl Position {
    /// `part` of the way (from 0 up to 1) from sample `whole` to the next. A part
    /// outside that range is held to it.
    pub fn new(whole: SampleNo, part: f64) -> Self {
        // (The cast holds to the range by itself, and makes 0 of what is not a number.)
        Self(i128::from(whole) * ONE + i128::from((part * ONE_F) as u64))
    }

    /// The place the moment `ns` has on a timeline of `rate` samples a second.
    pub fn at_time(ns: Ns, rate: u32) -> Self {
        let samples = ns * i128::from(rate);
        let whole = samples.div_euclid(SECOND);
        let part = samples.rem_euclid(SECOND);
        Self(whole * ONE + part * ONE / SECOND)
    }

    /// The place `samples` further on (or back, below 0).
    pub fn moved(self, samples: SampleNo) -> Self {
        Self(self.0 + i128::from(samples) * ONE)
    }

    /// The number of the sample at this place or just before it.
    pub fn whole(self) -> SampleNo {
        (self.0 >> 64) as SampleNo
    }

    /// How far the place is from [`Position::whole`] to the next sample: from 0 to 1.
    pub fn part(self) -> f64 {
        self.0 as u64 as f64 / ONE_F
    }

    /// How many samples this place lies after `earlier`. Negative if it lies before.
    pub fn since(self, earlier: Position) -> f64 {
        (self.0 - earlier.0) as f64 / ONE_F
    }
}

/// The settings of a converter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    /// The filter's length on each side of its middle, in samples of the lower rate:
    /// that many zero crossings of a sinc that is open up to the half rate. From 4 to
    /// 512. Longer means a steeper slope, more delay and more work.
    pub zero_crossings: usize,
    /// How far down the filter is where it is closed, in dB. From 50 to 180. More makes
    /// its slope wider.
    pub stop_db: f64,
    /// The middle of the filter's slope (6 dB down), as a share of the lower rate's
    /// half. From 0.05 to 1.
    ///
    /// `None` chooses: the slope ends at the half rate if 20 kHz still passes then. If
    /// not, it is moved up until 20 kHz passes.
    pub cutoff: Option<f64>,
    /// How many input samples a converter takes at least when all output that was ready
    /// has been pulled. Up to about a million. This is room only and adds no delay.
    pub block: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            zero_crossings: 64,
            stop_db: 120.0,
            cutoff: None,
            block: 4_096,
        }
    }
}

impl Settings {
    /// The same, with every figure inside its range.
    fn held_to_range(self) -> Self {
        let stop_db = if self.stop_db.is_nan() {
            Self::default().stop_db
        } else {
            self.stop_db.clamp(50.0, 180.0)
        };
        Self {
            zero_crossings: self.zero_crossings.clamp(4, 512),
            stop_db,
            cutoff: self
                .cutoff
                .filter(|c| !c.is_nan())
                .map(|c| c.clamp(0.05, 1.0)),
            block: self.block.clamp(1, 1 << 20),
        }
    }

    /// The width of the filter's slope from open to closed, as a share of the lower
    /// rate's half. This is Kaiser's own estimate for his window.
    fn slope(&self) -> f64 {
        (self.stop_db - 8.0) / (2.285 * 2.0 * self.zero_crossings as f64) / PI
    }

    /// The middle of the slope for a lower rate of `rate`, as a share of its half.
    fn cutoff_at(&self, rate: u32) -> f64 {
        if let Some(cutoff) = self.cutoff {
            return cutoff;
        }
        let heard = HEARD_HZ / (f64::from(rate) / 2.0);
        let slope = self.slope();
        let closed_at_half = 1.0 - slope / 2.0;
        if closed_at_half - OPEN * slope >= heard {
            closed_at_half
        } else {
            (heard.min(HEARD_SHARE) + OPEN * slope).min(1.0)
        }
    }
}

/// The filter as a table. Channels share one.
struct Filter {
    /// Input samples on each side of a position.
    half: usize,
    /// `PHASES + 3` rows of `2 * half` factors. Row `r` is for a position `r - 1` phases
    /// after a sample: one row before the first phase and two after the last serve the
    /// cubic between phases.
    rows: Box<[f32]>,
}

impl Filter {
    fn new(in_rate: u32, out_rate: u32, settings: &Settings) -> Self {
        let lower = in_rate.min(out_rate);
        let cutoff = settings.cutoff_at(lower);
        let reach = settings.zero_crossings as f64;
        // Input samples for each sample of the lower rate.
        let spread = f64::from(in_rate) / f64::from(lower);
        let lanes = (LANES / 2) as f64;
        let half = ((reach * spread / lanes - 1e-9).ceil() * lanes) as usize;
        let taps = 2 * half;

        let beta = 0.1102 * (settings.stop_db - 8.7);
        let shape = |t: f64| {
            let place = t / reach;
            if place.abs() > 1.0 {
                return 0.0;
            }
            sinc(cutoff * t) * bessel_i0(beta * (1.0 - place * place).sqrt())
        };
        let mut exact = Vec::with_capacity((PHASES + 3) * taps);
        for row in 0..PHASES + 3 {
            let after = (row as f64 - 1.0) / PHASES as f64;
            for k in 0..taps {
                // Factor k belongs to the sample k - (half - 1) after the position's own.
                let away = after + (half as f64 - 1.0) - k as f64;
                exact.push(shape(away / spread));
            }
        }
        // A constant comes out as high as it went in.
        let phases = &exact[taps..taps * (PHASES + 1)];
        let scale = PHASES as f64 / phases.iter().sum::<f64>();
        Self {
            half,
            rows: exact.iter().map(|x| (x * scale) as f32).collect(),
        }
    }

    fn taps(&self) -> usize {
        2 * self.half
    }

    fn row(&self, row: usize) -> &[f32] {
        &self.rows[row * self.taps()..][..self.taps()]
    }

    /// The factors for a position `part` of the way from `phase` to the next one: the
    /// cubic through the two phases on each side.
    fn between(&self, phase: usize, part: f32, into: &mut [f32]) {
        let (back, ahead, far) = (part + 1.0, part - 1.0, part - 2.0);
        let w = [
            -part * ahead * far / 6.0,
            back * ahead * far / 2.0,
            -back * part * far / 2.0,
            back * part * ahead / 6.0,
        ];
        let first = self.row(phase).iter().zip(self.row(phase + 1));
        let second = self.row(phase + 2).iter().zip(self.row(phase + 3));
        for ((to, (a, b)), (c, d)) in into.iter_mut().zip(first).zip(second) {
            *to = a * w[0] + b * w[1] + c * w[2] + d * w[3];
        }
    }
}

/// Changes one channel's rate and follows its drift. See the module's text.
pub struct Converter {
    filter: Arc<Filter>,
    in_rate: u32,
    out_rate: u32,
    settings: Settings,
    /// The step without a correction, and the one in force.
    nominal: i128,
    step: i128,
    correction_ppm: f64,
    /// Where the next output sample lies.
    position: i128,
    /// The input kept: `len` samples, the first of them number `first`.
    held: Box<[f32]>,
    first: SampleNo,
    len: usize,
    /// The factors last worked out between phases, and the part of a sample they are
    /// for: a position that stays between the same two phases needs them only once.
    factors: Box<[f32]>,
    factors_for: Option<u64>,
}

impl Converter {
    /// A converter from `in_rate` to `out_rate`, in Hz, that has heard only silence. The
    /// first sample pushed has the number 0.
    ///
    /// `None` if a rate is 0 or one is more than [`MOST_RATIO`] times the other. Settings
    /// outside their range are held to it.
    pub fn new(in_rate: u32, out_rate: u32, settings: Settings) -> Option<Self> {
        let (low, high) = (in_rate.min(out_rate), in_rate.max(out_rate));
        if low == 0 || high.div_ceil(low) > MOST_RATIO {
            return None;
        }
        let settings = settings.held_to_range();
        let filter = Arc::new(Filter::new(in_rate, out_rate, &settings));
        Some(Self::with_filter(filter, in_rate, out_rate, settings))
    }

    /// A new converter with the same rates and settings, for another channel. It shares
    /// the filter's table. It starts afresh, with no correction.
    pub fn another(&self) -> Self {
        Self::with_filter(
            self.filter.clone(),
            self.in_rate,
            self.out_rate,
            self.settings,
        )
    }

    fn with_filter(filter: Arc<Filter>, in_rate: u32, out_rate: u32, settings: Settings) -> Self {
        let taps = filter.taps();
        // Rounded up, so a position that should be a whole number never falls just short
        // of it. The error is one sample in 10^19.
        let out = i128::from(out_rate);
        let nominal = (i128::from(in_rate) * ONE + out - 1) / out;
        let mut converter = Self {
            in_rate,
            out_rate,
            settings,
            nominal,
            step: nominal,
            correction_ppm: 0.0,
            position: 0,
            // Twice what may be held, so the samples are seldom moved to the front.
            held: vec![0.0; 2 * (taps + settings.block)].into(),
            first: 0,
            len: 0,
            factors: vec![0.0; taps].into(),
            factors_for: None,
            filter,
        };
        converter.restart(0);
        converter
    }

    /// Forgets all sound: as new, but the correction stays.
    pub fn reset(&mut self) {
        self.restart(0);
    }

    /// Forgets all sound. The next sample pushed has the number `first`, with silence
    /// before it, and the next output lies [`Converter::look_ahead`] before it.
    pub fn restart(&mut self, first: SampleNo) {
        let taps = self.filter.taps();
        self.held[..taps].fill(0.0);
        self.len = taps;
        self.first = first - taps as i64;
        self.position = i128::from(first - self.half()) * ONE;
    }

    /// Forgets all sound and goes on in the middle of a stream: `past` are the samples
    /// just before number `first`, the newest last (what is missing of
    /// [`Converter::span`] counts as silence). The next sample pushed has the number
    /// `first`, and the next output lies exactly on it. So a stream that was played as
    /// it is can go through the converter from one sample to the next, with nothing
    /// heard.
    pub fn restart_after(&mut self, first: SampleNo, past: &[f32]) {
        let taps = self.filter.taps();
        let past = &past[past.len().saturating_sub(taps)..];
        let (silence, kept) = self.held[..taps].split_at_mut(taps - past.len());
        silence.fill(0.0);
        for (to, &x) in kept.iter_mut().zip(past) {
            *to = if x.is_finite() { x } else { 0.0 };
        }
        self.len = taps;
        self.first = first - taps as i64;
        self.position = i128::from(first) * ONE;
    }

    /// Goes on as `other` would: the same sound at the same place. Both must be made for
    /// the same rates with the same settings. Takes no memory.
    pub(crate) fn go_on_from(&mut self, other: &Self) {
        self.go_on_beside(other);
        self.held[..self.len].copy_from_slice(&other.held[..other.len]);
    }

    /// Goes on at the place of `other`, for a channel of which nothing was heard yet: fed
    /// and steered alike from here on, the two stay together. The same holds for both as
    /// for [`Converter::go_on_from`].
    pub(crate) fn go_on_beside(&mut self, other: &Self) {
        self.correction_ppm = other.correction_ppm;
        (self.step, self.position) = (other.step, other.position);
        (self.first, self.len) = (other.first, other.len);
        self.held[..self.len].fill(0.0);
        // (Worked out again when they are needed: they are the same.)
        self.factors_for = None;
    }

    /// How many input samples an output sample is worked out from: twice
    /// [`Converter::look_ahead`].
    pub fn span(&self) -> usize {
        self.filter.taps()
    }

    /// The input's nominal rate, in Hz.
    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    /// The output's nominal rate, in Hz.
    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// Steers the ratio, in parts in a million, from the next output sample on.
    ///
    /// Above 0 the input is used up faster, so fewer samples come out: right for an input
    /// whose clock runs fast. It is held to [`MOST_CORRECTION_PPM`] either way. What is
    /// not a number changes nothing.
    pub fn set_correction(&mut self, ppm: f64) {
        if ppm.is_nan() {
            return;
        }
        let ppm = ppm.clamp(-MOST_CORRECTION_PPM, MOST_CORRECTION_PPM);
        self.correction_ppm = ppm;
        // The correction with 62 binary places, times the step with 32.
        let share = (ppm * 1e-6 * ONE_F / 4.0) as i128;
        self.step = self.nominal + (((self.nominal >> 32) * share) >> 30);
    }

    /// The correction in force, in parts in a million.
    pub fn correction(&self) -> f64 {
        self.correction_ppm
    }

    /// How many input samples lie between two output samples, with the correction.
    pub fn step(&self) -> f64 {
        self.step as f64 / ONE_F
    }

    /// How many input samples after its position an output sample needs. This is the
    /// converter's delay in input samples: always whole, whatever the correction.
    pub fn look_ahead(&self) -> usize {
        self.filter.half
    }

    /// The delay in output samples at the ratio in force. It need not be whole.
    pub fn delay_samples(&self) -> f64 {
        self.filter.half as f64 / self.step()
    }

    /// The delay in nanoseconds of the output's clock at the ratio in force, to the
    /// nearest.
    pub fn delay_ns(&self) -> i64 {
        (self.delay_samples() * 1e9 / f64::from(self.out_rate)).round() as i64
    }

    /// Where in the input the next output sample lies.
    pub fn position(&self) -> Position {
        Position(self.position)
    }

    /// Puts the next output sample at `to`. The sound jumps there; to follow a drift use
    /// [`Converter::set_correction`].
    ///
    /// Any place ahead will do. Input that is passed over must still be pushed. A place
    /// behind works while the input for it is still held; if it is not, nothing changes
    /// and the answer is `false`.
    pub fn seek(&mut self, to: Position) -> bool {
        if to.whole().saturating_sub(self.half() - 1) < self.first {
            return false;
        }
        self.position = to.0;
        true
    }

    /// The number the next pushed sample will have.
    pub fn next_input(&self) -> SampleNo {
        self.first + self.len as i64
    }

    /// How many more input samples must be pushed before `outputs` output samples can be
    /// pulled at the ratio in force.
    pub fn needed(&self, outputs: usize) -> usize {
        let Some(steps) = outputs.checked_sub(1) else {
            return 0;
        };
        let last = self
            .step
            .saturating_mul(steps as i128)
            .saturating_add(self.position);
        let end = (last >> 64) + self.filter.half as i128 + 1;
        (end - i128::from(self.next_input())).clamp(0, usize::MAX as i128) as usize
    }

    /// How many output samples can be pulled now, at the ratio in force.
    pub fn ready(&self) -> usize {
        // Positions before this one have all the input they need.
        let end = i128::from(self.next_input() - self.half()) * ONE;
        let span = end - self.position;
        if span <= 0 {
            return 0;
        }
        ((span + self.step - 1) / self.step) as usize
    }

    /// How many input samples can be pushed now. At least [`Settings::block`] once all
    /// output that is ready has been pulled.
    pub fn room(&self) -> usize {
        let most = self.filter.taps() + self.settings.block;
        most.saturating_sub(self.len - self.passed())
    }

    /// Takes the next input samples, and gives how many it took: all of them, unless
    /// there are more than [`Converter::room`]. A sample that is infinite or not a number
    /// is taken as 0.
    pub fn push(&mut self, input: &[f32]) -> usize {
        let count = input.len().min(self.room());
        if self.len + count > self.held.len() {
            let passed = self.passed();
            self.held.copy_within(passed..self.len, 0);
            self.first += passed as i64;
            self.len -= passed;
        }
        let free = &mut self.held[self.len..self.len + count];
        for (to, &x) in free.iter_mut().zip(input) {
            *to = if x.is_finite() { x } else { 0.0 };
        }
        self.len += count;
        count
    }

    /// Fills `out` from its start with the next output samples, as many as are ready, and
    /// gives how many those are. The rest of `out` is left alone.
    pub fn pull(&mut self, out: &mut [f32]) -> usize {
        let count = out.len().min(self.ready());
        if count == 0 {
            // Nothing is ready: the position may lie ahead of all the input held.
            return 0;
        }
        let out = &mut out[..count];
        if self.passes_through() {
            let from = (self.position().whole() - self.first) as usize;
            out.copy_from_slice(&self.held[from..from + count]);
            self.position += count as i128 * ONE;
        } else {
            for x in out {
                *x = self.value();
                self.position += self.step;
            }
        }
        count
    }

    /// Whether samples are now copied as they are: the rates are the same, there is no
    /// correction, and the position is on a sample. The delay is the filter's all the
    /// same, so the sound does not move when a correction sets in.
    ///
    /// After a correction the position usually stays between two samples. The filter then
    /// goes on, at less than half its cost, and the sound stays where it is.
    pub fn passes_through(&self) -> bool {
        self.step == ONE && self.position as u64 == 0
    }

    /// [`Converter::look_ahead`] as sample numbers count.
    fn half(&self) -> i64 {
        self.filter.half as i64
    }

    /// The number of the first input sample the next output sample needs.
    fn first_needed(&self) -> SampleNo {
        self.position().whole() - (self.half() - 1)
    }

    /// How many of the samples held no coming output needs.
    fn passed(&self) -> usize {
        (self.first_needed() - self.first).clamp(0, self.len as i64) as usize
    }

    /// The sound at the present position. The input for it must be there.
    fn value(&mut self) -> f32 {
        let from = (self.first_needed() - self.first) as usize;
        let sound = &self.held[from..from + self.filter.taps()];
        // The part of a sample: its top bits are the phase, the others the way to the
        // next phase.
        let part = self.position as u64;
        let phase = (part >> (64 - PHASE_BITS)) as usize;
        let rest = part << PHASE_BITS;
        if rest == 0 {
            return dot(sound, self.filter.row(phase + 1));
        }
        if self.factors_for != Some(part) {
            let rest = (rest as f64 / ONE_F) as f32;
            self.filter.between(phase, rest, &mut self.factors);
            self.factors_for = Some(part);
        }
        dot(sound, &self.factors)
    }
}

/// The sum of the products. Both have the same length, a multiple of [`LANES`].
fn dot(sound: &[f32], factors: &[f32]) -> f32 {
    let mut sums = [0.0f32; LANES];
    let lanes = sound
        .as_chunks::<LANES>()
        .0
        .iter()
        .zip(factors.as_chunks::<LANES>().0);
    for (xs, fs) in lanes {
        for ((sum, x), f) in sums.iter_mut().zip(xs).zip(fs) {
            *sum += x * f;
        }
    }
    sums.iter().sum()
}

/// `sin(πx)/(πx)`, and 1 at 0.
fn sinc(x: f64) -> f64 {
    let angle = PI * x;
    if angle.abs() < 1e-9 {
        1.0
    } else {
        angle.sin() / angle
    }
}

/// The modified Bessel function of the first kind of order 0, by its power series: the
/// sum of `((x/2)^k / k!)^2`. All terms are positive, so nothing cancels.
fn bessel_i0(x: f64) -> f64 {
    let quarter = x * x / 4.0;
    let (mut term, mut sum, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-17 {
        term *= quarter / (k * k);
        sum += term;
        k += 1.0;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound_bench::measure::steps::tone_faults;
    use idn_sound_bench::signal::tone;

    const PAIRS: [(u32, u32); 7] = [
        (44_100, 48_000),
        (48_000, 44_100),
        (96_000, 48_000),
        (48_000, 96_000),
        (96_000, 44_100),
        (44_100, 96_000),
        (48_000, 48_000),
    ];

    fn converter(in_rate: u32, out_rate: u32) -> Converter {
        Converter::new(in_rate, out_rate, Settings::default()).expect("a converter")
    }

    /// Pushes all of `input` in blocks, and pulls whatever is ready after each.
    fn stream(c: &mut Converter, input: &[f32], block: usize) -> Vec<f32> {
        let mut out = Vec::new();
        let mut some = [0.0; 300];
        for block in input.chunks(block) {
            assert_eq!(c.push(block), block.len());
            loop {
                let n = c.pull(&mut some);
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&some[..n]);
            }
        }
        out
    }

    #[test]
    fn the_bessel_function_has_its_known_values() {
        assert_eq!(bessel_i0(0.0), 1.0);
        assert!((bessel_i0(1.0) - 1.266_065_877_752_008).abs() < 1e-14);
        assert!((bessel_i0(10.0) / 2_815.716_628_466_254 - 1.0).abs() < 1e-13);
    }

    #[test]
    fn a_position_keeps_its_number_and_its_part() {
        let far = 1_800_000_000i64 * 96_000;
        for (whole, part) in [(0, 0.0), (5, 0.25), (-3, 0.75), (far, 0.5)] {
            let p = Position::new(whole, part);
            assert_eq!((p.whole(), p.part()), (whole, part));
        }
        assert_eq!(
            Position::new(far + 1, 0.25).since(Position::new(far, 0.5)),
            0.75
        );
        assert!(Position::new(-1, 0.9) < Position::new(0, 0.0));
        assert_eq!(Position::new(4, f64::NAN), Position::new(4, 0.0));
        assert_eq!(Position::new(4, 7.0).whole(), 4);
    }

    #[test]
    fn rates_that_make_no_sense_are_refused() {
        let new = |a, b| Converter::new(a, b, Settings::default()).is_some();
        assert!(!new(0, 48_000) && !new(48_000, 0) && !new(1, 48_000));
        assert!(new(8_000, 192_000));
        // Settings far out of range still make a converter that works.
        let odd = Settings {
            zero_crossings: 0,
            stop_db: f64::NAN,
            cutoff: Some(f64::NAN),
            block: 0,
        };
        let mut c = Converter::new(44_100, 48_000, odd).expect("a converter");
        let out = stream(&mut c, &[0.5; 100], 1);
        assert!((out[80] - 0.5).abs() < 0.05, "{}", out[80]);
    }

    #[test]
    fn the_delay_is_half_the_filters_span() {
        for (in_rate, out_rate, look_ahead) in [
            (44_100, 48_000, 64),
            (48_000, 96_000, 64),
            (48_000, 48_000, 64),
            (96_000, 48_000, 128),
            // 64 samples at 44.1 kHz, rounded up to a multiple of 4.
            (48_000, 44_100, 72),
            (96_000, 44_100, 140),
        ] {
            let mut c = converter(in_rate, out_rate);
            assert_eq!(c.look_ahead(), look_ahead);
            let samples = look_ahead as f64 * f64::from(out_rate) / f64::from(in_rate);
            assert!((c.delay_samples() - samples).abs() < 1e-9);
            let ns = look_ahead as f64 * 1e9 / f64::from(in_rate);
            assert!((c.delay_ns() as f64 - ns).abs() <= 0.5);
            // The delay in input samples stays; the output's samples lie further apart.
            c.set_correction(1_000.0);
            assert_eq!(c.look_ahead(), look_ahead);
            assert!((c.delay_samples() - samples / 1.001).abs() < 1e-6);
        }
    }

    #[test]
    fn what_is_needed_is_exactly_what_makes_it_ready() {
        for (in_rate, out_rate) in PAIRS {
            let mut c = converter(in_rate, out_rate);
            assert_eq!((c.ready(), c.needed(0)), (0, 0));
            // The first output comes with the first input.
            assert_eq!(c.needed(1), 1);
            let mut out = [0.0; 200];
            for (round, want) in [1, 7, 200, 64, 3, 128].into_iter().enumerate() {
                c.set_correction(400.0 * round as f64 - 900.0);
                let needed = c.needed(want);
                if needed > 0 {
                    c.push(&vec![0.0; needed - 1]);
                    assert!(c.ready() < want, "{in_rate} {out_rate} {want}");
                    c.push(&[0.0]);
                }
                assert!(c.ready() >= want, "{in_rate} {out_rate} {want}");
                assert_eq!(c.needed(want), 0);
                assert_eq!(c.pull(&mut out[..want]), want);
            }
        }
    }

    #[test]
    fn a_second_in_is_a_second_out() {
        let short = Settings {
            zero_crossings: 4,
            ..Settings::default()
        };
        for (in_rate, out_rate) in PAIRS {
            let mut c = Converter::new(in_rate, out_rate, short).expect("a converter");
            let out = stream(&mut c, &vec![0.0; in_rate as usize], 128);
            assert_eq!(out.len(), out_rate as usize);
            assert_eq!(c.next_input(), i64::from(in_rate));
            let ahead = Position::new(c.next_input(), 0.0).since(c.position());
            assert!((ahead - c.look_ahead() as f64).abs() < 1e-9);
        }
    }

    #[test]
    fn the_position_does_not_drift_over_ten_million_samples() {
        let mut c = converter(44_100, 48_000);
        let start = c.position();
        for _ in 0..10_000_000 {
            // What a pull does to the position for each sample.
            c.position += c.step;
        }
        assert!((c.position().since(start) - 9_187_500.0).abs() < 1e-6);
        // With a correction, too.
        let start = c.position();
        c.set_correction(100.0);
        for _ in 0..10_000_000 {
            c.position += c.step;
        }
        assert!((c.position().since(start) - 9_188_418.75).abs() < 1e-6);
    }

    #[test]
    fn the_block_size_changes_nothing() {
        let input = tone(44_100.0, 997.0, 0.5, 3_000);
        let whole = stream(&mut converter(44_100, 48_000), &input, 3_000);
        for block in [1, 37, 480] {
            let parts = stream(&mut converter(44_100, 48_000), &input, block);
            assert_eq!(parts, whole, "{block}");
        }
    }

    #[test]
    fn every_output_is_the_sound_at_its_position() {
        // The correction changes all the time, far more than in use.
        for (in_rate, out_rate) in PAIRS {
            let mut c = converter(in_rate, out_rate);
            let rate = f64::from(in_rate);
            let input = tone(rate, 997.0, 0.5, 4_000);
            assert_eq!(c.push(&input), 4_000);
            let corrections = [0.0, 50.0, 0.0, -1_000.0, 1_000.0, 20_000.0, -20_000.0];
            let edge = 2 * c.look_ahead() as i64;
            let mut out = [0.0];
            for i in 0.. {
                c.set_correction(corrections[i / 100 % corrections.len()]);
                let at = c.position();
                if c.pull(&mut out) == 0 {
                    break;
                }
                // Before this the filter still sees the silence before the start.
                if at.whole() < edge {
                    continue;
                }
                let seconds = at.since(Position::default()) / rate;
                let ideal = 0.5 * (2.0 * PI * 997.0 * seconds).sin();
                let off = (f64::from(out[0]) - ideal).abs();
                assert!(off < 3e-6, "{in_rate} {out_rate} {i}: off by {off}");
            }
        }
    }

    #[test]
    fn at_the_same_rate_samples_pass_unchanged_with_the_filters_delay() {
        let input = tone(48_000.0, 997.0, 0.5, 2_000);
        let mut c = converter(48_000, 48_000);
        assert!(c.passes_through());
        let out = stream(&mut c, &input, 128);
        assert_eq!(out.len(), 2_000);
        assert!(out[..64].iter().all(|&x| x == 0.0));
        assert_eq!(out[64..], input[..2_000 - 64]);

        // The filter puts the same sound at the same place.
        let mut filtered = converter(48_000, 48_000);
        filtered.push(&input);
        for (i, &through) in out.iter().enumerate().skip(200) {
            assert!(filtered.seek(Position::new(i as i64 - 64, 0.0)));
            assert!((filtered.value() - through).abs() < 3e-6, "{i}");
        }
    }

    #[test]
    fn a_correction_sets_in_and_ends_without_a_step() {
        let input = tone(48_000.0, 997.0, 0.5, 24_000);
        let mut c = converter(48_000, 48_000);
        let mut out = Vec::new();
        for (i, block) in input.chunks(4_000).enumerate() {
            c.set_correction([0.0, 50.0, 0.0, -100.0, 100.0, 0.0][i]);
            assert_eq!(c.passes_through(), i == 0);
            out.extend(stream(&mut c, block, 128));
        }
        let steady = &out[400..];
        let faults = tone_faults(steady, 48_000.0, 997.0, 480, 3e-4);
        assert!(faults.is_empty(), "{faults:?}");
    }

    #[test]
    fn a_seek_goes_where_it_says_or_nowhere() {
        let mut c = converter(48_000, 48_000);
        c.restart(1_000_000);
        assert_eq!(c.next_input(), 1_000_000);
        assert_eq!(c.position(), Position::new(1_000_000 - 64, 0.0));
        let ramp: Vec<f32> = (0..1_000).map(|i| i as f32).collect();
        c.push(&ramp);
        let mut out = [0.0; 3];
        assert!(c.seek(Position::new(1_000_500, 0.0)));
        assert_eq!(c.pull(&mut out), 3);
        assert_eq!(out, [500.0, 501.0, 502.0]);
        // Back again: the input is still there.
        assert!(c.seek(Position::new(1_000_100, 0.0)));
        assert_eq!(c.pull(&mut out), 3);
        assert_eq!(out, [100.0, 101.0, 102.0]);
        // Too far back: nothing changes.
        assert!(!c.seek(Position::new(900_000, 0.0)));
        assert_eq!(c.position(), Position::new(1_000_103, 0.0));
        // Far ahead: input is taken and passed over until the place is reached.
        assert!(c.seek(Position::new(1_100_000, 0.0)));
        assert_eq!((c.ready(), c.pull(&mut out)), (0, 0));
        let needed = c.needed(1);
        assert_eq!(needed, 100_000 + 65 - 1_000);
        let mut pushed = 0;
        while pushed < needed {
            let n = c.push(&vec![0.25; 1_000.min(needed - pushed)]);
            assert!(n > 0);
            pushed += n;
        }
        assert_eq!(c.ready(), 1);
        assert_eq!(c.pull(&mut out), 1);
        assert_eq!(out[0], 0.25);
    }

    #[test]
    fn a_full_converter_takes_no_more_until_it_is_pulled() {
        let mut c = converter(48_000, 44_100);
        assert!(c.room() >= Settings::default().block);
        let long = vec![0.1; 50_000];
        let took = c.push(&long);
        assert!((4_096..50_000).contains(&took));
        assert_eq!((c.room(), c.push(&long)), (0, 0));
        let mut out = vec![0.0; 50_000];
        assert!(c.pull(&mut out) > 3_000);
        assert!(c.room() >= Settings::default().block);
    }

    #[test]
    fn a_reset_converter_is_as_new() {
        let input = tone(44_100.0, 440.0, 0.5, 1_500);
        let mut c = converter(44_100, 48_000);
        let new = stream(&mut c, &input, 100);
        c.push(&[1.0; 77]);
        c.reset();
        assert_eq!(c.ready(), 0);
        assert_eq!(stream(&mut c, &input, 100), new);
        c.set_correction(80.0);
        let mut other = c.another();
        assert_eq!(other.correction(), 0.0);
        assert_eq!(stream(&mut other, &input, 100), new);
    }

    #[test]
    fn samples_that_are_not_numbers_count_as_silence() {
        let mut dirty = tone(44_100.0, 440.0, 0.5, 1_500);
        let mut clean = dirty.clone();
        let bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        for (i, x) in bad.into_iter().enumerate() {
            dirty[500 + i] = x;
            clean[500 + i] = 0.0;
        }
        let heard = stream(&mut converter(44_100, 48_000), &dirty, 64);
        assert!(heard.iter().all(|x| x.is_finite()));
        assert_eq!(heard, stream(&mut converter(44_100, 48_000), &clean, 64));
    }

    #[test]
    fn nothing_in_and_odd_corrections_do_no_harm() {
        let mut c = converter(48_000, 44_100);
        assert_eq!((c.push(&[]), c.pull(&mut [])), (0, 0));
        let mut out = [9.0; 4];
        assert_eq!(c.pull(&mut out), 0);
        assert_eq!(out, [9.0; 4]);
        c.set_correction(70.0);
        c.set_correction(f64::NAN);
        assert_eq!(c.correction(), 70.0);
        c.set_correction(f64::INFINITY);
        assert_eq!(c.correction(), MOST_CORRECTION_PPM);
        assert!(c.needed(usize::MAX) > 0);
    }
}
