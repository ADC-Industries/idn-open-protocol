//! Noise reduction with little delay ([`LowDelay`]): steady noise (fans, hum, hiss) turned
//! down in short overlapping frames, 5.33 ms late, where the speech network of
//! `denoise` takes 20 ms. No network and no voice detection.
//!
//! **The noise.** Each frequency's floor is the least its smoothed level (45 ms) has been
//! in the last 0.75 to 1 s, made a mean by [`LEAST_TO_MEAN`]. Sound is taken as present there as
//! far as the level stands over that floor: from 2 to 4 times it (power, smoothed over
//! 45 ms), or from 5 to 10 times (smoothed over 2 ms), the more of the two, smoothed over
//! the neighbouring frequencies and over time (2 ms coming, 13 ms going). The noise follows
//! the frame's level with a time of 250 ms where nothing is present, and stands still where
//! something is: `noise += (1 − present) · 1.33/250 · (level − noise)`, a level counted as
//! at most 4 times the noise. So that a held sound isn't taken for a new floor:
//! - a floor is at most 5 times the middle one of the 17 frequencies around it: what stands
//!   out from them (a tone that stands alone, a whistle) stays present however long it
//!   lasts. Below
//!   400 Hz what was noise already stays noise (hum, there from the start): there a floor
//!   may always be 2 times the noise;
//! - a floor is at most 16 times (12 dB) the noise; while it would be more, the noise goes
//!   up by 6 dB a second. A fan speeding up by up to 12 dB is followed in about a second; a
//!   vowel or chord that stands higher is not taken for one at once, but is after 2 to 3 s
//!   (below);
//! - a floor is at most 2 times the noise found between a held sound's harmonics. A long look
//!   (85 ms of the sound, its frequencies 11.7 Hz apart, a new one every 85 ms; beside the
//!   frames, so nothing comes out later for it) shows the places between them, where the
//!   noise is still alone: at each frequency the least of what the long look holds within
//!   280 Hz of it, each taken with its three neighbours on either side, followed over about
//!   0.7 s, and made a mean by [`VALLEY_TO_MEAN`]. A sung vowel, a violin, an organ's chord
//!   keep their floor at the noise so, however long they last; in noise alone it is the
//!   noise itself and holds nothing down.
//!
//! **The gain.** The sound's strength against the noise is a mix of the last frame's
//! cleaned power (98.5 %, so over about 90 ms) and what this frame has over the noise
//! (1.5 %); a frame far over it (7 times) counts at once, so a consonant's start isn't
//! dulled. From that ratio `r` the gain is `r / (1 + r)`, smoothed over the neighbouring
//! frequencies where nothing stands out, and no less than the amount's floor.
//!
//! **A learned room** ([`LowDelay::learn_start`], [`Print`]): with a print set the noise is
//! the print, times one factor for all frequencies that follows the room's level by 3 dB a
//! second, up to 6 dB either way. Steady tones in it (a whistle) are noise then, and
//! everything else, however long it lasts, is sound.
//!
//! What it doesn't do without a learned room: a held sound with no places between its
//! harmonics (many notes at once whose harmonics lie closer than about 70 Hz to each other
//! everywhere, a note bent far and fast, a cymbal, applause, a pad) is a broad steady sound
//! as the noise is: the noise creeps up to it and it is turned down by the full amount after
//! 2 to 3 s. A low note already sounding when it is switched on is taken for hum until it
//! ends. Beside a tone that stays, some of the noise around it comes back. With a learned
//! room none of this holds: learn the room where it is used on music.
//!
//! A frame is 256 samples at 48 kHz, a new one every 64. (Half as long would halve the
//! delay, with its frequencies 375 Hz apart: a voice's harmonics and the noise between
//! them fall together, and hum with the voice's lowest notes.) At another rate the frame is
//! as long in time, so the delay and the sound are the same.

use crate::fft::Fft;
use std::sync::Arc;

/// The delay at 48 kHz, in samples: one frame (5.33 ms). At any rate: [`latency`].
pub const LATENCY: usize = 256;

/// New frames a second (at 44.1 kHz a little fewer: the step is whole samples).
const FRAMES_PER_S: u32 = 750;
/// Frames that overlap at any moment (75 %).
const OVERLAP: usize = 4;

/// The most a frequency is turned down, dB (at amount 100).
pub const REDUCTION_DB: f32 = 24.0;
/// Frames an amount's change from one end to the other takes (11 ms).
const AMOUNT_FRAMES: f32 = 8.0;

/// How fast the level the noise is read from follows, a frame (about 45 ms).
const SLOW: f32 = 0.03;
/// How fast the level the gain is read from follows, a frame (about 2 ms).
const FAST: f32 = 0.4;

/// Frames before the slow level is taken as one (32 ms).
const SETTLE: u32 = 24;
/// Frames listened to before anything is turned down (0.25 s): speech in the first moment
/// was taken for noise otherwise.
const LEARN: u32 = 188;
/// The least level is looked for over this part and this many before it, each of this many
/// frames (0.25 s).
const PARTS: usize = 3;
const PART_FRAMES: u32 = 188;
/// The floors are worked out from the least levels every this many frames (21 ms).
const FLOOR_EVERY: u32 = 16;

/// The noise's mean against the least its smoothed level has been.
const LEAST_TO_MEAN: f32 = 1.45;

/// Sound is present from the first of these to the second, times the floor (power): of the
/// slow level, and of the fast one.
const PRESENT_SLOW: (f32, f32) = (2.0, 4.0);
const PRESENT_FAST: (f32, f32) = (5.0, 10.0);
/// How fast sound is taken as present (about 2 ms) and as gone (13 ms), a frame.
const COMES: f32 = 0.5;
const GOES: f32 = 0.1;
/// How fast the noise follows the level where no sound is, a frame (250 ms), and the most a
/// level counts as, times the noise (one loud frame isn't noise).
const FOLLOW: f32 = 1.0 / 188.0;
const COUNTS: f32 = 4.0;

/// Noise is broad: a floor isn't taken as higher than this many times (power) the
/// middle one of those around it, this many on either side. A steady tone that stands
/// alone (a whistle) is so kept; a note whose harmonics fill half of them is not.
const STANDS_OUT: f32 = 5.0;
const AROUND: usize = 8;
/// Below this, Hz, a tone that stands out and is noise already (hum) stays noise: its floor
/// may be this many times the noise.
const HUM_BELOW_HZ: f32 = 400.0;
const HUM_RISE: f32 = 2.0;
/// A floor over this many times the noise (12 dB) isn't taken at once: the noise goes up by
/// this much each time floors are worked out (6 dB a second).
const FAR: f32 = 16.0;
const CREEP: f32 = 1.0299;

/// The long look (this module's docs): this many frames' lengths of the sound (85 ms), its
/// frequencies as many times closer together (11.7 Hz), begun every this many frames (85 ms).
const LONG: usize = 16;
const LONG_EVERY: u32 = 64;
/// A place between a note's harmonics is looked for this many of its frequencies either
/// side (280 Hz), each taken with this many next to it on either side.
const VALLEY_AROUND: usize = 24;
const VALLEY_WIDE: usize = 3;
/// How fast the level found there follows from look to look (about 0.7 s), and the noise's
/// mean against it (the least of many is less than their mean: in white noise 0.31 of it).
const VALLEY_FOLLOW: f32 = 0.12;
const VALLEY_TO_MEAN: f32 = 3.2;
/// A floor isn't taken as higher than this many times the noise found between the
/// harmonics.
const VALLEY_OVER: f32 = 2.0;

/// The last frame's cleaned power's part in the sound's strength against the noise.
const STAYS: f32 = 0.985;
/// What is this many times over the noise, besides it, counts at once.
const ONSET: f32 = 6.0;

/// The most a room's level is taken as over or under its print (power: 6 dB), and the most
/// that moves each time (3 dB a second).
const ROOM: f32 = 4.0;
const ROOM_STEP: f32 = 1.0149;
/// The least time a room is learned from, in frames (0.5 s).
const LEARN_LEAST: u32 = 375;

/// No noise is taken as less than this (about −120 dBFS over all frequencies).
const LEAST_NOISE: f32 = 1e-10;
/// Below this mean power (−120 dBFS) a frame says nothing of the noise.
const SILENT: f32 = 1e-12;
/// No sample is taken as louder than this.
const LOUDEST: f32 = 1e6;

/// Samples between frames at `rate`.
fn step_at(rate: u32) -> usize {
    ((rate + FRAMES_PER_S / 2) / FRAMES_PER_S).max(16) as usize
}

/// The delay a [`LowDelay`] adds at `rate`, in samples: 5.33 ms at 48 and 96 kHz, 5.35 at
/// 44.1.
pub fn latency(rate: u32) -> usize {
    OVERLAP * step_at(rate)
}

/// The mean of `x` at `k` and next to it: one frequency alone jumps about.
fn with_next(x: &[f32], k: usize) -> f32 {
    0.25 * x[k.saturating_sub(1)] + 0.5 * x[k] + 0.25 * x[(k + 1).min(x.len() - 1)]
}

/// A room's noise as learned ([`LowDelay::learn_stop`]): its mean level at each frequency.
/// It works at every rate: read at another one, it is spread over that rate's frequencies
/// (above the highest it was learned with, the last level). A copy shares the levels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Print {
    rate: u32,
    /// How far each frequency's power, over the frame's length squared, is below
    /// [`Print::TOP_DB`], in half dB.
    levels: Arc<[u8]>,
}

impl Print {
    /// The highest level kept (a hum of −20 dBFS); the lowest is 127.5 dB below.
    const TOP_DB: f32 = -30.0;

    fn new(rate: u32, power: impl Iterator<Item = f32>, len: usize) -> Print {
        let full = (len * len) as f32;
        let level = |p: f32| {
            let db = 10.0 * (p / full).max(1e-30).log10();
            ((Self::TOP_DB - db) * 2.0).round().clamp(0.0, 255.0) as u8
        };
        Print {
            rate,
            levels: power.map(level).collect(),
        }
    }

    /// The power at `hz` for frames of `len` samples.
    fn power(&self, hz: f32, len: usize) -> f32 {
        let last = self.levels.len() - 1;
        let at = hz * (2 * last) as f32 / self.rate as f32;
        let below = (at as usize).min(last);
        let (a, b) = (self.levels[below], self.levels[(below + 1).min(last)]);
        let part = (at - below as f32).clamp(0.0, 1.0);
        let down = f32::from(a) + (f32::from(b) - f32::from(a)) * part;
        10f32.powf((Self::TOP_DB - down / 2.0) / 10.0) * (len * len) as f32
    }

    /// The mean of the two (a stereo pair's sides, learned at one rate).
    pub fn with(&self, other: &Print) -> Print {
        let len = OVERLAP * step_at(self.rate);
        let hz = |k: usize| k as f32 * self.rate as f32 / (2 * (self.levels.len() - 1)) as f32;
        let both = (0..self.levels.len())
            .map(|k| 0.5 * (self.power(hz(k), len) + other.power(hz(k), len)));
        Print::new(self.rate, both, len)
    }

    /// To be kept: the rate (4 bytes, the lowest first), then a byte for each frequency
    /// (129 at 44.1 and 48 kHz, 257 at 96).
    pub fn to_bytes(&self) -> Vec<u8> {
        [&self.rate.to_le_bytes()[..], &self.levels[..]].concat()
    }

    /// Back from [`Print::to_bytes`]; `None` for what isn't one.
    pub fn from_bytes(b: &[u8]) -> Option<Print> {
        let (rate, levels) = b.split_first_chunk::<4>()?;
        let rate = u32::from_le_bytes(*rate);
        let whole = levels.len() > 1 && (levels.len() - 1).is_power_of_two();
        ((8_000..=384_000).contains(&rate) && whole && levels.len() <= 4097).then(|| Print {
            rate,
            levels: levels.into(),
        })
    }
}

/// One mono signal's noise reduction. Its output is its input [`LowDelay::latency`] samples
/// late. All its memory is taken when it is made.
#[derive(Clone)]
pub struct LowDelay {
    rate: u32,
    /// Samples between frames, and where in one it began ([`LowDelay::placed`]).
    step: usize,
    place: usize,
    fft: Fft,
    /// The square root of a Hann window, before and after: with four frames over each
    /// other their squares add up to 2.
    window: Vec<f32>,
    /// The last frame's worth of input, and how much of its newest step is in.
    input: Vec<f32>,
    at: usize,
    /// The frames added up so far, and the step of it that is done, going out.
    sum: Vec<f32>,
    ready: Vec<f32>,
    /// A frame in work.
    re: Vec<f32>,
    im: Vec<f32>,
    /// Per frequency: the frame's power, the same with its neighbours', and that smoothed
    /// for the noise and for the gain.
    power: Vec<f32>,
    level: Vec<f32>,
    slow: Vec<f32>,
    fast: Vec<f32>,
    /// The least `slow` in this part of the time looked back over, in each part before
    /// (one after another), and in all.
    least_now: Vec<f32>,
    parts: Vec<f32>,
    least: Vec<f32>,
    /// The floor sound is told from, and how far it is present (0–1).
    bottom: Vec<f32>,
    present: Vec<f32>,
    /// The noise; whether there is one yet; whether it is to be taken from the least levels
    /// next time, whatever it was.
    noise: Vec<f32>,
    known: bool,
    anew: bool,
    /// The last frame's power as cleaned, and the gain before the amount's floor.
    clean: Vec<f32>,
    gain: Vec<f32>,
    /// A frame's values on their way.
    work: Vec<f32>,
    /// The learned room, its powers at this one's frequencies, and the room's level now
    /// against it.
    print: Option<Print>,
    print_at: Vec<f32>,
    room: f32,
    /// A room being learned: the mean level so far, over how many frames.
    learning: bool,
    learned: Vec<f32>,
    learn_frames: u32,
    /// The first frequency that isn't hum's.
    above_hum: usize,
    /// Frames with sound heard, up to [`LEARN`]; of this part; since the floors were read.
    heard: u32,
    part_frames: u32,
    part: usize,
    since_floors: u32,
    /// The gain's floor now, and the one asked for.
    floor: f32,
    floor_to: f32,
    /// The long look: its transform and window, the sound it is of (the newest
    /// [`LONG`] frames' lengths, going round from `past_at`; how many steps of it are in),
    /// and the look in work.
    long: Fft,
    long_window: Vec<f32>,
    past: Vec<f32>,
    past_at: usize,
    past_steps: usize,
    long_re: Vec<f32>,
    long_im: Vec<f32>,
    /// Where the look in work is: 0 to begin, then its transform's next pass (`long_half`),
    /// then what it shows read; and the frames until the next.
    long_step: u32,
    long_half: usize,
    long_wait: u32,
    /// Its power at each of its frequencies, taken with those next to it.
    fine: Vec<f32>,
    /// The noise between the harmonics at each frequency of the short frames, in their
    /// levels' measure, its logarithm followed; how many looks it is from.
    valley: Vec<f32>,
    looks: u32,
    /// A long look's power as a frame's level, for white noise.
    long_to_level: f32,
    /// Frames since the last that wasn't silent.
    silent: usize,
}

impl LowDelay {
    /// For sound at `rate` Hz, at amount 100.
    pub fn new(rate: u32) -> LowDelay {
        LowDelay::placed(rate, 0)
    }

    /// One whose first frame is whole `place` samples sooner, its delay the same: several
    /// that run in step, each with a place of its own, work in different blocks when
    /// blocks are shorter than the step between frames.
    pub fn placed(rate: u32, place: usize) -> LowDelay {
        let step = step_at(rate);
        let len = OVERLAP * step;
        let fft = Fft::new(len);
        let points = fft.len();
        let bins = points / 2 + 1;
        let window = (0..len)
            .map(|k| (std::f64::consts::PI * k as f64 / len as f64).sin() as f32)
            .collect();
        let long = Fft::new(LONG * points);
        let long_len = LONG * len;
        let long_window: Vec<f32> = (0..long_len)
            .map(|k| {
                let turn = std::f64::consts::TAU * k as f64 / long_len as f64;
                (0.5 - 0.5 * turn.cos()) as f32
            })
            .collect();
        // (A frame's window squared adds up to half its length.)
        let long_to_level = 0.5 * len as f32 / long_window.iter().map(|w| w * w).sum::<f32>();
        let mut d = LowDelay {
            rate: rate.max(1),
            step,
            place: place % step,
            fft,
            window,
            input: vec![0.0; len],
            at: 0,
            sum: vec![0.0; len],
            ready: vec![0.0; step],
            re: vec![0.0; points],
            im: vec![0.0; points],
            power: vec![0.0; bins],
            level: vec![0.0; bins],
            slow: vec![0.0; bins],
            fast: vec![0.0; bins],
            least_now: vec![0.0; bins],
            parts: vec![0.0; PARTS * bins],
            least: vec![0.0; bins],
            bottom: vec![0.0; bins],
            present: vec![0.0; bins],
            noise: vec![0.0; bins],
            known: false,
            anew: true,
            clean: vec![0.0; bins],
            gain: vec![1.0; bins],
            work: vec![0.0; bins],
            print: None,
            print_at: vec![0.0; bins],
            room: 1.0,
            learning: false,
            learned: vec![0.0; bins],
            learn_frames: 0,
            above_hum: (HUM_BELOW_HZ * points as f32 / rate.max(1) as f32).ceil() as usize,
            heard: 0,
            part_frames: 0,
            part: 0,
            since_floors: 0,
            floor: 1.0,
            floor_to: 1.0,
            long_re: vec![0.0; long.len()],
            long_im: vec![0.0; long.len()],
            fine: vec![0.0; long.len() / 2 + 1],
            long,
            long_window,
            past: vec![0.0; long_len],
            past_at: 0,
            past_steps: 0,
            long_step: 0,
            long_half: 1,
            long_wait: 0,
            valley: vec![0.0; bins],
            looks: 0,
            long_to_level,
            silent: 0,
        };
        d.set_amount(100.0);
        d.reset();
        d
    }

    /// The delay it adds, in samples.
    pub fn latency(&self) -> usize {
        OVERLAP * self.step
    }

    /// How much is taken out, 0–100: steady noise goes down by up to that part of
    /// [`REDUCTION_DB`]; at 0 the sound comes out as it went in. A change is reached over
    /// a few frames, without a step.
    pub fn set_amount(&mut self, amount: f32) {
        let amount = if amount.is_finite() {
            amount.clamp(0.0, 100.0)
        } else {
            100.0
        };
        self.floor_to = 10f32.powf(-REDUCTION_DB * amount / 100.0 / 20.0);
    }

    /// As a new one: silent, the noise not known, at the amount last set and with the print
    /// it has; a room being learned is learned from here. Nothing made.
    pub fn reset(&mut self) {
        self.input.fill(0.0);
        self.sum.fill(0.0);
        self.ready.fill(0.0);
        self.at = self.place;
        self.slow.fill(0.0);
        self.fast.fill(0.0);
        self.present.fill(0.0);
        self.clean.fill(0.0);
        self.gain.fill(1.0);
        self.learned.fill(0.0);
        self.learn_frames = 0;
        self.parts.fill(f32::MAX);
        (self.heard, self.part_frames, self.part, self.since_floors) = (0, 0, 0, 0);
        self.floor = self.floor_to;
        self.room = 1.0;
        (self.known, self.anew) = (self.print.is_some(), true);
        // (The print's, or none.)
        self.noise.copy_from_slice(&self.print_at);
        self.past.fill(0.0);
        (self.past_at, self.past_steps, self.silent) = (0, 0, 0);
        (self.long_step, self.long_half, self.long_wait, self.looks) = (0, 1, 0, 0);
    }

    /// Learns the room from here on: what is heard now is its noise. Nobody speaks or plays
    /// meanwhile. The sound goes on as before.
    pub fn learn_start(&mut self) {
        self.learned.fill(0.0);
        (self.learning, self.learn_frames) = (true, 0);
    }

    /// The room as learned since [`LowDelay::learn_start`], to be set with
    /// [`LowDelay::set_print`]. `None`: nothing is being learned, or less than half a second
    /// of sound was heard yet (silence isn't counted); that goes on.
    pub fn learn_stop(&mut self) -> Option<Print> {
        if !self.learning || self.learn_frames < LEARN_LEAST {
            return None;
        }
        self.learning = false;
        let len = self.input.len();
        Some(Print::new(self.rate, self.learned.iter().copied(), len))
    }

    /// Learning given up, if it is under way.
    pub fn learn_cancel(&mut self) {
        self.learning = false;
    }

    /// Whether a room is being learned.
    pub fn learning(&self) -> bool {
        self.learning
    }

    /// The noise known from `print`, at once; `None`: found by itself again, going on from
    /// what it was.
    pub fn set_print(&mut self, print: Option<Print>) {
        let len = self.input.len();
        let apart = self.rate as f32 / self.re.len() as f32;
        for (k, at) in self.print_at.iter_mut().enumerate() {
            *at = match &print {
                Some(p) => p.power(k as f32 * apart, len).max(LEAST_NOISE),
                None => 0.0,
            };
        }
        self.room = 1.0;
        self.anew = true;
        if print.is_some() {
            self.known = true;
            self.noise.copy_from_slice(&self.print_at);
        }
        self.print = print;
    }

    /// The print set.
    pub fn print(&self) -> Option<&Print> {
        self.print.as_ref()
    }

    /// `input` into `out`, [`LowDelay::latency`] samples late: as many samples as the
    /// shorter of the two holds, in blocks of any length.
    pub fn process(&mut self, input: &[f32], out: &mut [f32]) {
        let n = input.len().min(out.len());
        out[..n].copy_from_slice(&input[..n]);
        self.run(&mut out[..n]);
    }

    /// [`LowDelay::process`] in place.
    pub fn run(&mut self, x: &mut [f32]) {
        let newest = self.input.len() - self.step;
        for v in x {
            let s = if v.is_finite() {
                v.clamp(-LOUDEST, LOUDEST)
            } else {
                0.0
            };
            *v = self.ready[self.at];
            self.input[newest + self.at] = s;
            self.at += 1;
            if self.at == self.step {
                self.at = 0;
                self.frame();
            }
        }
    }

    /// A step's input is in: the frame ending with it.
    fn frame(&mut self) {
        // The amount's change, a frame's part of it.
        let most = (1.0 - 10f32.powf(-REDUCTION_DB / 20.0)) / AMOUNT_FRAMES;
        self.floor += (self.floor_to - self.floor).clamp(-most, most);
        let len = self.input.len();
        let energy: f32 = self.input.iter().map(|v| v * v).sum();
        self.look_long(energy > 0.0);
        // (Exact silence stays that, at no cost.)
        if energy > 0.0 {
            for ((r, v), w) in self.re.iter_mut().zip(&self.input).zip(&self.window) {
                *r = v * w;
            }
            // (Room left when the frame isn't a power of two long.)
            self.re[len..].fill(0.0);
            self.im.fill(0.0);
            self.fft.run(&mut self.re, &mut self.im);
            if energy > SILENT * len as f32 {
                self.listen();
            }
            let points = self.re.len();
            for (k, g) in self.gain.iter().enumerate() {
                let g = g.max(self.floor);
                self.re[k] *= g;
                self.im[k] *= g;
                // The same frequency's other half.
                if k > 0 && k < points / 2 {
                    self.re[points - k] *= g;
                    self.im[points - k] *= g;
                }
            }
            self.fft.run(&mut self.im, &mut self.re);
            let scale = 2.0 / (OVERLAP * points) as f32;
            for ((s, r), w) in self.sum.iter_mut().zip(&self.re).zip(&self.window) {
                *s += r * w * scale;
            }
        }
        // The oldest step has all its frames: it goes out.
        self.ready.copy_from_slice(&self.sum[..self.step]);
        self.sum.copy_within(self.step.., 0);
        self.sum[len - self.step..].fill(0.0);
        self.input.copy_within(self.step.., 0);
    }

    /// The long look, a piece of it with each frame (its transform one pass at a time: all of
    /// it at once was a frame many times as dear as the others). `sound`: the frame isn't
    /// silent. Nothing of it while all it would look at is silence.
    fn look_long(&mut self, sound: bool) {
        // The newest step into what it looks at.
        let (step, long_len) = (self.step, self.past.len());
        let newest = &self.input[self.input.len() - step..];
        self.past[self.past_at..self.past_at + step].copy_from_slice(newest);
        self.past_at = (self.past_at + step) % long_len;
        self.past_steps = (self.past_steps + 1).min(LONG * OVERLAP);
        self.silent = if sound { 0 } else { self.silent + 1 };
        if self.print.is_some() {
            return;
        }
        if self.long_step == 0 {
            if self.long_wait > 0 {
                self.long_wait -= 1;
                return;
            }
            // (Not of less than its whole length, nor of silence alone.)
            if self.past_steps < LONG * OVERLAP || self.silent >= LONG * OVERLAP {
                return;
            }
            let (old, new) = self.past.split_at(self.past_at);
            let sound = new.iter().chain(old);
            for ((r, v), w) in self.long_re.iter_mut().zip(sound).zip(&self.long_window) {
                *r = v * w;
            }
            self.long_re[long_len..].fill(0.0);
            self.long_im.fill(0.0);
            self.long.place(&mut self.long_re, &mut self.long_im);
            (self.long_step, self.long_half) = (1, 1);
            self.long_wait = LONG_EVERY;
            return;
        }
        self.long_wait = self.long_wait.saturating_sub(1);
        if self.long_half < self.long.len() {
            self.long_half = self
                .long
                .pass(&mut self.long_re, &mut self.long_im, self.long_half);
            return;
        }
        self.read_long();
        self.long_step = 0;
    }

    /// What a long look shows: at each of the frames' frequencies, the least its own
    /// frequencies around there hold (each with those next to it). Between a held note's
    /// harmonics that is the noise; in noise alone it is the noise too.
    fn read_long(&mut self) {
        let fine = self.fine.len();
        for (f, (r, i)) in self
            .fine
            .iter_mut()
            .zip(self.long_re.iter().zip(&self.long_im))
        {
            *f = r * r + i * i;
        }
        // Each with those next to it, in the transform's own place (its use is over).
        let wide = &mut self.long_re[..fine];
        let mut sum: f32 = self.fine[..VALLEY_WIDE.min(fine)].iter().sum();
        for (j, w) in wide.iter_mut().enumerate() {
            if j + VALLEY_WIDE < fine {
                sum += self.fine[j + VALLEY_WIDE];
            }
            if j > VALLEY_WIDE {
                sum -= self.fine[j - VALLEY_WIDE - 1];
            }
            let from = j.saturating_sub(VALLEY_WIDE);
            let to = (j + VALLEY_WIDE + 1).min(fine);
            *w = sum.max(0.0) / (to - from) as f32;
        }
        let follow = VALLEY_FOLLOW.max(1.0 / (self.looks + 1) as f32);
        self.looks = self.looks.saturating_add(1);
        let scale = self.long_to_level * VALLEY_TO_MEAN;
        for (k, v) in self.valley.iter_mut().enumerate() {
            let at = k * LONG;
            let around =
                &wide[at.saturating_sub(VALLEY_AROUND)..(at + VALLEY_AROUND + 1).min(fine)];
            let least = around.iter().copied().fold(f32::MAX, f32::min);
            let now = (least * scale).max(LEAST_NOISE).ln();
            *v += follow * (now - *v);
        }
    }

    /// The frame's spectrum looked at: the noise followed, each frequency's gain moved.
    fn listen(&mut self) {
        for ((p, r), i) in self.power.iter_mut().zip(&self.re).zip(&self.im) {
            *p = r * r + i * i;
        }
        // (The plain mean of the first frames, then a fixed pace.)
        let slow = SLOW.max(1.0 / (self.heard + 1) as f32);
        for k in 0..self.power.len() {
            let p = with_next(&self.power, k);
            self.level[k] = p;
            self.slow[k] += slow * (p - self.slow[k]);
            self.fast[k] += FAST * (p - self.fast[k]);
        }
        if self.learning {
            self.learn_frames = self.learn_frames.saturating_add(1);
            let part = 1.0 / self.learn_frames as f32;
            for (mean, &p) in self.learned.iter_mut().zip(&self.level) {
                *mean += part * (p - *mean);
            }
        }
        self.follow_noise();
        if self.known {
            self.move_gain();
        } else {
            // (All of it comes through until then.)
            self.clean.copy_from_slice(&self.fast);
        }
    }

    /// Each frequency's gain, from how far the sound there is over the noise.
    fn move_gain(&mut self) {
        for (((to, clean), &now), &noise) in self
            .work
            .iter_mut()
            .zip(&mut self.clean)
            .zip(&self.fast)
            .zip(&self.noise)
        {
            let over = (now / noise - 1.0).max(0.0);
            let mut ratio = STAYS * *clean / noise + (1.0 - STAYS) * over;
            if over > ONSET {
                ratio = ratio.max(over - ONSET);
            }
            *to = ratio / (1.0 + ratio);
            *clean = *to * *to * now;
        }
        for (k, g) in self.gain.iter_mut().enumerate() {
            // (What stands out keeps its own: its quiet neighbours took a tone down by 2 dB.)
            *g = if self.fast[k] > (1.0 + ONSET) * self.noise[k] {
                self.work[k]
            } else {
                with_next(&self.work, k)
            };
        }
    }

    /// The least levels, and from them the floors and the noise.
    fn follow_noise(&mut self) {
        self.heard = (self.heard + 1).min(LEARN);
        if self.heard < SETTLE {
            return;
        }
        if self.heard == SETTLE {
            self.least_now.copy_from_slice(&self.slow);
            self.least.copy_from_slice(&self.slow);
        }
        for ((all, now), &s) in self
            .least
            .iter_mut()
            .zip(&mut self.least_now)
            .zip(&self.slow)
        {
            *now = now.min(s);
            *all = all.min(s);
        }
        self.part_frames += 1;
        if self.part_frames == PART_FRAMES {
            // This part done, in the place of the oldest.
            self.part_frames = 0;
            let bins = self.slow.len();
            let from = self.part * bins;
            self.parts[from..from + bins].copy_from_slice(&self.least_now);
            self.part = (self.part + 1) % PARTS;
            self.least_now.copy_from_slice(&self.slow);
            self.least.copy_from_slice(&self.slow);
            for part in self.parts.chunks_exact(bins) {
                for (all, &p) in self.least.iter_mut().zip(part) {
                    *all = all.min(p);
                }
            }
        }
        if self.heard < LEARN {
            return;
        }
        let read = self.since_floors == 0;
        self.since_floors = (self.since_floors + 1) % FLOOR_EVERY;
        if self.print.is_some() {
            if read {
                self.follow_room();
            }
            return;
        }
        if read {
            self.read_floors();
        }
        self.follow_where_absent();
    }

    /// The room's level against its print: the middle one of all frequencies' floors, so
    /// speech or a note doesn't count.
    fn follow_room(&mut self) {
        for ((w, &least), &p) in self.work.iter_mut().zip(&self.least).zip(&self.print_at) {
            *w = LEAST_TO_MEAN * least / p;
        }
        let middle = self.work.len() / 2;
        let now = *self.work.select_nth_unstable_by(middle, f32::total_cmp).1;
        let to = now.clamp(1.0 / ROOM, ROOM);
        self.room *= (to / self.room).clamp(1.0 / ROOM_STEP, ROOM_STEP);
        for (noise, &p) in self.noise.iter_mut().zip(&self.print_at) {
            *noise = (p * self.room).max(LEAST_NOISE);
        }
    }

    /// Each frequency's floor from the least it has been, held to what its neighbours have
    /// and to what the noise was (this module's docs).
    #[allow(clippy::needless_range_loop)] // each with its neighbours
    fn read_floors(&mut self) {
        let bins = self.least.len();
        let mut near = [0.0f32; 2 * AROUND + 1];
        for k in 0..bins {
            let heard = LEAST_TO_MEAN * self.least[k];
            let around = &self.least[k.saturating_sub(AROUND)..(k + AROUND + 1).min(bins)];
            let near = &mut near[..around.len()];
            near.copy_from_slice(around);
            near.sort_unstable_by(f32::total_cmp);
            let mut most = STANDS_OUT * LEAST_TO_MEAN * near[near.len() / 2];
            // (Two looks at least: the first alone jumps about.)
            if self.looks > 1 {
                most = most.min(VALLEY_OVER * self.valley[k].exp());
            }
            let hum = k < self.above_hum;
            if self.anew {
                let first = if hum { heard } else { heard.min(most) };
                self.noise[k] = first.max(LEAST_NOISE);
            }
            if hum {
                most = most.max(HUM_RISE * self.noise[k]);
            }
            let bottom = heard.min(most);
            if bottom > FAR * self.noise[k] {
                self.noise[k] *= CREEP;
            }
            self.bottom[k] = bottom.min(FAR * self.noise[k]).max(LEAST_NOISE);
        }
        (self.known, self.anew) = (true, false);
    }

    /// How far sound is present at each frequency, and the noise following the level as far
    /// as it isn't.
    fn follow_where_absent(&mut self) {
        let part = |x: f32, (from, to): (f32, f32)| (x - from) / (to - from);
        for (k, w) in self.work.iter_mut().enumerate() {
            let per = 1.0 / self.bottom[k];
            *w = part(self.slow[k] * per, PRESENT_SLOW)
                .max(part(self.fast[k] * per, PRESENT_FAST))
                .clamp(0.0, 1.0);
        }
        for k in 0..self.work.len() {
            let now = with_next(&self.work, k);
            let present = &mut self.present[k];
            *present += (now - *present) * if now > *present { COMES } else { GOES };
            let noise = &mut self.noise[k];
            let level = self.level[k].min(COUNTS * *noise);
            *noise = (*noise + FOLLOW * (1.0 - *present) * (level - *noise)).max(LEAST_NOISE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATES: [u32; 3] = [44_100, 48_000, 96_000];

    /// White noise, evenly spread over −1…1.
    fn white(seed: u32) -> impl FnMut() -> f32 {
        let mut s = seed;
        move || {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            2.0 * (s as f32 / u32::MAX as f32) - 1.0
        }
    }

    fn mean_power(x: &[f32]) -> f64 {
        x.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>() / x.len() as f64
    }

    /// The amplitude of the tone of `hz` in `x`, and the power of all the rest.
    fn tone_and_rest(x: &[f32], hz: f64, rate: u32) -> (f64, f64) {
        let turn = |k: usize| std::f64::consts::TAU * hz * k as f64 / f64::from(rate);
        let (mut a, mut b) = (0.0f64, 0.0f64);
        for (k, &v) in x.iter().enumerate() {
            a += f64::from(v) * turn(k).cos();
            b += f64::from(v) * turn(k).sin();
        }
        (a, b) = (2.0 * a / x.len() as f64, 2.0 * b / x.len() as f64);
        let rest: f64 = x
            .iter()
            .enumerate()
            .map(|(k, &v)| (f64::from(v) - a * turn(k).cos() - b * turn(k).sin()).powi(2))
            .sum();
        (a.hypot(b), rest / x.len() as f64)
    }

    #[test]
    fn silence_stays_silence() {
        for rate in RATES {
            let mut d = LowDelay::new(rate);
            let mut x = vec![0.0f32; rate as usize / 2];
            d.run(&mut x);
            assert!(x.iter().all(|v| *v == 0.0), "{rate}");
        }
    }

    /// The same few milliseconds at each rate.
    #[test]
    fn the_delay_is_as_long_at_every_rate() {
        assert_eq!(latency(48_000), LATENCY);
        for rate in RATES {
            assert_eq!(LowDelay::new(rate).latency(), latency(rate));
            let ms = latency(rate) as f64 * 1000.0 / f64::from(rate);
            assert!((5.3..=5.4).contains(&ms), "{rate}: {ms} ms");
        }
    }

    /// With nothing taken out the frames add up to the sound, and a click comes out as late
    /// as it says, wherever in a step it began.
    #[test]
    fn nothing_taken_out_is_the_sound_as_late_as_it_says() {
        for rate in RATES {
            let mut noise = white(0x1234_5678);
            let x: Vec<f32> = (0..rate as usize / 2).map(|_| 0.5 * noise()).collect();
            for place in [0, 1, 40] {
                let mut d = LowDelay::placed(rate, place);
                d.set_amount(0.0);
                d.reset();
                let late = d.latency();
                let mut y = vec![0.0f32; x.len()];
                d.process(&x, &mut y);
                assert!(y[..late].iter().all(|v| v.abs() < 1e-4), "{rate}");
                for (k, (a, b)) in y[late..].iter().zip(&x).enumerate() {
                    assert!((a - b).abs() < 1e-4, "{rate}, sample {k}: {a} for {b}");
                }
                d.reset();
                let mut click = vec![0.0f32; 4096];
                click[1000] = 1.0;
                d.run(&mut click);
                let most = (0..click.len())
                    .max_by(|&a, &b| click[a].abs().total_cmp(&click[b].abs()))
                    .unwrap();
                assert_eq!(most, 1000 + late, "{rate}");
                assert!((click[most] - 1.0).abs() < 1e-4);
            }
        }
    }

    /// A tone in white noise, from the second second on: the noise at least 12 dB down, the
    /// tone as loud as it was.
    #[test]
    fn steady_noise_goes_down_and_a_tone_stays() {
        for rate in RATES {
            let mut noise = white(0x0bad_cafe);
            let hz = 1000.0f64;
            let x: Vec<f32> = (0..3 * rate as usize)
                .map(|k| {
                    let turn = std::f64::consts::TAU * hz * k as f64 / f64::from(rate);
                    (0.3 * turn.sin()) as f32 + 0.035 * noise()
                })
                .collect();
            let mut y = x.clone();
            let mut d = LowDelay::new(rate);
            for block in y.chunks_mut(128) {
                d.run(block);
            }
            let from = rate as usize;
            let (tone_in, noise_in) = tone_and_rest(&x[from..], hz, rate);
            let (tone_out, noise_out) = tone_and_rest(&y[from..], hz, rate);
            let noise_db = 10.0 * (noise_out / noise_in).log10();
            let tone_db = 20.0 * (tone_out / tone_in).log10();
            assert!(noise_db < -12.0, "{rate}: the noise by {noise_db:.1} dB");
            assert!(tone_db.abs() < 1.0, "{rate}: the tone by {tone_db:.1} dB");
        }
    }

    /// Less taken out at a lower amount.
    #[test]
    fn the_amount_sets_how_much_goes() {
        let left = |amount: f32| {
            let mut noise = white(77);
            let mut x: Vec<f32> = (0..96_000).map(|_| 0.05 * noise()).collect();
            let before = mean_power(&x[48_000..]);
            let mut d = LowDelay::new(48_000);
            d.set_amount(amount);
            d.run(&mut x);
            10.0 * (mean_power(&x[48_000..]) / before).log10()
        };
        let (none, half, all) = (left(0.0), left(50.0), left(100.0));
        assert!(none.abs() < 0.1, "none: {none:.1} dB");
        assert!((-13.0..-10.0).contains(&half), "half: {half:.1} dB");
        assert!(all < -20.0 && all > -25.0, "all: {all:.1} dB");
    }

    /// The same samples whatever the blocks they come in.
    #[test]
    fn the_blocks_length_changes_nothing() {
        let mut noise = white(99);
        let x: Vec<f32> = (0..48_000).map(|_| 0.1 * noise()).collect();
        let by = |n: usize| {
            let mut y = x.clone();
            let mut d = LowDelay::new(48_000);
            for block in y.chunks_mut(n) {
                d.run(block);
            }
            y
        };
        let one = by(1);
        for n in [64, 480, 1024] {
            assert_eq!(by(n), one, "blocks of {n}");
        }
    }

    /// Sound that isn't numbers, too loud or next to nothing leaves it working.
    #[test]
    fn bad_and_tiny_samples_dont_poison_it() {
        let mut d = LowDelay::new(48_000);
        for bad in [f32::NAN, f32::INFINITY, f32::MAX, 1e-40, 0.0, -1e-30] {
            let mut x = vec![bad; 2048];
            d.run(&mut x);
            assert!(x.iter().all(|v| v.is_finite()), "{bad}");
        }
        let mut noise = white(5);
        let mut x: Vec<f32> = (0..48_000).map(|_| 0.1 * noise()).collect();
        d.run(&mut x);
        assert!(x.iter().all(|v| v.is_finite()));
        assert!(mean_power(&x[24_000..]) > 0.0);
    }

    /// Reset it is a new one.
    #[test]
    fn reset_is_as_new() {
        let mut noise = white(3);
        let x: Vec<f32> = (0..30_000).map(|_| 0.1 * noise()).collect();
        let mut d = LowDelay::new(48_000);
        let (mut a, mut b) = (x.clone(), x.clone());
        d.run(&mut a);
        d.reset();
        d.run(&mut b);
        assert_eq!(a, b);
    }

    /// `secs` of a tone of `hz` at `rate`, `amp` high.
    fn tone(hz: f64, amp: f64, secs: usize, rate: u32) -> Vec<f32> {
        (0..secs * rate as usize)
            .map(|k| {
                let turn = std::f64::consts::TAU * hz * k as f64 / f64::from(rate);
                (amp * turn.sin()) as f32
            })
            .collect()
    }

    /// `x` through `d`, lined up with it (its last few milliseconds silent).
    fn through(d: &mut LowDelay, x: &[f32]) -> Vec<f32> {
        let mut y = x.to_vec();
        for block in y.chunks_mut(128) {
            d.run(block);
        }
        y.drain(..d.latency());
        y.resize(x.len(), 0.0);
        y
    }

    fn db(out: f64, of: f64) -> f64 {
        10.0 * (out / of).log10()
    }

    /// A low note that starts in a quiet room is as loud five seconds later (it was taken
    /// for hum after a second and a half, and went down by all there was).
    #[test]
    fn a_held_low_note_stays() {
        for rate in RATES {
            let r = rate as usize;
            for hz in [110.0, 220.0] {
                let mut noise = white(0x51de);
                let mut x: Vec<f32> = (0..8 * r).map(|_| 0.002 * noise()).collect();
                for (v, t) in x[2 * r..].iter_mut().zip(tone(hz, 0.05, 6, rate)) {
                    *v += t;
                }
                let y = through(&mut LowDelay::new(rate), &x);
                let (now, _) = tone_and_rest(&y[7 * r..7 * r + r / 2], hz, rate);
                let by = db(now * now, 0.05 * 0.05);
                assert!(by > -1.5, "{rate}, {hz} Hz: {by:.1} dB");
            }
        }
    }

    /// Hum that is there from the start is noise.
    #[test]
    fn hum_goes_down() {
        let mut noise = white(0x4a11);
        let mut x: Vec<f32> = (0..4 * 48_000).map(|_| 0.002 * noise()).collect();
        for n in 1..=4 {
            let part = tone(60.0 * f64::from(n), 0.02 / f64::from(n), 4, 48_000);
            for (v, t) in x.iter_mut().zip(part) {
                *v += t;
            }
        }
        let y = through(&mut LowDelay::new(48_000), &x);
        let span = 2 * 48_000..4 * 48_000 - 4800;
        let by = db(mean_power(&y[span.clone()]), mean_power(&x[span]));
        assert!(by < -18.0, "{by:.1} dB");
    }

    /// Noise that gets 6 dB louder is down again after a second and a half.
    #[test]
    fn louder_noise_is_followed() {
        for rate in RATES {
            let r = rate as usize;
            let mut noise = white(0x7e57);
            let x: Vec<f32> = (0..5 * r)
                .map(|k| {
                    let amp = if k < 3 * r { 0.02 } else { 0.04 };
                    amp * noise()
                })
                .collect();
            let y = through(&mut LowDelay::new(rate), &x);
            let span = 4 * r + r / 2..5 * r - r / 10;
            let by = db(mean_power(&y[span.clone()]), mean_power(&x[span]));
            assert!(by < -18.0, "{rate}: {by:.1} dB");
        }
    }

    /// A short burst out of the noise (a consonant) is there from its start: neither late
    /// nor dulled.
    #[test]
    fn an_onset_comes_through_at_once() {
        for rate in RATES {
            let r = rate as usize;
            let mut noise = white(0x0abc);
            let x: Vec<f32> = (0..3 * r)
                .map(|k| {
                    let burst = (2 * r..2 * r + r / 50).contains(&k);
                    let amp = if burst { 0.05 } else { 0.002 };
                    amp * noise()
                })
                .collect();
            let y = through(&mut LowDelay::new(rate), &x);
            for ms in [1, 5] {
                let span = 2 * r..2 * r + r * ms / 1000;
                let by = db(mean_power(&y[span.clone()]), mean_power(&x[span]));
                assert!(by.abs() < 1.0, "{rate}, the first {ms} ms: {by:.1} dB");
            }
        }
    }

    /// A room with a whistle in it, learned: the whistle goes with the noise, also in a room
    /// a little louder and at another rate, and a tone well over it comes through.
    #[test]
    fn a_learned_whistle_goes_and_a_louder_tone_stays() {
        let room = |rate: u32, secs: usize, seed: u32| -> Vec<f32> {
            let mut noise = white(seed);
            let whistle = tone(1000.0, 0.01, secs, rate);
            whistle.iter().map(|t| t + 0.004 * noise()).collect()
        };
        let mut d = LowDelay::new(48_000);
        d.learn_start();
        d.run(&mut room(48_000, 2, 1));
        let print = d.learn_stop().unwrap();
        assert!(!d.learning());
        for (rate, louder) in [
            (48_000, 1.0f32),
            (48_000, 1.5),
            (44_100, 1.0),
            (96_000, 1.0),
        ] {
            let r = rate as usize;
            let mut d = LowDelay::new(rate);
            d.set_print(Some(print.clone()));
            let mut x: Vec<f32> = room(rate, 6, 2).iter().map(|v| v * louder).collect();
            for (v, t) in x[4 * r..].iter_mut().zip(tone(1000.0, 0.04, 2, rate)) {
                *v += t * louder;
            }
            let y = through(&mut d, &x);
            for (from, least, most) in [(3 * r, -30.0, -12.0), (5 * r, -1.5, 0.5)] {
                let span = from..from + r / 2;
                let (was, _) = tone_and_rest(&x[span.clone()], 1000.0, rate);
                let (now, _) = tone_and_rest(&y[span], 1000.0, rate);
                let by = db(now * now, was * was);
                let at = (rate, louder, from / r);
                assert!((least..most).contains(&by), "{at:?}: {by:.1} dB");
            }
        }
    }

    /// Nothing learned without a start, from silence or from too little; a print back from
    /// its bytes as it was, and none from what isn't one.
    #[test]
    fn a_print_is_learned_and_kept() {
        let mut d = LowDelay::new(48_000);
        let mut noise = white(9);
        let mut some = |n: usize| -> Vec<f32> { (0..n).map(|_| 0.01 * noise()).collect() };
        d.run(&mut some(48_000));
        assert_eq!(d.learn_stop(), None, "not started");
        d.learn_start();
        d.run(&mut vec![0.0; 48_000]);
        assert_eq!(d.learn_stop(), None, "silence");
        d.run(&mut some(12_000));
        assert_eq!(d.learn_stop(), None, "too short");
        assert!(d.learning(), "it goes on");
        d.run(&mut some(24_000));
        let print = d.learn_stop().unwrap();
        assert_eq!(d.learn_stop(), None, "stopped");
        let bytes = print.to_bytes();
        assert_eq!(bytes.len(), 4 + 129);
        assert_eq!(Print::from_bytes(&bytes), Some(print.clone()));
        assert_eq!(print.with(&print), print);
        for bad in [&bytes[..0], &bytes[..5], &bytes[..100], &[0u8; 133][..]] {
            assert_eq!(Print::from_bytes(bad), None);
        }
        // Set, it outlives a reset; taken away, the noise is found again.
        d.set_print(Some(print.clone()));
        d.reset();
        assert_eq!(d.print(), Some(&print));
        d.set_print(None);
        let x = some(96_000);
        let y = through(&mut d, &x);
        let by = db(
            mean_power(&y[48_000..90_000]),
            mean_power(&x[48_000..90_000]),
        );
        assert!(by < -18.0, "{by:.1} dB");
    }

    /// Notes held: each its lowest frequency, its harmonics, its vibrato's part.
    type Held = [(f64, usize, f64)];

    /// Held notes with each harmonic as loud as its number says less, `notes` each its
    /// lowest frequency, how many harmonics and how far a vibrato of 5.5 Hz bends it.
    fn notes(rate: u32, seconds: usize, notes: &Held, amp: f64) -> Vec<f32> {
        let mut x = vec![0.0f32; seconds * rate as usize];
        for &(hz, harmonics, bend) in notes {
            let mut turn = 0.0f64;
            for (k, v) in x.iter_mut().enumerate() {
                let t = k as f64 / f64::from(rate);
                let now = hz * (1.0 + bend * (std::f64::consts::TAU * 5.5 * t).sin());
                turn += std::f64::consts::TAU * now / f64::from(rate);
                let below = (1..=harmonics).filter(|&h| hz * h as f64 <= 0.45 * f64::from(rate));
                let sum: f64 = below.map(|h| (turn * h as f64).sin() / h as f64).sum();
                *v += (amp * sum) as f32;
            }
        }
        x
    }

    /// Without a learned room: a held note with harmonics is as loud after 13 seconds as at
    /// its start (the noise crept up to it, and it was down by all there was after 5 to 8),
    /// and the noise before it is down all the same. A sung vowel, a low one, a violin, a
    /// flute, an organ's chord and a full one.
    #[test]
    fn a_held_note_with_harmonics_stays() {
        let vowel = [(220.0, 20, 0.02)];
        let low = [(130.0, 30, 0.02)];
        let violin = [(440.0, 16, 0.015)];
        let flute = [(880.0, 4, 0.01)];
        let chord = [
            (130.8, 8, 0.0),
            (164.8, 8, 0.0),
            (196.0, 8, 0.0),
            (261.6, 8, 0.0),
        ];
        let mut full = vec![(65.4, 12, 0.0)];
        full.extend([130.8, 164.8, 196.0, 261.6, 329.6, 392.0].map(|hz| (hz, 12, 0.0)));
        let cases: [(&str, &Held, &[u32]); 6] = [
            ("a sung vowel", &vowel, &RATES),
            ("a low vowel", &low, &[48_000]),
            ("a violin", &violin, &[48_000]),
            ("a flute", &flute, &[48_000]),
            ("a chord", &chord, &[48_000]),
            ("a full chord", &full, &RATES),
        ];
        for (name, held, rates) in cases {
            for &rate in rates {
                let r = rate as usize;
                let mut noise = white(0xabcd_1234);
                let mut x: Vec<f32> = (0..16 * r).map(|_| 0.003 * noise()).collect();
                for (v, t) in x[2 * r..].iter_mut().zip(notes(rate, 14, held, 0.05)) {
                    *v += t;
                }
                let y = through(&mut LowDelay::new(rate), &x);
                let by = |s: usize| {
                    let span = s * r..(s + 1) * r - r / 10;
                    db(mean_power(&y[span.clone()]), mean_power(&x[span]))
                };
                assert!(
                    by(1) < -18.0,
                    "{name}, {rate}: the noise by {:.1} dB",
                    by(1)
                );
                for s in [3, 8, 15] {
                    let by = by(s);
                    assert!(by > -1.0, "{name}, {rate}: by {by:.1} dB after {} s", s - 2);
                }
            }
        }
    }

    /// The noise is found again once a held note ends: down at once, as before it.
    #[test]
    fn the_noise_after_a_held_note_is_down_at_once() {
        let r = 48_000;
        let mut noise = white(0x0dd_ba11);
        let mut x: Vec<f32> = (0..12 * r).map(|_| 0.003 * noise()).collect();
        for (v, t) in x[2 * r..10 * r]
            .iter_mut()
            .zip(notes(48_000, 8, &[(220.0, 20, 0.02)], 0.05))
        {
            *v += t;
        }
        let y = through(&mut LowDelay::new(48_000), &x);
        let span = 10 * r + r / 4..11 * r;
        let by = db(mean_power(&y[span.clone()]), mean_power(&x[span]));
        assert!(by < -18.0, "{by:.1} dB");
    }
}
