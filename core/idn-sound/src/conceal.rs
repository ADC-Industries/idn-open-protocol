//! What is played when sound is missing.
//!
//! A reader must play now, whether the samples have arrived or not. Plain silence in
//! their place has a hard edge at each end and is heard as a click. So:
//!
//! - **A short gap is covered** ([`Conceal`]): the last period of the sound before the
//!   gap goes on, repeated at its own length. When the real sound is back, the two are
//!   cross-faded.
//! - **A longer gap fades to silence**, and the sound fades in when it is back.
//! - **Every gap is counted**, with its length ([`ConcealStats`]).
//!
//! Sound with no gap near is not touched: it leaves bit for bit as it came, with no
//! delay.
//!
//! This is for plain samples. A codec has its own way to cover a lost packet.
//!
//! # How the sound goes on
//!
//! At the start of a gap the last few milliseconds are compared with the sound one lag
//! earlier, for every lag between the shortest and the longest period. The lag with the
//! smallest difference wins: at that distance the sound repeats itself best, in height
//! and in slope. The search is done coarsely first, on averages of a few samples, and
//! then sample by sample near the best places. A parabola through the best three gives
//! the part of a sample.
//!
//! From there the past is read again, one lag back. Near the end of each lap the reading
//! is cross-faded to one lag further back, so laps join without a step. What the lag does
//! not explain (a slow drift, a small difference at the first sample) is added, so the
//! first sample goes on from the last real one.
//!
//! Sound with no period (noise, a single knock) takes the same way: the best lag is used,
//! however poor, and the small correction still joins it without a step.
//!
//! # Work
//!
//! All memory is taken by [`Conceal::new`]. A clean block costs one copy. A sample in a
//! gap costs 16 to 32 multiplications. The search at the start of a gap costs, with the
//! default settings, about 25 thousand multiplications at 48 kHz and 50 thousand at
//! 96 kHz, whatever the sound. It is done at most once in a fade's length
//! ([`ConcealSettings::fade_ms`]): a gap that starts sooner uses the lag already known.

use crate::ring::Reader;
use crate::time::SampleNo;
use std::f64::consts::PI;
use std::ops::Range;

/// The rate the coarse search is done at, about, in samples a second.
const COARSE_RATE: u32 = 12_000;
/// The coarse search gives the best place in each of this many parts of the range.
const PLACES: usize = 4;
/// How many samples a reading between two samples is worked out from.
const TAPS: usize = 16;
/// How many of these lie before the place that is read.
const TAPS_BEFORE: usize = TAPS / 2 - 1;
/// How many lie after it.
const TAPS_AFTER: usize = TAPS / 2;
/// The shortest lag in samples: room for the readings and for joining two laps.
const SHORTEST_LAG: usize = 40;
/// How long a difference at the first missing sample takes to fade, in milliseconds.
const SOFTEN_MS: f32 = 1.0;

/// How missing sound is covered. Times are in milliseconds.
///
/// A figure out of range is taken as the nearest that works.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ConcealSettings {
    /// How long a gap is covered before the sound has faded to silence (0.5 to 200). The
    /// first half is at full height, the second half fades.
    ///
    /// 10: gaps of up to 5 ms keep their level, and a repeated period is not yet heard
    /// as a buzz.
    pub conceal_ms: f32,
    /// How long the sound takes to come back after a gap (0.1 to 200): a cross-fade from
    /// what covered the gap, or a fade-in from silence.
    ///
    /// 2.5: slow enough not to click, short enough not to be heard as a fade.
    pub fade_ms: f32,
    /// How much past sound is kept to find the period in (2 to 200). What is longer than
    /// [`max_period_ms`](Self::max_period_ms) is the length that is compared, and that is
    /// never less than 1 ms.
    ///
    /// 25: a period of 20 ms, compared over 5 ms.
    pub history_ms: f32,
    /// The shortest period looked for (0.1 to 100, and never below 40 samples). A higher
    /// tone is found at a whole number of its periods.
    ///
    /// 2.5: a shorter piece, repeated, gives noise a pitch.
    pub min_period_ms: f32,
    /// The longest period looked for (up to 100).
    ///
    /// 20: tones down to 50 Hz.
    pub max_period_ms: f32,
}

impl Default for ConcealSettings {
    fn default() -> Self {
        Self {
            conceal_ms: 10.0,
            fade_ms: 2.5,
            history_ms: 25.0,
            min_period_ms: 2.5,
            max_period_ms: 20.0,
        }
    }
}

/// What was missing since the start or the last [`Conceal::reset`].
///
/// A gap is counted as faded out as soon as it reaches silence, and as concealed when it
/// ends before that. So the gap that is running may be in neither yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConcealStats {
    /// Gaps that were covered to their end.
    pub concealed: u64,
    /// Gaps that reached silence.
    pub faded_out: u64,
    /// All missing samples.
    pub missing_samples: u64,
    /// The longest gap in samples, the running one included.
    pub longest_missing_samples: u64,
    /// How often sound came back after a gap.
    pub returns: u64,
}

/// The settings in samples.
#[derive(Clone, Copy, Debug)]
struct Sizes {
    conceal: usize,
    fade: usize,
    soften: usize,
    lag_min: usize,
    lag_max: usize,
    /// How many of the last samples are compared.
    window: usize,
    /// How many samples make one of the coarse search.
    coarse: usize,
    /// How many past samples are kept.
    kept: usize,
}

impl Sizes {
    fn new(rate: u32, s: &ConcealSettings) -> Self {
        let rate = rate.clamp(8_000, 384_000);
        let samples = |ms: f32, low: f32, high: f32| {
            let ms = if ms.is_nan() {
                low
            } else {
                ms.clamp(low, high)
            };
            (f64::from(ms) * f64::from(rate) / 1_000.0).round() as usize
        };
        let coarse = ((rate + COARSE_RATE / 2) / COARSE_RATE).max(1) as usize;
        let soften = samples(SOFTEN_MS, SOFTEN_MS, SOFTEN_MS);
        let lag_min = samples(s.min_period_ms, 0.1, 100.0).max(SHORTEST_LAG);
        let lag_max = samples(s.max_period_ms, 0.1, 100.0).max(lag_min + 2 * coarse);
        let window = samples(s.history_ms, 2.0, 200.0)
            .saturating_sub(lag_max)
            .max(soften);
        Self {
            conceal: samples(s.conceal_ms, 0.5, 200.0).max(1),
            fade: samples(s.fade_ms, 0.1, 200.0).max(1),
            soften,
            lag_min,
            lag_max,
            window,
            coarse,
            // The longest lag, and behind it what is compared, or what the join of two
            // laps reads (up to half a window, and the taps).
            kept: lag_max + window.max(window / 2 + 2 * TAPS) + 2,
        }
    }
}

/// Where a channel is.
#[derive(Clone, Copy, Debug)]
enum State {
    /// The sound passes as it is.
    Whole,
    /// Samples are missing: this many so far, without those that lie before the sound's
    /// beginning, and whether the gap was counted as silent.
    Missing { length: u64, silent: bool },
    /// Sound is back since this many samples, and is not yet at its full height.
    Returning { done: usize },
}

/// Covers missing sound in one channel.
///
/// Give it every block a reader takes, in order, with what was missing in it. The state
/// goes on from block to block: how the sound is cut into blocks changes nothing.
///
/// Sound that covers a gap is made from what was heard before. So that it cannot live on
/// itself, the time covered adds up over gaps that are close together, until the sound is
/// silent. Two good samples pay back one covered sample.
///
/// A sample that is infinite or not a number counts as missing.
#[derive(Clone, Debug)]
pub struct Conceal {
    settings: ConcealSettings,
    sizes: Sizes,
    /// The last samples that were played, as a ring.
    kept: Box<[f32]>,
    /// The place of the oldest one, which is written next.
    at: usize,
    /// Whether any sound has arrived yet.
    heard: bool,
    /// The time covered lately, in half samples.
    spent: usize,
    /// How many samples ago the last search was.
    since_search: usize,
    state: State,
    tail: Tail,
    stats: ConcealStats,
}

impl Conceal {
    /// For one channel at `rate` Hz (8 to 384 kHz). Takes all the memory it will need.
    pub fn new(rate: u32, settings: ConcealSettings) -> Self {
        let sizes = Sizes::new(rate, &settings);
        Self {
            settings,
            sizes,
            kept: vec![0.0; sizes.kept].into_boxed_slice(),
            at: 0,
            heard: false,
            spent: 0,
            since_search: usize::MAX,
            state: State::Whole,
            tail: Tail::new(sizes),
            stats: ConcealStats::default(),
        }
    }

    /// The settings as given.
    pub fn settings(&self) -> ConcealSettings {
        self.settings
    }

    /// What was missing so far.
    pub fn stats(&self) -> ConcealStats {
        self.stats
    }

    /// How many of the `len` samples from number `first` on were never to come, for
    /// [`process_due`](Self::process_due): those before the first sound that `reader`'s ring
    /// was ever given, all of them while it has none.
    ///
    /// No delay goes back further before the beginning than the ring is long. Once sound was
    /// heard, that is a place by another clock: nothing is heard there, and that counts.
    pub fn never_due(&self, reader: &Reader, first: SampleNo, len: usize) -> usize {
        let held = reader.len() as i64;
        let far = (reader.first()).is_some_and(|n| n.saturating_sub(first) > held);
        match far && self.heard {
            true => 0,
            false => before(reader, first, len),
        }
    }

    /// Back to the start: the past and the counts are forgotten.
    pub fn reset(&mut self) {
        self.kept.fill(0.0);
        self.at = 0;
        self.heard = false;
        self.spent = 0;
        self.since_search = usize::MAX;
        self.state = State::Whole;
        self.tail.lag = self.sizes.lag_min as f64;
        self.stats = ConcealStats::default();
    }

    /// Goes on as `other` would, its counts too. Both must be made for the same rate with
    /// the same settings. Takes no memory.
    pub(crate) fn go_on_from(&mut self, other: &Self) {
        let Self {
            settings,
            sizes,
            kept,
            at,
            heard,
            spent,
            since_search,
            state,
            tail,
            stats,
        } = other;
        self.kept.copy_from_slice(kept);
        self.tail.go_on_from(tail);
        (self.settings, self.sizes) = (*settings, *sizes);
        (self.at, self.heard, self.spent) = (*at, *heard, *spent);
        (self.since_search, self.state, self.stats) = (*since_search, *state, *stats);
    }

    /// Says that the next sample does not follow the last one: the reader has moved to
    /// another place in the sound. The old sound goes on underneath and the new one is
    /// cross-faded in, as after a gap. Nothing is counted as missing.
    pub fn cut(&mut self) {
        match self.state {
            // The sound that is back will be faded in anyway.
            State::Missing { .. } => return,
            State::Whole => self.begin(false),
            State::Returning { .. } => self.begin(true),
        }
        self.state = State::Returning { done: 0 };
    }

    /// Covers what is missing in `block`, in place. `missing` are the missing stretches as
    /// places in the block, in order and not overlapping. What the block holds there does
    /// not matter. An empty slice says that all is there.
    pub fn process(&mut self, block: &mut [f32], missing: &[Range<usize>]) {
        self.process_due(block, missing, 0);
    }

    /// [`Conceal::process`] for a block of which the samples before the place `due` were
    /// never to come: they lie before the sound's beginning, and are not counted as missing.
    /// Until any sound was heard they are silence. After that (whoever plays it has gone back,
    /// to a longer delay) they are covered as a gap is.
    pub fn process_due(&mut self, block: &mut [f32], missing: &[Range<usize>], due: usize) {
        let whole = missing.is_empty() && matches!(self.state, State::Whole);
        if whole && block.iter().all(|x| x.is_finite()) {
            self.learn(block);
            return;
        }
        let mut ranges = missing.iter().peekable();
        for (i, x) in block.iter_mut().enumerate() {
            while ranges.peek().is_some_and(|r| r.end <= i) {
                ranges.next();
            }
            let gone = ranges.peek().is_some_and(|r| r.start <= i) || !x.is_finite();
            self.since_search = self.since_search.saturating_add(1);
            *x = if gone && i < due && !self.heard {
                // The sound that begins is faded in, as after a gap.
                self.tail.nothing();
                self.state = State::Returning { done: 0 };
                0.0
            } else if gone {
                self.absent(i >= due)
            } else {
                self.present(*x)
            };
            self.kept[self.at] = *x;
            self.at = (self.at + 1) % self.kept.len();
        }
    }

    /// [`Conceal::process`] for a block in which every sample is missing.
    pub fn process_all_missing(&mut self, block: &mut [f32]) {
        let all = 0..block.len();
        self.process(block, std::slice::from_ref(&all));
    }

    /// [`Conceal::process`] for a block in which nothing is missing.
    pub fn process_whole(&mut self, block: &mut [f32]) {
        self.process(block, &[]);
    }

    /// Notes a clean block. The same as [`Conceal::present`] for each sample, in one go.
    fn learn(&mut self, block: &[f32]) {
        if block.is_empty() {
            return;
        }
        self.heard = true;
        self.spent = self.spent.saturating_sub(block.len());
        self.since_search = self.since_search.saturating_add(block.len());
        let len = self.kept.len();
        let last = &block[block.len().saturating_sub(len)..];
        let (first, rest) = last.split_at(last.len().min(len - self.at));
        self.kept[self.at..self.at + first.len()].copy_from_slice(first);
        self.kept[..rest.len()].copy_from_slice(rest);
        self.at = (self.at + last.len()) % len;
    }

    /// What is played for a sample that is there.
    fn present(&mut self, x: f32) -> f32 {
        self.heard = true;
        self.spent = self.spent.saturating_sub(1);
        let done = match self.state {
            State::Whole => return x,
            State::Missing { length, silent } => {
                if length > 0 {
                    self.stats.returns += 1;
                    self.stats.concealed += u64::from(!silent);
                }
                1
            }
            State::Returning { done } => done + 1,
        };
        if done >= self.sizes.fade {
            self.state = State::Whole;
            return x;
        }
        self.state = State::Returning { done };
        let cover = self.tail.next(false);
        let back = smooth(done, self.sizes.fade);
        cover * (1.0 - back) + x * back
    }

    /// What is played for a sample that is missing. `counts`: it was to come.
    fn absent(&mut self, counts: bool) -> f32 {
        let (before, was_silent) = match self.state {
            State::Missing { length, silent } => (length, silent),
            State::Whole => {
                self.begin(false);
                (0, false)
            }
            State::Returning { .. } => {
                self.begin(true);
                (0, false)
            }
        };
        self.spent = (self.spent + 2).min(2 * self.sizes.conceal);
        let y = self.tail.next(true);
        let silent = was_silent || (counts && self.tail.is_over());
        if silent && !was_silent {
            self.stats.faded_out += 1;
        }
        let length = before + u64::from(counts);
        self.stats.missing_samples += u64::from(counts);
        self.stats.longest_missing_samples = self.stats.longest_missing_samples.max(length);
        self.state = State::Missing { length, silent };
        y
    }

    /// A gap starts. `returning`: the sound was not yet fully back from the last one.
    fn begin(&mut self, returning: bool) {
        let s = &self.sizes;
        if !self.heard {
            self.tail.nothing();
            return;
        }
        let used = self.spent.div_ceil(2);
        let least = if returning { s.soften } else { s.fade };
        let length = s.conceal.saturating_sub(used).max(least.min(s.conceal));
        let hold = (s.conceal / 2).saturating_sub(used);

        let (newer, older) = self.kept.split_at(self.at);
        self.tail.past[..older.len()].copy_from_slice(older);
        self.tail.past[older.len()..].copy_from_slice(newer);
        // Hardly any time left to cover: only the last sample is let down softly.
        let repeat = !(returning && used + s.soften >= s.conceal);
        let search = self.since_search >= s.fade;
        if self.tail.start(length, hold, repeat, search) {
            self.since_search = 0;
        }
    }
}

/// One lap of the repeated sound: the past, read a number of lags back.
#[derive(Clone, Copy, Debug)]
struct Lap {
    number: usize,
    /// How far back it reads, rounded up to whole samples.
    back: usize,
    /// The weights that read the part of a sample that was rounded.
    taps: [f32; TAPS],
}

impl Lap {
    fn new(number: usize, lag: f64) -> Self {
        let exact = number as f64 * lag;
        let back = exact.ceil();
        let part = back - exact;
        // A sinc under a rounded window.
        let weights: [f64; TAPS] = std::array::from_fn(|j| {
            let away = j as f64 - TAPS_BEFORE as f64 - part;
            if away.abs() >= TAPS_AFTER as f64 {
                return 0.0;
            }
            let angle = PI * away;
            let sinc = if angle.abs() < 1e-9 {
                1.0
            } else {
                angle.sin() / angle
            };
            let window = (angle / TAPS as f64).cos();
            sinc * window * window
        });
        let sum: f64 = weights.iter().sum();
        Self {
            number,
            back: back as usize,
            taps: weights.map(|w| (w / sum) as f32),
        }
    }

    /// The last sample after the past for which this lap has all it reads.
    fn last(&self) -> usize {
        self.back - TAPS_AFTER - 1
    }
}

/// The sound that goes on after the last sample that was heard.
#[derive(Clone, Debug)]
struct Tail {
    sizes: Sizes,
    /// What was heard before the gap, the newest last.
    past: Box<[f32]>,
    /// Averages of the past for the coarse search, the newest last.
    averages: Box<[f32]>,
    /// The highest sample of the past.
    peak: f32,
    /// The distance at which the past repeats itself, in samples.
    lag: f64,
    now: Lap,
    next: Lap,
    /// How many samples the change from one lap to the next takes.
    join: usize,
    /// How much the sound's middle rises from lap to lap.
    drift: f32,
    /// How far the first sample would be off.
    off: f32,
    /// Whether the past is repeated. If not, only `off` is played.
    repeat: bool,
    /// How many samples were given.
    given: usize,
    /// How many of them were for missing samples: only these fade the sound.
    faded: usize,
    /// How many missing samples are at full height.
    hold: usize,
    /// How many missing samples it takes to be silent.
    length: usize,
}

impl Tail {
    fn new(sizes: Sizes) -> Self {
        let lag = sizes.lag_min as f64;
        let now = Lap::new(1, lag);
        Self {
            sizes,
            past: vec![0.0; sizes.kept].into_boxed_slice(),
            averages: vec![0.0; sizes.kept / sizes.coarse].into_boxed_slice(),
            peak: 0.0,
            lag,
            now,
            next: now,
            join: 1,
            drift: 0.0,
            off: 0.0,
            repeat: false,
            given: 0,
            faded: 0,
            hold: 0,
            length: 0,
        }
    }

    /// The same as `other`, which is of the same sizes. Takes no memory.
    fn go_on_from(&mut self, other: &Self) {
        let mut past = std::mem::take(&mut self.past);
        let mut averages = std::mem::take(&mut self.averages);
        past.copy_from_slice(&other.past);
        averages.copy_from_slice(&other.averages);
        *self = Self {
            past,
            averages,
            ..*other
        };
    }

    /// There is no sound to go on with.
    fn nothing(&mut self) {
        self.peak = 0.0;
        self.faded = 0;
        self.length = 0;
    }

    /// Whether it has faded to silence.
    fn is_over(&self) -> bool {
        self.faded >= self.length
    }

    /// Goes on from `past`, which the caller has filled. Gives whether it searched.
    fn start(&mut self, length: usize, hold: usize, repeat: bool, search: bool) -> bool {
        self.length = length;
        self.hold = hold;
        self.repeat = repeat;
        self.given = 0;
        self.faded = 0;
        self.peak = self.past.iter().fold(0.0, |most, x| most.max(x.abs()));
        if self.peak == 0.0 {
            return false;
        }
        let end = self.past.len();
        let last = self.past[end - 1];
        if !repeat {
            self.off = last;
            return false;
        }
        if search {
            self.lag = self.find_lag();
        }
        self.join = (self.lag as usize / 4).min(self.sizes.window / 2);
        let len = self.sizes.window / 2;
        let back = (self.lag.round() as usize).min(self.sizes.lag_max);
        self.drift = mean(&self.past[end - len..]) - mean(&self.past[end - len - back..end - back]);
        self.now = Lap::new(1, self.lag);
        self.next = Lap::new(2, self.lag);
        self.off = last - self.read(&self.now, end - 1);
        search
    }

    /// The next sample. `missing`: it stands for a missing one, and the sound fades on.
    /// While the real sound is cross-faded in, the height stays.
    fn next(&mut self, missing: bool) -> f32 {
        if missing && !self.is_over() {
            self.faded += 1;
        }
        if self.is_over() || self.peak == 0.0 {
            return 0.0;
        }
        let k = self.given;
        self.given += 1;
        let mut y = if self.repeat { self.repeated(k) } else { 0.0 };
        if k < self.sizes.soften {
            y += self.off * (1.0 - smooth(k + 1, self.sizes.soften));
        }
        // Never louder than what was heard.
        y = y.clamp(-self.peak, self.peak);
        if self.faded > self.hold {
            y *= 1.0 - smooth(self.faded - self.hold, self.length - self.hold);
        }
        // Samples near the largest number there is can run over on the way.
        if y.is_finite() { y } else { 0.0 }
    }

    /// The repeated past, `k` samples after its end.
    fn repeated(&mut self, k: usize) -> f32 {
        if k > self.now.last() {
            self.now = self.next;
            self.next = Lap::new(self.now.number + 1, self.lag);
        }
        let at = self.past.len() + k;
        let y = self.read(&self.now, at);
        let join_from = self.now.last() - self.join;
        if k <= join_from {
            return y;
        }
        y + (self.read(&self.next, at) - y) * smooth(k - join_from, self.join)
    }

    /// What `lap` gives for the place `at`, counted from the start of the past.
    fn read(&self, lap: &Lap, at: usize) -> f32 {
        let first = at - lap.back - TAPS_BEFORE;
        let from = &self.past[first..first + TAPS];
        let y: f32 = from.iter().zip(&lap.taps).map(|(x, w)| x * w).sum();
        y + self.drift * lap.number as f32
    }

    /// The distance at which the end of the past looks most like what was before it.
    fn find_lag(&mut self) -> f64 {
        let s = self.sizes;
        let skip = self.past.len() % s.coarse;
        let groups = self.past[skip..].chunks_exact(s.coarse);
        for (average, group) in self.averages.iter_mut().zip(groups) {
            *average = mean(group);
        }
        // The best place in each part of the range.
        let (low, high) = (s.lag_min.div_ceil(s.coarse), s.lag_max / s.coarse);
        let mut places = [(f32::INFINITY, low); PLACES];
        for lag in low..=high {
            let off = unlike(&self.averages, s.window / s.coarse, lag);
            let place = &mut places[(lag - low) * PLACES / (high - low + 1)];
            if off < place.0 {
                *place = (off, lag);
            }
        }
        // Sample by sample round each.
        let (mut least, mut best) = (f32::INFINITY, s.lag_min);
        for (_, place) in places {
            let middle = place * s.coarse;
            let from = (middle - s.coarse).max(s.lag_min);
            for lag in from..=(middle + s.coarse).min(s.lag_max) {
                let off = unlike(&self.past, s.window, lag);
                if off < least {
                    (least, best) = (off, lag);
                }
            }
        }
        // The lowest point of the parabola through the best and its neighbours.
        let before = unlike(&self.past, s.window, best - 1);
        let after = unlike(&self.past, s.window, best + 1);
        let bend = before - 2.0 * least + after;
        let part = 0.5 * (before - after) / bend;
        if bend > 0.0 && part.is_finite() {
            best as f64 + f64::from(part.clamp(-0.5, 0.5))
        } else {
            best as f64
        }
    }
}

/// How far the last `len` samples are from those `lag` earlier: the sum of the squares.
fn unlike(buf: &[f32], len: usize, lag: usize) -> f32 {
    const LANES: usize = 8;
    let end = buf.len();
    let (a, a_rest) = buf[end - len..].as_chunks::<LANES>();
    let (b, b_rest) = buf[end - len - lag..end - lag].as_chunks::<LANES>();
    let rest = a_rest.iter().zip(b_rest);
    let rest: f32 = rest.map(|(x, y)| (x - y) * (x - y)).sum();
    // Side by side, so the compiler can do several at once.
    let mut sums = [0.0f32; LANES];
    for (a, b) in a.iter().zip(b) {
        for (sum, (x, y)) in sums.iter_mut().zip(a.iter().zip(b)) {
            *sum += (x - y) * (x - y);
        }
    }
    sums.iter().sum::<f32>() + rest
}

fn mean(buf: &[f32]) -> f32 {
    buf.iter().sum::<f32>() / buf.len() as f32
}

/// A rounded way from 0 to 1, `done` of `whole` steps along.
fn smooth(done: usize, whole: usize) -> f32 {
    let t = done as f32 / whole as f32;
    t * t * (3.0 - 2.0 * t)
}

/// How many of the `len` samples from number `first` on lie before the first sound that
/// ever arrived: all of them while none has.
pub(crate) fn before(reader: &Reader, first: SampleNo, len: usize) -> usize {
    reader.first().map_or(len, |n| {
        n.saturating_sub(first).clamp(0, len as i64) as usize
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound_bench::measure::level::{peak, rms};
    use idn_sound_bench::measure::steps::{largest_step, silences, tone_faults, tone_step};
    use idn_sound_bench::rng::Rng;
    use idn_sound_bench::signal::{multitone, noise, silence, tone, tone_from};

    const RATE: u32 = 48_000;
    /// The height of the test tones.
    const HIGH: f64 = 0.5;
    /// The defaults at 48 kHz, in samples.
    const CONCEAL: usize = 480;
    const FADE: usize = 120;

    fn new(rate: u32) -> Conceal {
        Conceal::new(rate, ConcealSettings::default())
    }

    /// Plays `sound` in blocks of `block`, with `gaps` missing from it.
    fn play(c: &mut Conceal, sound: &[f32], gaps: &[Range<usize>], block: usize) -> Vec<f32> {
        let mut out = sound.to_vec();
        for gap in gaps {
            out[gap.clone()].fill(0.0);
        }
        for (i, part) in out.chunks_mut(block).enumerate() {
            let (from, to) = (i * block, i * block + part.len());
            let missing: Vec<Range<usize>> = gaps
                .iter()
                .filter(|g| g.start < to && g.end > from)
                .map(|g| g.start.max(from) - from..g.end.min(to) - from)
                .collect();
            c.process(part, &missing);
        }
        out
    }

    /// The same with one gap, at the default settings.
    fn play_one(rate: u32, sound: &[f32], gap: &Range<usize>, block: usize) -> Vec<f32> {
        play(&mut new(rate), sound, std::slice::from_ref(gap), block)
    }

    fn step(buf: &[f32]) -> f64 {
        largest_step(buf).map_or(0.0, |s| s.size)
    }

    /// The largest step a fade of `len` samples adds to a sound of the height `HIGH`.
    fn fade_step(len: usize) -> f64 {
        1.5 * HIGH / len as f64
    }

    fn furthest(a: &[f32], b: &[f32]) -> f64 {
        a.iter()
            .zip(b)
            .map(|(x, y)| f64::from((x - y).abs()))
            .fold(0.0, f64::max)
    }

    #[test]
    fn clean_sound_passes_bit_for_bit() {
        for rate in [44_100, 48_000, 96_000] {
            let mut sound = noise(&mut Rng::new(1), 1.0, 5_000);
            sound.extend(tone(f64::from(rate), 440.0, HIGH, 5_000));
            sound[17] = -0.0;
            for block in [16, 48, 128, 5_001] {
                let mut c = new(rate);
                let out = play(&mut c, &sound, &[], block);
                assert!(
                    out.iter()
                        .zip(&sound)
                        .all(|(a, b)| a.to_bits() == b.to_bits())
                );
                assert_eq!(c.stats(), ConcealStats::default());
            }
        }
    }

    #[test]
    fn a_short_gap_in_a_steady_tone_is_the_tone_itself() {
        for rate in [44_100u32, 48_000, 96_000] {
            let r = f64::from(rate);
            for hz in [100.0, 440.0, 1_000.0, 5_000.0] {
                let sound = tone(r, hz, HIGH, rate as usize / 12);
                for ms in [1, 3, 5] {
                    let len = rate as usize * ms / 1_000;
                    // At the edge of a block of 64, and inside one.
                    let edge = rate as usize / 32 / 64 * 64;
                    for start in [edge, edge + 29] {
                        let gap = start..start + len;
                        let out = play_one(rate, &sound, &gap, 64);
                        let name = format!("{rate} {hz} {ms} {start}");
                        // Within 1 % of the tone's height, everywhere.
                        let off = furthest(&out, &sound);
                        assert!(off < 0.01 * HIGH, "{name}: off by {off}");
                        let level = rms(&out[gap.clone()]) / rms(&sound[gap]);
                        assert!((level - 1.0).abs() < 0.01, "{name}: level {level}");
                        // No jump of 2 % of its height.
                        let faults = tone_faults(&out, r, hz, rate as usize / 250, 0.02 * HIGH);
                        assert!(faults.is_empty(), "{name}: {faults:?}");
                        assert!(silences(&out, 1e-3, 10).is_empty(), "{name}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_short_gap_in_two_tones_is_the_two_tones() {
        for rate in [44_100u32, 48_000, 96_000] {
            for pair in [[400.0, 1_000.0], [300.0, 1_100.0]] {
                let sound = multitone(f64::from(rate), &pair, HIGH / 2.0, rate as usize / 12);
                for ms in [1, 3, 5] {
                    let start = rate as usize / 31;
                    let gap = start..start + rate as usize * ms / 1_000;
                    let out = play_one(rate, &sound, &gap, 64);
                    let off = furthest(&out, &sound);
                    assert!(off < 0.02 * HIGH, "{rate} {pair:?} {ms}: off by {off}");
                }
            }
        }
    }

    #[test]
    fn a_long_gap_fades_to_silence_and_the_sound_fades_back_in() {
        let sound = tone(48_000.0, 440.0, HIGH, 6_000);
        let gap = 1_510..1_510 + 2_400;
        let mut c = new(RATE);
        let out = play(&mut c, &sound, std::slice::from_ref(&gap), 64);
        let most = tone_step(48_000.0, 440.0, HIGH) + fade_step(FADE);
        assert!(step(&out) <= most, "{} {most}", step(&out));
        // Silent after 10 ms, and not much sooner.
        let silent = gap.start + CONCEAL - 1;
        assert!(out[silent..gap.end].iter().all(|x| *x == 0.0));
        assert!(silences(&out, 1e-3, 240)[0].start > silent - 48);
        // It falls all the way: a cycle at a time.
        let heights: Vec<f64> = out[gap.start..silent]
            .as_chunks::<110>()
            .0
            .iter()
            .map(|part| peak(part))
            .collect();
        assert!(
            heights.windows(2).all(|h| h[1] <= h[0] * 1.02),
            "{heights:?}"
        );
        assert!(heights[0] > 0.98 * HIGH && heights[3] < 0.6 * HIGH);
        // Back in 2.5 ms, and from then on the sound itself.
        assert!(f64::from(out[gap.end].abs()) < 0.01 * HIGH);
        assert_eq!(out[gap.end + FADE - 1..], sound[gap.end + FADE - 1..]);
        assert_eq!(out[..gap.start], sound[..gap.start]);
        assert_eq!((c.stats().concealed, c.stats().faded_out), (0, 1));
    }

    #[test]
    fn how_the_sound_is_cut_into_blocks_changes_nothing() {
        let mut sound = tone(48_000.0, 313.0, HIGH, 6_000);
        for (x, n) in sound.iter_mut().zip(noise(&mut Rng::new(5), 0.1, 6_000)) {
            *x += n;
        }
        sound[5_555] = f32::NAN;
        let gaps = [1_000..1_300, 1_350..1_400, 1_410..1_411, 2_500..4_000];
        let mut whole = new(RATE);
        let want = play(&mut whole, &sound, &gaps, 6_000);
        for block in [1, 17, 32, 128, 2_000] {
            let mut c = new(RATE);
            assert_eq!(play(&mut c, &sound, &gaps, block), want, "{block}");
            assert_eq!(c.stats(), whole.stats(), "{block}");
        }
    }

    #[test]
    fn noise_goes_on_without_a_step_and_fades_out() {
        for seed in 0..12 {
            let sound = noise(&mut Rng::new(seed), HIGH, 5_000);
            let own = step(&sound);
            let gap = 1_500..2_700;
            let out = play_one(RATE, &sound, &gap, 64);
            let first = step(&out[gap.start - 1..=gap.start]);
            assert!(first <= own, "{seed}: {first} {own}");
            assert!(step(&out) <= 1.1 * own, "{seed}: {} {own}", step(&out));
            let level = rms(&out[gap.start..gap.start + 240]) / rms(&sound);
            assert!((0.7..1.3).contains(&level), "{seed}: {level}");
            assert!(out[gap.start + CONCEAL..gap.end].iter().all(|x| *x == 0.0));
        }
    }

    #[test]
    fn a_very_low_tone_and_a_constant_go_on_without_a_step() {
        for hz in [5.0, 20.0, 30.0, 45.0] {
            for phase in 0..8 {
                let sound = tone_from(48_000.0, hz, HIGH, f64::from(phase) * 0.8, 5_000);
                let out = play_one(RATE, &sound, &(1_500..3_900), 64);
                // A fade is steeper than such a tone: allow for one and a half of them.
                let most = tone_step(48_000.0, hz, HIGH) + 1.5 * fade_step(FADE);
                assert!(step(&out) <= most, "{hz} {phase}: {} {most}", step(&out));
                assert!(out[1_500 + CONCEAL..3_900].iter().all(|x| *x == 0.0));
            }
        }
        let still = vec![0.25f32; 3_000];
        let out = play_one(RATE, &still, &(1_500..1_740), 64);
        assert!(furthest(&out, &still) < 1e-5);
    }

    #[test]
    fn a_gap_at_the_very_start_is_silence_and_then_a_fade_in() {
        let sound = tone_from(48_000.0, 440.0, HIGH, 1.0, 3_000);
        let mut c = new(RATE);
        let out = play(&mut c, &sound, std::slice::from_ref(&(0..100)), 64);
        assert!(out[..100].iter().all(|x| *x == 0.0));
        assert!(step(&out) <= tone_step(48_000.0, 440.0, HIGH) + fade_step(FADE));
        assert_eq!(out[100 + FADE - 1..], sound[100 + FADE - 1..]);
        assert_eq!(
            c.stats(),
            ConcealStats {
                concealed: 0,
                faded_out: 1,
                missing_samples: 100,
                longest_missing_samples: 100,
                returns: 1,
            }
        );
    }

    /// Silence before the sound begins is not missing sound. What is missing from there
    /// on is, also when none of it was heard yet.
    #[test]
    fn what_lies_before_the_sound_is_not_missing() {
        let sound = tone_from(48_000.0, 440.0, HIGH, 1.0, 3_000);
        let mut c = new(RATE);
        // 100 samples before the beginning, in two blocks, and 20 lost right after it.
        let mut out = sound.clone();
        c.process_due(&mut out[..64], std::slice::from_ref(&(0..64)), 64);
        assert_eq!(c.stats(), ConcealStats::default());
        c.process_due(&mut out[64..], std::slice::from_ref(&(0..56)), 36);
        assert!(out[..120].iter().all(|x| *x == 0.0));
        assert_eq!(out[120 + FADE - 1..], sound[120 + FADE - 1..]);
        let stats = c.stats();
        assert_eq!((stats.missing_samples, stats.faded_out), (20, 1));
        assert_eq!(stats.longest_missing_samples, 20);
        // Nor does it count once sound was heard: it is covered. What is missing after it does.
        c.process_due(&mut [0.0; 10], std::slice::from_ref(&(0..10)), 10);
        assert_eq!(c.stats(), stats);
        c.process(&mut [0.0; 10], std::slice::from_ref(&(0..10)));
        assert_eq!(c.stats().missing_samples, 30);
    }

    #[test]
    fn silence_before_a_gap_stays_silence() {
        // The tone is longer ago than what is kept.
        let mut sound = tone(48_000.0, 440.0, HIGH, 1_000);
        sound.extend(silence(3_000));
        let out = play_one(RATE, &sound, &(2_500..3_000), 64);
        assert!(out[1_000..].iter().all(|x| *x == 0.0));
    }

    #[test]
    fn many_short_gaps_in_a_row_fall_silent() {
        let sound = tone(48_000.0, 440.0, HIGH, 9_000);
        // 1 ms missing, then 8 good samples, again and again.
        let gaps: Vec<Range<usize>> = (1_500..8_000).step_by(56).map(|i| i..i + 48).collect();
        let end = gaps.last().map_or(0, |g| g.end);
        let mut c = new(RATE);
        let out = play(&mut c, &sound, &gaps, 32);
        assert!(step(&out) <= tone_step(48_000.0, 440.0, HIGH) + fade_step(FADE));
        // 20 ms on, only what comes in with the 8 good samples is left.
        let left = peak(&out[1_500 + 2 * CONCEAL..end]);
        assert!(left < 0.05 * HIGH, "{left}");
        assert_eq!(c.stats().returns, gaps.len() as u64);
        assert!(c.stats().faded_out > c.stats().concealed);
        assert_eq!(out[end + FADE..], sound[end + FADE..]);
    }

    #[test]
    fn a_second_gap_while_the_sound_is_coming_back_makes_no_step() {
        let sound = tone(48_000.0, 440.0, HIGH, 5_000);
        for between in [1, 10, 60, 119, 120, 300] {
            let second = 1_620 + between;
            let gaps = [1_500..1_620, second..second + 120];
            let out = play(&mut new(RATE), &sound, &gaps, 64);
            let most = tone_step(48_000.0, 440.0, HIGH) + fade_step(FADE);
            assert!(step(&out) <= most, "{between}: {} {most}", step(&out));
        }
    }

    #[test]
    fn a_sample_that_is_no_number_counts_as_missing() {
        let sound = tone(48_000.0, 440.0, HIGH, 3_000);
        let mut broken = sound.clone();
        broken[1_500] = f32::NAN;
        broken[1_501] = f32::INFINITY;
        broken[1_502] = f32::NEG_INFINITY;
        let mut c = new(RATE);
        let out = play(&mut c, &broken, &[], 64);
        assert_eq!(out, play_one(RATE, &sound, &(1_500..1_503), 64));
        assert!(furthest(&out, &sound) < 0.01 * HIGH);
        assert_eq!(c.stats().concealed, 1);
        assert_eq!(c.stats().missing_samples, 3);
    }

    #[test]
    fn every_gap_is_counted_with_its_length() {
        let sound = tone(48_000.0, 440.0, HIGH, 20_000);
        let gaps = [2_000..2_048, 5_000..7_400, 10_000..10_240, 15_000..15_480];
        let mut c = new(RATE);
        play(&mut c, &sound, &gaps, 32);
        assert_eq!(
            c.stats(),
            ConcealStats {
                concealed: 2,
                // The last is silent at its last sample only, and counts too.
                faded_out: 2,
                missing_samples: 48 + 2_400 + 240 + 480,
                longest_missing_samples: 2_400,
                returns: 4,
            }
        );
        // A gap that is still running counts with what it has so far.
        c.process_all_missing(&mut [0.0; 100]);
        assert_eq!(c.stats().missing_samples, 3_268);
        assert_eq!((c.stats().concealed, c.stats().returns), (2, 4));
        c.process_whole(&mut [0.0; 1]);
        assert_eq!((c.stats().concealed, c.stats().returns), (3, 5));
    }

    #[test]
    fn a_whole_and_a_missing_block_are_the_same_with_ranges() {
        let sound = tone(48_000.0, 440.0, HIGH, 3_200);
        let gap = 1_600..1_760;
        let want = play_one(RATE, &sound, &gap, 32);
        let mut c = new(RATE);
        let mut out = sound.clone();
        for (i, block) in out.chunks_mut(32).enumerate() {
            if gap.contains(&(i * 32)) {
                // What a missing block holds does not matter.
                block.fill(9.0);
                c.process_all_missing(block);
            } else {
                c.process_whole(block);
            }
        }
        assert_eq!(out, want);
    }

    #[test]
    fn after_a_reset_it_is_as_new() {
        let sound = tone(48_000.0, 313.0, HIGH, 4_000);
        let gaps = [0..50, 700..1_000, 1_020..3_000];
        let want = play(&mut new(RATE), &sound, &gaps, 64);
        let mut c = new(RATE);
        play(&mut c, &noise(&mut Rng::new(3), 1.0, 3_000), &gaps, 64);
        c.reset();
        assert_eq!(c.stats(), ConcealStats::default());
        assert_eq!(play(&mut c, &sound, &gaps, 64), want);
    }

    #[test]
    fn odd_settings_and_rates_are_made_to_work() {
        let odd = |conceal_ms, fade_ms, history_ms, min_period_ms, max_period_ms| ConcealSettings {
            conceal_ms,
            fade_ms,
            history_ms,
            min_period_ms,
            max_period_ms,
        };
        let sound = noise(&mut Rng::new(9), 1.0, 6_000);
        let gaps = [
            3..40,
            700..701,
            703..704,
            1_500..1_900,
            1_903..2_000,
            3_000..5_000,
        ];
        for settings in [
            odd(0.0, 0.0, 0.0, 0.0, 0.0),
            odd(f32::NAN, f32::NAN, f32::NAN, f32::NAN, f32::NAN),
            odd(-1.0, 1e9, 5.0, 50.0, 1.0),
            odd(60.0, 5.0, 12.0, 3.0, 9.0),
            odd(200.0, 0.1, 30.0, 20.0, 20.0),
        ] {
            for rate in [0, 8_000, 44_100, 96_000] {
                let mut c = Conceal::new(rate, settings);
                let out = play(&mut c, &sound, &gaps, 64);
                assert!(peak(&out) <= 1.000_001, "{rate} {settings:?}");
                assert!(out.iter().all(|x| x.is_finite()));
                assert_eq!(c.stats().returns, 6);
            }
        }
        // The largest numbers there are run over, and still give numbers.
        let huge = noise(&mut Rng::new(9), f64::from(f32::MAX), 6_000);
        let out = play(&mut new(RATE), &huge, &gaps, 64);
        assert!(out.iter().all(|x| x.is_finite()));
    }
}
