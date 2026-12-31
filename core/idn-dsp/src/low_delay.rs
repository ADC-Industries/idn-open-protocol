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
//!   lasts. Below 400 Hz what is known as noise stays that (hum, a fan's rumble): there a
//!   floor may always be 2 times the noise, but for a held note (below);
//! - a floor is at most 16 times (12 dB) the noise; while it would be more, the noise goes
//!   up by 6 dB a second. A fan speeding up by up to 12 dB is followed in about a second; a
//!   vowel or chord that stands higher is not taken for one at once, but is after 2 to 3 s
//!   (below);
//! - a floor is at most 2 times the noise found between a held sound's harmonics. A long look
//!   (85 ms of the sound, its frequencies 11.7 Hz apart, a new one every 85 ms; beside the
//!   frames, so nothing comes out later for it) shows the places between them, where the
//!   noise is still alone: at each frequency the least of what the long look holds within
//!   280 Hz of it, each taken with its neighbour on either side, followed over about
//!   0.7 s, and made a mean by [`VALLEY_TO_MEAN`]. A sung vowel, a violin, an organ's chord
//!   keep their floor at the noise so, however long they last; in noise alone it is the
//!   noise itself and holds nothing down.
//!
//! **Quiet tones held** ([`Holding`]). A held sound's upper harmonics often stand only 6 to
//! 10 dB over the noise, and close together. The frames' frequencies are 187.5 Hz apart, each
//! hearing about 280 Hz to either side, so there such harmonics are as even as noise, and
//! where the places between them are narrower than about 60 Hz the noise found there is too
//! high as well. The bounds above let the noise go up by 4 to 8 times (a floor 2 times too
//! high, sound present only from 2 to 4 times the floor), so it took such tones in once the
//! time looked back over held nothing but them. The long looks, followed over about 0.25 s,
//! tell the two apart: noise is even in them, tones are not. How uneven they are is
//! `1 − (mean of the amplitudes)² / mean of the powers` within 140 Hz of a frequency: about
//! 0.04 for noise of any shape, 0.15 to 0.5 for tones 6 dB and more over it.
//! - Where it is [`Holding::uneven`] more than noise has, the noise is held: it may go down,
//!   but not up over what it was when the tones came. (Below 400 Hz what is said of notes
//!   there holds instead.)
//! - A room that gets louder meanwhile is heard at the frequencies that aren't held: what is
//!   held goes up and down by as much as those do in the mean. A few tones don't move that
//!   mean, a fan does.
//! - In noise alone next to nothing is held, so it is followed as fast as it would be, and a
//!   gain is never opened by this: a frequency held for a moment by chance keeps the noise it
//!   has.
//!
//! **Hum or a low note.** Both are steady tones, and the lowest three frequencies hold
//! either. The long look tells them apart by where their tones lie (up to 750 Hz, each to
//! about 0.1 Hz): tones that all lie on multiples of 50 Hz, or all of 60 Hz (within 0.6 Hz
//! and 0.2 %), one of them on the first or second, are hum; any other tone is a note.
//! - Until two looks in a row show no note, the noise below 400 Hz is what lies between the
//!   tones, so a note already sounding at the start stays. Then it is all that is heard
//!   there: rumble, and hum there from the start.
//! - While a note sounds, the noise below 400 Hz stands where it was before it. (It crept up
//!   under a note's lowest tone, its floor always at 2 times it, until the note was noise.)
//! - Once the noise is known, tones on the same multiples are a note too when they are 4
//!   times (6 dB) louder than the hum was, or when there was no hum.
//!
//! So where the two can't be told apart by this, the note is kept and the hum stays: hum that
//! starts later, and a fan's or a motor's own tone that isn't on a multiple. It fails the
//! other way for a note already sounding at the start with all its tones on multiples (one
//! of 100 or 120 Hz exactly, not one of a piano tuned to 440 Hz), which is taken for hum until
//! it ends; and a low note less than about 10 dB over a hum at the same frequencies goes down
//! with it in part.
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
//! What it doesn't do without a learned room: a held sound that is as even as noise in the
//! long looks too (a cymbal, applause, very many notes at once so close that their harmonics
//! run together, a high harmonic bent far and fast) is a broad steady sound as the noise is:
//! the noise creeps up to it and it is turned down by the full amount after 2 to 3 s. Tones
//! less than about 5 dB over the noise go down with it, in part or all. Beside a tone that
//! stays, some of the noise around it comes back. With a learned room none of this holds, and
//! hum goes whenever it starts: learn the room where it is used on music.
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
/// Below this, Hz, what is noise already (hum, rumble) stays noise: its floor may be this
/// many times the noise.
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
const VALLEY_WIDE: usize = 1;
/// How fast the level found there follows from look to look (about 0.7 s), and the noise's
/// mean against it (the least of many is less than their mean: in white noise 0.12 of it).
const VALLEY_FOLLOW: f32 = 0.12;
const VALLEY_TO_MEAN: f32 = 8.2;
/// A floor isn't taken as higher than this many times the noise found between the
/// harmonics.
const VALLEY_OVER: f32 = 2.0;

/// Tones are looked for in the long looks up to this, Hz: as far up as one reaches into the
/// frequencies below [`HUM_BELOW_HZ`].
const TONES_BELOW_HZ: f32 = 750.0;
/// How fast the levels they are looked for in follow, from look to look (about 0.25 s).
const TONES_FOLLOW: f32 = 0.3;
/// A tone is this many times (power) over the least on either side of it: of the
/// frequencies from two away to this many.
const TONE_OVER: f32 = 12.0;
const TONE_SIDE: usize = 5;
/// The first frequency of a long look a tone is looked for at (35 Hz).
const FIRST_TONE: usize = 3;
/// A tone this many times (power: 25 dB) below the loudest isn't counted.
const TONE_COUNTS: f32 = 300.0;
/// The mains' frequencies, Hz, and how far a tone of hum may lie from a multiple of one: this
/// many Hz, and this part of its own.
const MAINS_HZ: [u32; 2] = [50, 60];
const HUM_OFF_HZ: f32 = 0.6;
const HUM_OFF_PART: f32 = 0.002;
/// Tones on the known hum's multiples are a note when the loudest is this many times (power)
/// the hum's.
const HUM_LOUDER: f32 = 4.0;
/// Looks in a row without a note before the noise below [`HUM_BELOW_HZ`] is read.
const CLEAR_LOOKS: u32 = 2;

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

/// How a held sound's quiet tones are kept from being taken for noise while no room is
/// learned (this module's docs, "Quiet tones held"). With a learned room none of it is used.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Holding {
    /// The noise is held where the long looks are this much more uneven than noise is (0–1);
    /// `f32::INFINITY`: nowhere, never.
    pub uneven: f32,
    /// How fast the levels that is read from follow, from look to look (0.3: about 0.25 s).
    /// Slower tells quieter tones from noise, and lets go of a note later.
    pub follow: f32,
    /// How far to either side of a frequency it is read, Hz.
    pub around_hz: f32,
    /// The least part of the frequencies (0–1) that must not be held for them to say how the
    /// room's level moves; with fewer, what is held stands still.
    pub free: f32,
    /// Frequencies up to this say it, Hz: above, there is often no sound at all.
    pub free_below_hz: f32,
}

impl Default for Holding {
    fn default() -> Holding {
        Holding {
            uneven: 0.06,
            follow: 0.3,
            around_hz: 140.0,
            free: 0.25,
            free_below_hz: 20_000.0,
        }
    }
}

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

/// A room's noise as heard ([`LowDelay::learn_stop_into`]), its [`Print`] not made yet: the
/// thread the sound runs on fills one made before and takes no memory for it.
#[derive(Debug, Clone, Default)]
pub struct Learned {
    rate: u32,
    /// The frame's length in samples, and the mean power at each of its frequencies (none:
    /// nothing learned).
    len: usize,
    power: Vec<f32>,
}

impl Learned {
    /// Empty, with room for what a [`LowDelay`] at `rate` Hz learns.
    pub fn with_room(rate: u32) -> Learned {
        let points = latency(rate.max(1)).next_power_of_two();
        Learned {
            power: Vec::with_capacity(points / 2 + 1),
            ..Learned::default()
        }
    }

    /// The print of it; `None` when nothing was learned.
    pub fn print(&self) -> Option<Print> {
        let power = self.power.iter().copied();
        (!self.power.is_empty()).then(|| Print::new(self.rate, power, self.len))
    }
}

/// The tones a long look shows below [`TONES_BELOW_HZ`].
#[derive(Debug, Clone, Copy, Default)]
struct Tones {
    /// The mains' frequency they are all multiples of, if they are.
    mains: Option<u32>,
    /// The loudest one's power; 0: there is none.
    loudest: f32,
}

/// The tones in `power`, a long look's at its lowest frequencies, `apart` Hz from each other.
/// `stretch`: how much further a tone lies from its nearest frequency than it seems.
fn tones(power: &[f32], apart: f32, stretch: f32) -> Tones {
    let least = |of: &[f32]| of.iter().copied().fold(f32::MAX, f32::min);
    let is_tone = |k: usize| {
        let p = power[k];
        let below = &power[k.saturating_sub(TONE_SIDE)..k - 1];
        let above = &power[k + 2..(k + TONE_SIDE + 1).min(power.len())];
        p >= power[k - 1] && p > power[k + 1] && p > TONE_OVER * least(below).max(least(above))
    };
    let places = FIRST_TONE..power.len().saturating_sub(3);
    let mut loudest = 0.0f32;
    for k in places.clone().filter(|&k| is_tone(k)) {
        loudest = loudest.max(power[k]);
    }
    // Between two frequencies by the levels beside it: exact for a Hann window as long as the
    // transform; `stretch` for a shorter one.
    let hz = |k: usize| {
        let (a, b, c) = (power[k - 1].sqrt(), power[k].sqrt(), power[k + 1].sqrt());
        (k as f32 + stretch * 2.0 * (c - a) / (a + 2.0 * b + c)) * apart
    };
    let all_on = |mains: u32| {
        let mains = mains as f32;
        let mut low = false;
        for k in places.clone() {
            if !is_tone(k) || power[k] * TONE_COUNTS <= loudest {
                continue;
            }
            let hz = hz(k);
            let n = (hz / mains).round().max(1.0);
            if (hz - n * mains).abs() > HUM_OFF_HZ + HUM_OFF_PART * hz {
                return false;
            }
            low |= n < 2.5;
        }
        low
    };
    Tones {
        mains: MAINS_HZ.into_iter().find(|&m| all_on(m)),
        loudest,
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
    /// The long looks' power at their lowest frequencies, followed; how far apart those are,
    /// Hz, and [`tones`]' `stretch`; the tones in it.
    low: Vec<f32>,
    long_apart: f32,
    stretch: f32,
    tones: Tones,
    /// Whether they are a note, and the looks in a row that showed none.
    note: bool,
    clear: u32,
    /// Whether the noise below [`HUM_BELOW_HZ`] was read, with what tones in it, and that
    /// noise as it was before the note sounding now (for as many frequencies as lie there).
    low_known: bool,
    hum: Tones,
    kept: Vec<f32>,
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
    /// Where the look in work is: 0 to begin; 1: its transform's next pass (`long_half`),
    /// then what it shows read; 2: where it shows tones; and the frames until the next.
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
    /// Quiet tones held: the settings, and by them how many of the long look's frequencies
    /// either side are read and up to which of the frames' the room's level is.
    holding: Holding,
    around: usize,
    free_to: usize,
    /// The long looks' power at each of their frequencies, followed, over how many of them.
    mean_fine: Vec<f32>,
    mean_looks: u32,
    /// Per frequency of the frames: how uneven that is around it; whether the noise is held
    /// there; and the most it may be then, elsewhere the noise when the floors were last read.
    uneven: Vec<f32>,
    held: Vec<bool>,
    held_at: Vec<f32>,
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
        let long_apart = rate.max(1) as f32 / long.len() as f32;
        let above_hum = (HUM_BELOW_HZ * points as f32 / rate.max(1) as f32).ceil() as usize;
        let tones_to = (TONES_BELOW_HZ / long_apart).ceil() as usize;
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
            low: vec![0.0; tones_to.min(long.len() / 2 + 1)],
            long_apart,
            // (By calculation: right to a hundredth of a frequency for the windows here.)
            stretch: 1.0 + 1.5 * (long.len() as f32 / long_len as f32 - 1.0),
            tones: Tones::default(),
            note: false,
            clear: 0,
            low_known: false,
            hum: Tones::default(),
            kept: vec![0.0; above_hum.min(bins)],
            heard: 0,
            part_frames: 0,
            part: 0,
            since_floors: 0,
            floor: 1.0,
            floor_to: 1.0,
            long_re: vec![0.0; long.len()],
            long_im: vec![0.0; long.len()],
            fine: vec![0.0; long.len() / 2 + 1],
            holding: Holding::default(),
            around: 0,
            free_to: 0,
            mean_fine: vec![0.0; long.len() / 2 + 1],
            mean_looks: 0,
            uneven: vec![0.0; bins],
            held: vec![false; bins],
            held_at: vec![LEAST_NOISE; bins],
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
        d.set_holding(Holding::default());
        d.set_amount(100.0);
        d.reset();
        d
    }

    /// How quiet tones are held while no room is learned, from the next long look on (85 ms).
    /// Nothing made; it outlives a reset.
    pub fn set_holding(&mut self, holding: Holding) {
        let follow = if holding.follow.is_finite() {
            holding.follow.clamp(0.01, 1.0)
        } else {
            Holding::default().follow
        };
        self.holding = Holding { follow, ..holding };
        // (At least its neighbours, and no further than to the frames' next but one.)
        self.around = ((holding.around_hz / self.long_apart).round() as usize).clamp(1, 2 * LONG);
        let apart = self.rate as f32 / self.re.len() as f32;
        self.free_to = ((holding.free_below_hz / apart) as usize)
            .saturating_add(1)
            .clamp(self.kept.len(), self.noise.len());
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
        (self.note, self.clear, self.low_known) = (false, 0, false);
        self.mean_fine.fill(0.0);
        self.mean_looks = 0;
        self.held.fill(false);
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
        let mut heard = Learned::with_room(self.rate);
        self.learn_stop_into(&mut heard);
        heard.print()
    }

    /// [`LowDelay::learn_stop`] with the print left to be made elsewhere: what was heard
    /// into `heard` (emptied when there is nothing to give), and whether anything was. With
    /// [`Learned::with_room`] at this one's rate no memory is taken.
    pub fn learn_stop_into(&mut self, heard: &mut Learned) -> bool {
        heard.power.clear();
        if !self.learning || self.learn_frames < LEARN_LEAST {
            return false;
        }
        self.learning = false;
        (heard.rate, heard.len) = (self.rate, self.input.len());
        heard.power.extend_from_slice(&self.learned);
        true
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
        // (The tones are looked for anew: with a print there are no looks.)
        self.clear = 0;
        self.mean_looks = 0;
        self.held.fill(false);
        if print.is_some() {
            self.known = true;
            self.noise.copy_from_slice(&self.print_at);
        }
        self.print = print;
    }

    /// The print set held as `print`, one with the same levels: nothing of the sound
    /// changes, and the copy held until now is let go. Nothing done with another print.
    pub fn hold_print(&mut self, print: Option<&Print>) {
        if self.print.as_ref() == print {
            self.print = print.cloned();
        }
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
        if self.long_step == 2 {
            self.find_held();
            self.long_step = 0;
            return;
        }
        if self.long_half < self.long.len() {
            self.long_half = self
                .long
                .pass(&mut self.long_re, &mut self.long_im, self.long_half);
            return;
        }
        self.read_long();
        self.long_step = 2;
    }

    /// What a long look shows: at each of the frames' frequencies, the least its own
    /// frequencies around there hold (each with those next to it). Between a held note's
    /// harmonics that is the noise; in noise alone it is the noise too. And whether a note
    /// sounds low down.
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
        for (j, w) in wide.iter_mut().enumerate() {
            let from = j.saturating_sub(VALLEY_WIDE);
            let to = (j + VALLEY_WIDE + 1).min(fine);
            *w = self.fine[from..to].iter().sum::<f32>() / (to - from) as f32;
        }
        let follow = VALLEY_FOLLOW.max(1.0 / (self.looks + 1) as f32);
        let follow_low = TONES_FOLLOW.max(1.0 / (self.looks + 1) as f32);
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
        for (low, &p) in self.low.iter_mut().zip(&self.fine) {
            *low += follow_low * (p - *low);
        }
        self.tones = tones(&self.low, self.long_apart, self.stretch);
        self.note = self.is_note();
        self.clear = if self.note {
            0
        } else {
            self.clear.saturating_add(1)
        };
    }

    /// Where the long looks show tones, however quiet and close together: there the noise is
    /// held (this module's docs).
    fn find_held(&mut self) {
        let Holding { uneven, follow, .. } = self.holding;
        self.mean_looks = self.mean_looks.saturating_add(1);
        let first = 1.0 / self.mean_looks as f32;
        for (mean, &p) in self.mean_fine.iter_mut().zip(&self.fine) {
            *mean += follow.max(first) * (p - *mean);
        }
        // (Where there is next to no sound there is nothing to tell.)
        let least = LEAST_NOISE / self.long_to_level;
        let fine = self.mean_fine.len();
        for (k, to) in self.uneven.iter_mut().enumerate() {
            let at = k * LONG;
            let around =
                &self.mean_fine[at.saturating_sub(self.around)..(at + self.around + 1).min(fine)];
            let (mut powers, mut amplitudes) = (0.0f32, 0.0f32);
            for &p in around {
                powers += p;
                amplitudes += p.sqrt();
            }
            let n = around.len() as f32;
            *to = if powers > least * n {
                1.0 - amplitudes * amplitudes / (n * powers)
            } else {
                0.0
            };
        }
        // What noise has: a quarter of one over the looks the mean is worth.
        let of_noise = 0.25 * first.max(follow / (2.0 - follow));
        let low = self.kept.len();
        for (k, held) in self.held.iter_mut().enumerate() {
            *held = k >= low && with_next(&self.uneven, k) > of_noise + uneven;
        }
    }

    /// Whether the tones low down are a note and not hum (this module's docs).
    fn is_note(&self) -> bool {
        if self.tones.loudest <= 0.0 {
            return false;
        }
        if self.tones.mains.is_none() {
            return true;
        }
        let known = self.hum;
        self.low_known
            && (known.mains != self.tones.mains || self.tones.loudest > HUM_LOUDER * known.loudest)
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
        self.low_known &= !self.anew;
        // (The noise low down: once no note sounds, whatever is there.)
        let read_low = !self.low_known && self.clear >= CLEAR_LOOKS;
        if read_low {
            (self.low_known, self.hum) = (true, self.tones);
        }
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
            let low = k < self.kept.len();
            if low && read_low {
                self.noise[k] = heard.max(LEAST_NOISE);
            } else if self.anew {
                self.noise[k] = heard.min(most).max(LEAST_NOISE);
            }
            if low && self.low_known {
                if !self.note {
                    self.kept[k] = self.noise[k];
                }
                most = most.max(HUM_RISE * self.kept[k]);
            }
            let bottom = heard.min(most);
            if bottom > FAR * self.noise[k] {
                self.noise[k] *= CREEP;
            }
            self.bottom[k] = bottom.min(FAR * self.noise[k]).max(LEAST_NOISE);
        }
        self.move_held();
        (self.known, self.anew) = (true, false);
    }

    /// The most the noise may be where it is held, moved as the noise did elsewhere since the
    /// last time; where it isn't held, the noise now.
    fn move_held(&mut self) {
        let mut by = 1.0;
        if !self.anew && self.held.contains(&true) {
            let span = self.kept.len()..self.free_to;
            let (mut sum, mut free) = (0.0f32, 0usize);
            for ((&noise, &was), &held) in self.noise[span.clone()]
                .iter()
                .zip(&self.held_at[span.clone()])
                .zip(&self.held[span.clone()])
            {
                if !held {
                    sum += (noise / was).ln();
                    free += 1;
                }
            }
            // (The mean of the logarithms: noise that only wanders adds up to nothing.)
            if free > 0 && free as f32 >= self.holding.free * span.len() as f32 {
                by = (sum / free as f32).exp();
            }
        }
        for ((most, &noise), &held) in self.held_at.iter_mut().zip(&self.noise).zip(&self.held) {
            *most = if held && !self.anew {
                (*most * by).max(LEAST_NOISE)
            } else {
                noise
            };
        }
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
        if self.low_known && self.note {
            for (noise, &kept) in self.noise.iter_mut().zip(&self.kept) {
                *noise = noise.min(kept);
            }
        }
        for ((noise, &most), &held) in self.noise.iter_mut().zip(&self.held_at).zip(&self.held) {
            if held {
                *noise = noise.min(most);
            }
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

    /// Noise whose level falls towards the high frequencies, as a fan's: white noise through
    /// a low pass at 300 Hz, with a little of it as it was.
    fn fan(n: usize, amp: f64, seed: u32, rate: u32) -> Vec<f32> {
        let mut noise = white(seed);
        let part = 1.0 - (-std::f64::consts::TAU * 300.0 / f64::from(rate)).exp();
        let mut low = 0.0f64;
        (0..n)
            .map(|_| {
                let w = f64::from(noise());
                low += part * (w - low);
                (amp * (5.0 * low + 0.1 * w)) as f32
            })
            .collect()
    }

    /// Noise falling by about 3 dB an octave: four low passes, each with less of it.
    fn pink(n: usize, amp: f64, seed: u32, rate: u32) -> Vec<f32> {
        let mut noise = white(seed);
        let ways = [40.0f64, 200.0, 1000.0, 5000.0].map(|hz| {
            let part = 1.0 - (-std::f64::consts::TAU * hz / f64::from(rate)).exp();
            (part, 20.0 / hz.sqrt())
        });
        let mut low = [0.0f64; 4];
        (0..n)
            .map(|_| {
                let w = f64::from(noise());
                let mut sum = 0.0;
                for (low, (part, gain)) in low.iter_mut().zip(ways) {
                    *low += part * (w - *low);
                    sum += gain * *low;
                }
                (amp * sum) as f32
            })
            .collect()
    }

    /// `x` with `y` added from sample `from` on.
    fn laid(mut x: Vec<f32>, y: &[f32], from: usize) -> Vec<f32> {
        for (v, t) in x[from..].iter_mut().zip(y) {
            *v += t;
        }
        x
    }

    /// Hum at `hz` and 2, 3 and 4 times it, each as much less loud.
    fn hum(hz: f64, amp: f64, seconds: usize, rate: u32) -> Vec<f32> {
        notes(rate, seconds, &[(hz, 4, 0.0)], amp)
    }

    /// How much of `part` is left in `y`, dB.
    fn left_of(y: &[f32], part: &[f32]) -> f64 {
        let product = |a: &[f32], b: &[f32]| -> f64 {
            let both = a.iter().zip(b);
            both.map(|(a, b)| f64::from(*a) * f64::from(*b)).sum()
        };
        let left = product(y, part) / product(part, part);
        20.0 * left.max(1e-6).log10()
    }

    /// Notes held for 14 s from `start` s on, laid over `room`: a second, 6 and 13 s after
    /// they began all of it and each note's lowest tone are within a dB of what they were.
    fn stays(name: &str, rate: u32, room: Vec<f32>, start: usize, held: &Held) {
        let r = rate as usize;
        let x = laid(room, &notes(rate, 14, held, 0.05), start * r);
        let y = through(&mut LowDelay::new(rate), &x);
        let lowest: Vec<Vec<f32>> = held
            .iter()
            .map(|&(hz, _, bend)| notes(rate, 14, &[(hz, 1, bend)], 0.05))
            .collect();
        for s in [1, 6, 13] {
            let of_note = s * r..(s + 1) * r - r / 10;
            let span = start * r + of_note.start..start * r + of_note.end;
            let all = db(mean_power(&y[span.clone()]), mean_power(&x[span.clone()]));
            assert!(all.abs() < 1.0, "{name}, {rate}: {all:.1} dB after {s} s");
            for (part, (hz, ..)) in lowest.iter().zip(held) {
                let left = left_of(&y[span.clone()], &part[of_note.clone()]);
                assert!(
                    left.abs() < 1.0,
                    "{name}, {rate}: its {hz} Hz by {left:.1} dB after {s} s"
                );
            }
        }
    }

    /// Without a learned room, over a fan's noise: a held note keeps its lowest tone, not
    /// only its harmonics (a violin's 440 Hz with next to no vibrato lost 18 dB of it, notes
    /// at 80 and 500 Hz as much), from 80 Hz to 2 kHz, with a vibrato of up to 30 cents and
    /// without, with harmonics and without.
    #[test]
    fn a_held_note_keeps_its_lowest_tone() {
        let violin = (440.0, 16, 0.0041);
        for (rate, note) in [
            (44_100, violin),
            (48_000, violin),
            (96_000, violin),
            (48_000, (80.0, 12, 0.0)),
            (48_000, (80.0, 1, 0.0175)),
            (48_000, (110.0, 12, 0.0175)),
            (48_000, (500.0, 12, 0.0)),
            (48_000, (1000.0, 1, 0.0175)),
            (48_000, (2000.0, 6, 0.0)),
        ] {
            let room = fan(16 * rate as usize, 0.003, 0xabcd_1234, rate);
            stays("a note", rate, room, 2, &[note]);
        }
    }

    /// The same in noise only 13 dB under the note.
    #[test]
    fn a_held_note_in_loud_noise_keeps_its_lowest_tone() {
        let mut noise = white(0xabcd_1234);
        let room = (0..16 * 48_000).map(|_| 0.02 * noise()).collect();
        stays("a violin", 48_000, room, 2, &[(440.0, 16, 0.0041)]);
    }

    /// Chords of three notes, low ones too, whose harmonics leave little room between them
    /// (the lowest was down by 20 dB after 13 s).
    #[test]
    fn a_held_chord_of_three_notes_stays() {
        for (rate, hz, harmonics, bend) in [
            (44_100, 82.4, 16, 0.0),
            (48_000, 82.4, 16, 0.0),
            (48_000, 110.0, 12, 0.0175),
            (48_000, 261.6, 1, 0.0),
        ] {
            let mut noise = white(0xabcd_1234);
            let room = (0..16 * rate as usize).map(|_| 0.003 * noise()).collect();
            let chord = [1.0, 1.26, 1.498].map(|part| (hz * part, harmonics, bend));
            stays("a chord", rate, room, 2, &chord);
        }
    }

    /// A note that is there from the first sample, or the first sound after silence, isn't
    /// taken for hum (it was, until it ended).
    #[test]
    fn a_note_already_sounding_stays() {
        let r = 48_000;
        for note in [(110.0, 12, 0.0), (440.0, 16, 0.0041)] {
            let mut noise = white(0xabcd_1234);
            let room = (0..14 * r).map(|_| 0.003 * noise()).collect();
            stays("from the start", 48_000, room, 0, &[note]);
        }
        let vowel = (220.0, 20, 0.02);
        stays("after silence", 48_000, vec![0.0; 15 * r], 1, &[vowel]);
    }

    /// What tells hum from a low note at the start: tones on multiples of 50 or 60 Hz go,
    /// those of the notes next to them stay.
    #[test]
    fn mains_hum_goes_and_the_notes_beside_it_stay() {
        for (hz, rates, goes) in [
            (50.0, &RATES[..], true),
            (60.0, &RATES[..], true),
            // (Mains a little off.)
            (49.95, &RATES[1..2], true),
            // (Both as hum: a rectifier's.)
            (120.0, &RATES[1..2], true),
            (49.0, &RATES[1..2], false),
            (98.0, &RATES[..], false),
            (123.47, &RATES[..], false),
        ] {
            for &rate in rates {
                let r = rate as usize;
                let mut noise = white(0x4a11);
                let room = (0..4 * r).map(|_| 0.002 * noise()).collect();
                let x = laid(room, &hum(hz, 0.02, 4, rate), 0);
                let y = through(&mut LowDelay::new(rate), &x);
                let lowest = notes(rate, 4, &[(hz, 1, 0.0)], 0.02);
                let span = 2 * r..4 * r - r / 10;
                let by = left_of(&y[span.clone()], &lowest[span]);
                if goes {
                    assert!(by < -18.0, "{hz} Hz, {rate}: {by:.1} dB");
                } else {
                    assert!(by.abs() < 1.0, "{hz} Hz, {rate}: {by:.1} dB");
                }
            }
        }
    }

    /// Over a hum known from the start a louder low note stays, on the hum's own frequency
    /// too, and once it ends the hum is down again at once.
    #[test]
    fn a_note_over_hum_stays_and_the_hum_after_it_goes() {
        let r = 48_000;
        for hz in [110.0, 120.0] {
            let mut noise = white(0x4a11);
            let room: Vec<f32> = (0..12 * r).map(|_| 0.002 * noise()).collect();
            let humming = laid(room, &hum(60.0, 0.006, 12, 48_000), 0);
            let x = laid(humming, &notes(48_000, 5, &[(hz, 12, 0.0)], 0.05), 3 * r);
            let y = through(&mut LowDelay::new(48_000), &x);
            let by =
                |from: usize, to: usize| db(mean_power(&y[from..to]), mean_power(&x[from..to]));
            assert!(by(r, 3 * r) < -18.0, "{hz} Hz, the hum before it");
            for s in [4, 7] {
                let by = by(s * r, (s + 1) * r - r / 10);
                assert!(by > -1.0, "{hz} Hz, {s} s: {by:.1} dB");
            }
            let after = by(8 * r + r / 4, 9 * r);
            assert!(after < -18.0, "{hz} Hz, the hum after it: {after:.1} dB");
        }
    }

    /// Hum that starts later can't be told from a held note and stays, but in a room learned
    /// with it, where it goes.
    #[test]
    fn hum_that_starts_later_goes_only_in_a_learned_room() {
        let r = 48_000;
        let mut noise = white(0x4a11);
        let mut some = |n: usize| -> Vec<f32> { (0..n).map(|_| 0.002 * noise()).collect() };
        let mut learner = LowDelay::new(48_000);
        learner.learn_start();
        learner.run(&mut laid(some(3 * r), &hum(60.0, 0.02, 3, 48_000), 0));
        let print = learner.learn_stop().unwrap();
        let x = laid(some(8 * r), &hum(60.0, 0.02, 5, 48_000), 3 * r);
        let left = |print: Option<Print>| {
            let mut d = LowDelay::new(48_000);
            d.set_print(print);
            let y = through(&mut d, &x);
            let span = 5 * r..8 * r - r / 10;
            db(mean_power(&y[span.clone()]), mean_power(&x[span]))
        };
        let (unlearned, learned) = (left(None), left(Some(print)));
        assert!(unlearned > -1.0, "not learned: {unlearned:.1} dB");
        assert!(learned < -18.0, "learned: {learned:.1} dB");
    }

    /// Steady noise goes down as far as before held notes were kept, and as soon: by over
    /// 20 dB from 0.4 s on.
    #[test]
    fn steady_noise_goes_down_soon() {
        let r = 48_000;
        let mut noise = white(0x4a11);
        for (name, x) in [
            ("white", (0..5 * r).map(|_| 0.02 * noise()).collect()),
            ("pink", pink(5 * r, 0.02, 0x4a11, 48_000)),
            ("a fan", fan(5 * r, 0.02, 0x4a11, 48_000)),
        ] {
            let y: Vec<f32> = through(&mut LowDelay::new(48_000), &x);
            for (from, to) in [(2 * r / 5, r), (r, 2 * r), (2 * r, 5 * r - r / 10)] {
                let by = db(mean_power(&y[from..to]), mean_power(&x[from..to]));
                assert!(by < -20.0, "{name} from sample {from}: {by:.1} dB");
            }
        }
    }

    /// A fan switched on, over 20 dB louder than the room was, is noise after 6 seconds (the
    /// first 12 dB at once, then 6 dB a second).
    #[test]
    fn a_fan_switched_on_is_learned() {
        let r = 48_000;
        let mut noise = white(0x4a11);
        let room = (0..13 * r).map(|_| 0.002 * noise()).collect();
        let x = laid(room, &fan(9 * r, 0.03, 0x4a11, 48_000), 4 * r);
        let y = through(&mut LowDelay::new(48_000), &x);
        let span = 10 * r..13 * r - r / 10;
        let by = db(mean_power(&y[span.clone()]), mean_power(&x[span]));
        assert!(by < -20.0, "{by:.1} dB");
    }

    /// Short vowels with pauses of 0.2 s: from the third second on the noise in the pauses
    /// is down as in noise alone (it doesn't come up with each word), and each vowel is as
    /// loud as it was.
    #[test]
    fn the_noise_stays_down_in_speechs_pauses() {
        let r = 48_000;
        let mut vowels = notes(48_000, 8, &[(130.0, 20, 0.0175)], 0.05);
        for (k, v) in vowels.iter_mut().enumerate() {
            if k < r || k % (r / 2) >= 3 * r / 10 {
                *v = 0.0;
            }
        }
        let x = laid(fan(8 * r, 0.004, 0x4a11, 48_000), &vowels, 0);
        let y = through(&mut LowDelay::new(48_000), &x);
        for n in 6..15 {
            let at = n * r / 2;
            let by = |from: usize, to: usize| {
                let span = at + from * r / 100..at + to * r / 100;
                db(mean_power(&y[span.clone()]), mean_power(&x[span]))
            };
            let (vowel, pause) = (by(2, 28), by(36, 49));
            assert!(vowel.abs() < 1.0, "vowel {n}: {vowel:.1} dB");
            assert!(pause < -18.0, "the pause after vowel {n}: {pause:.1} dB");
        }
    }

    /// Nothing held: the noise followed by the floors alone.
    const NOT_HELD: Holding = Holding {
        uneven: f32::INFINITY,
        follow: 0.3,
        around_hz: 140.0,
        free: 0.25,
        free_below_hz: 20_000.0,
    };

    /// `x` as loud as `level` dB (0: a mean power of 1).
    fn at_level(mut x: Vec<f32>, level: f64) -> Vec<f32> {
        let by = (10f64.powf(level / 10.0) / mean_power(&x)).sqrt() as f32;
        x.iter_mut().for_each(|v| *v *= by);
        x
    }

    /// A pad: a chord of four notes, each played by three voices a little apart, so that high
    /// up its tones lie closer together than the frames tell apart. Each harmonic as loud as
    /// its number says less, those from 1 kHz on `upper` times that, up to 8 kHz.
    fn pad(rate: u32, seconds: usize, upper: f64) -> Vec<f32> {
        const POINTS: usize = 8192;
        let mut x = vec![0.0f32; seconds * rate as usize];
        for note in [130.8, 164.8, 196.0, 261.6] {
            for part in [0.996, 1.0, 1.0044] {
                let hz: f64 = note * part;
                // One cycle, and its first point again.
                let cycle: Vec<f64> = (0..=POINTS)
                    .map(|p| {
                        let turn = std::f64::consts::TAU * p as f64 / POINTS as f64;
                        (1u32..)
                            .take_while(|&h| f64::from(h) * hz < 8000.0)
                            .map(|h| {
                                let h = f64::from(h);
                                let amp = if h * hz < 1000.0 { 1.0 } else { upper };
                                amp * (turn * h).sin() / h
                            })
                            .sum()
                    })
                    .collect();
                for (k, v) in x.iter_mut().enumerate() {
                    let at = (k as f64 * hz / f64::from(rate)).fract() * POINTS as f64;
                    let p = (at as usize).min(POINTS - 1);
                    *v += (cycle[p] + (cycle[p + 1] - cycle[p]) * (at - p as f64)) as f32;
                }
            }
        }
        x
    }

    /// The power in the octave around `hz`.
    fn octave(x: &[f32], hz: f64, rate: u32) -> f64 {
        let fft = Fft::new(4096);
        let points = fft.len();
        let place = |hz: f64| (hz * points as f64 / f64::from(rate)) as usize;
        let span = place(hz / std::f64::consts::SQRT_2)..place(hz * std::f64::consts::SQRT_2);
        let mut power = 0.0;
        for part in x.chunks_exact(points) {
            let mut re: Vec<f32> = part
                .iter()
                .enumerate()
                .map(|(k, v)| {
                    let turn = std::f64::consts::TAU * k as f64 / points as f64;
                    v * (0.5 - 0.5 * turn.cos()) as f32
                })
                .collect();
            let mut im = vec![0.0f32; points];
            fft.run(&mut re, &mut im);
            power += span
                .clone()
                .map(|k| f64::from(re[k]).powi(2) + f64::from(im[k]).powi(2))
                .sum::<f64>();
        }
        power
    }

    /// `x` through one that holds as `holding` says, at `rate`.
    fn held_by(holding: Holding, x: &[f32], rate: u32) -> Vec<f32> {
        let mut d = LowDelay::new(rate);
        d.set_holding(holding);
        through(&mut d, x)
    }

    /// How far the octave around `hz` is down in `y`, dB, of what it was in `x`: over a second
    /// from `tenths` tenths of a second after a note that began at 2 s.
    fn octave_down(y: &[f32], x: &[f32], hz: f64, tenths: usize, rate: u32) -> f64 {
        let r = rate as usize;
        let from = 2 * r + tenths * r / 10;
        let span = from..from + r;
        db(
            octave(&y[span.clone()], hz, rate),
            octave(&x[span], hz, rate),
        )
    }

    /// How far the noise is down, dB, before a note that began at 2 s, and in the last second,
    /// which begins 2 s after it.
    fn noise_down(y: &[f32], x: &[f32], rate: u32) -> [f64; 2] {
        let r = rate as usize;
        [2 * r, x.len()].map(|to| {
            let span = to - r..to - r / 20;
            db(mean_power(&y[span.clone()]), mean_power(&x[span]))
        })
    }

    /// A pad held for `seconds` over noise of `room` dB, its harmonics from 1 kHz on `upper`
    /// times as loud (its octaves at 2 and 4 kHz are then 7 to 11 dB over the noise): after
    /// 4, 8 and 16 s, as far as it is held so long, each of the two is no more than 3.5 dB
    /// down (a tone 6 dB over a noise known exactly goes down by 2 to 3) and no further than
    /// after 4; and the noise before it and 2 s after it is down by 18 dB. Gives the sound,
    /// and how far down the noise was.
    fn pad_stays(rate: u32, room: f64, upper: f64, seconds: usize) -> (Vec<f32>, [f64; 2]) {
        let r = rate as usize;
        let noise = at_level(pink((seconds + 5) * r, 1.0, 0x4a11, rate), room);
        let chord = at_level(pad(rate, seconds, upper), -20.0);
        let x = laid(noise.clone(), &chord, 2 * r);
        let y = held_by(Holding::default(), &x, rate);
        for hz in [2000.0, 4000.0] {
            let over = db(
                octave(&chord[r..(seconds - 1) * r], hz, rate),
                octave(&noise[3 * r..(seconds + 1) * r], hz, rate),
            );
            assert!((6.5..11.5).contains(&over), "{rate}, {hz} Hz: {over:.1} dB");
            let first = octave_down(&y, &x, hz, 35, rate);
            for tenths in [35, 75, 149] {
                if tenths + 10 >= seconds * 10 {
                    continue;
                }
                let by = octave_down(&y, &x, hz, tenths, rate);
                assert!(
                    (-3.5..0.5).contains(&by) && by > first - 0.7,
                    "{rate}, {room} dB, {hz} Hz: {by:.1} dB after {tenths} tenths of a second, \
                     {first:.1} after 35"
                );
            }
        }
        let noise = noise_down(&y, &x, rate);
        assert!(
            noise.iter().all(|by| *by < -18.0),
            "{rate}: the noise by {noise:.1?} dB"
        );
        (x, noise)
    }

    /// Without a learned room a pad held for 16 s keeps its upper octaves ([`pad_stays`]);
    /// with nothing held they are gone. The noise before and after it goes down as far as
    /// with nothing held.
    fn pad_stays_and_would_not(room: f64, upper: f64) {
        let (x, noise) = pad_stays(48_000, room, upper, 16);
        let old = held_by(NOT_HELD, &x, 48_000);
        for hz in [2000.0, 4000.0] {
            let by = octave_down(&old, &x, hz, 149, 48_000);
            assert!(by < -10.0, "nothing held, {hz} Hz: {by:.1} dB");
        }
        for (new, old) in noise.into_iter().zip(noise_down(&old, &x, 48_000)) {
            assert!(
                new < old + 1.0,
                "the noise: {new:.1} dB, nothing held {old:.1} dB"
            );
        }
    }

    #[test]
    fn a_held_pads_quiet_upper_octaves_stay_in_a_quiet_room() {
        pad_stays_and_would_not(-46.0, 0.237);
    }

    #[test]
    fn a_held_pads_quiet_upper_octaves_stay_in_a_loud_room() {
        pad_stays_and_would_not(-36.0, 0.75);
    }

    /// At the other rates too, held for 6 s.
    #[test]
    fn a_held_pads_quiet_upper_octaves_stay_at_other_rates() {
        for rate in [44_100, 96_000] {
            pad_stays(rate, -36.0, 0.75, 6);
        }
    }

    /// The same for a sung vowel with a wide vibrato in the loud room. Its highest harmonics
    /// bend by up to 100 Hz to either side and run together in part: 4.5 dB, and no further
    /// down the longer it lasts.
    #[test]
    fn a_held_vowels_quiet_upper_octaves_stay() {
        let rate = 48_000;
        let r = rate as usize;
        let noise = at_level(pink(18 * r, 1.0, 0x4a11, rate), -36.0);
        let vowel = at_level(notes(rate, 16, &[(220.0, 26, 0.02)], 0.05), -20.0);
        let x = laid(noise, &vowel, 2 * r);
        let y = held_by(Holding::default(), &x, rate);
        for (hz, most) in [(1000.0, 1.0), (2000.0, 1.5), (4000.0, 4.5)] {
            let by = [35, 75, 149].map(|tenths| octave_down(&y, &x, hz, tenths, rate));
            assert!(
                by.iter().all(|by| (-most..0.5).contains(by)),
                "{hz} Hz: by {by:.1?} dB after 4, 8 and 16 s"
            );
            assert!(by[2] > by[0] - 0.7, "{hz} Hz: {by:.1?} dB");
        }
    }

    /// A room that gets 10 dB louder at all frequencies is down again 2 s later, as with
    /// nothing held.
    #[test]
    fn a_room_ten_db_louder_is_followed() {
        for rate in RATES {
            let r = rate as usize;
            let mut x = pink(9 * r, 0.02, 0x4a11, rate);
            x[4 * r..].iter_mut().for_each(|v| *v *= 10f32.sqrt());
            let of = |holding: Holding| {
                let y = held_by(holding, &x, rate);
                let span = 6 * r..9 * r - r / 10;
                db(mean_power(&y[span.clone()]), mean_power(&x[span]))
            };
            let (new, old) = (of(Holding::default()), of(NOT_HELD));
            assert!(
                new < -18.0 && new < old + 1.0,
                "{rate}: {new:.1} dB, nothing held {old:.1} dB"
            );
        }
    }

    /// A room that gets 10 dB louder under speech and under a held chord is followed there
    /// too, by what the frequencies without tones say: the noise in the speech's pauses and
    /// after the chord is down as far as with nothing held, within a dB.
    #[test]
    fn a_louder_room_is_followed_under_what_is_held() {
        let r = 48_000;
        let louder = |mut x: Vec<f32>, from: usize| {
            x[from..].iter_mut().for_each(|v| *v *= 10f32.sqrt());
            x
        };
        let mut vowels = notes(48_000, 10, &[(130.0, 20, 0.0175)], 0.05);
        for (k, v) in vowels.iter_mut().enumerate() {
            if k < r || k % (r / 2) >= 3 * r / 10 {
                *v = 0.0;
            }
        }
        let room = louder(pink(10 * r, 0.004, 0x4a11, 48_000), 4 * r);
        let speech = laid(room, &vowels, 0);
        let pauses: Vec<_> = (13..20)
            .map(|n| n * r / 2 + 36 * r / 100..n * r / 2 + 49 * r / 100)
            .collect();
        let chord = [130.8, 164.8, 196.0].map(|hz| (hz, 30, 0.0));
        let room = louder(pink(10 * r, 0.004, 0x4a11, 48_000), 5 * r);
        let held = laid(room, &notes(48_000, 6, &chord, 0.03), 2 * r);
        let after = vec![8 * r + r / 4..9 * r, 9 * r..10 * r - r / 10];
        for (name, x, spans) in [("speech", speech, pauses), ("a chord", held, after)] {
            let of = |holding: Holding| -> Vec<f64> {
                let y = held_by(holding, &x, 48_000);
                let of = |s: &std::ops::Range<usize>| {
                    db(mean_power(&y[s.clone()]), mean_power(&x[s.clone()]))
                };
                spans.iter().map(of).collect()
            };
            let (new, old) = (of(Holding::default()), of(NOT_HELD));
            for (n, (new, old)) in new.iter().zip(&old).enumerate() {
                assert!(
                    *new < old + 1.0,
                    "{name}, {n}: {new:.1} dB, nothing held {old:.1} dB"
                );
            }
        }
    }

    /// With a learned room nothing of this is used: whatever the holding, held nowhere (as
    /// it was before there was any) or everywhere, the same samples come out. Without one
    /// it makes a difference.
    #[test]
    fn holding_changes_nothing_in_a_learned_room() {
        let r = 48_000;
        let noise = at_level(pink(6 * r, 1.0, 0x4a11, 48_000), -36.0);
        let mut learner = LowDelay::new(48_000);
        learner.learn_start();
        learner.run(&mut noise[..2 * r].to_vec());
        let print = learner.learn_stop().unwrap();
        let x = laid(noise, &at_level(pad(48_000, 4, 0.75), -20.0), 2 * r);
        let everywhere = Holding {
            uneven: -1.0,
            ..Holding::default()
        };
        let of = |holding: Holding, print: Option<&Print>| {
            let mut d = LowDelay::new(48_000);
            d.set_holding(holding);
            d.set_print(print.cloned());
            through(&mut d, &x)
        };
        let (learned, not) = (of(NOT_HELD, Some(&print)), of(NOT_HELD, None));
        for holding in [Holding::default(), everywhere] {
            assert!(of(holding, Some(&print)) == learned, "{holding:?}");
            assert!(of(holding, None) != not, "{holding:?}");
        }
    }

    /// Settings that make no sense leave it working.
    #[test]
    fn odd_holdings_dont_poison_it() {
        let x = pink(48_000, 0.02, 0x4a11, 48_000);
        for bad in [f32::NAN, f32::INFINITY, -1.0, 0.0] {
            let y = held_by(
                Holding {
                    uneven: bad,
                    follow: bad,
                    around_hz: bad,
                    free: bad,
                    free_below_hz: bad,
                },
                &x,
                48_000,
            );
            assert!(y.iter().all(|v| v.is_finite()), "{bad}");
            assert!(mean_power(&y) > 0.0, "{bad}");
        }
    }
}
