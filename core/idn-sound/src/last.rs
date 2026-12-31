//! The last stage of an output: gain, peak control, dither.
//!
//! Whatever was mixed, an output ends here, so that what reaches a card, a file or an
//! encoder is never over full scale and never worse than its word length allows.
//!
//! - **Gain** is moved to by the sample, never in a step.
//! - **Peak control.** No sample leaves above the ceiling, and neither does the sound
//!   between two samples (a converter after us makes that sound real: two samples of
//!   0.9 can have 1.2 between them). The level between samples is worked out at four
//!   places for each sample, by a short filter. All channels of the output are turned
//!   down together, so the picture between them does not move.
//! - **Looking ahead.** With a look-ahead the sound is held back that long, and the
//!   gain is already down when a peak arrives: it goes down in a straight line over the
//!   look-ahead and comes back slowly, so nothing is clipped and nothing is heard but
//!   the lower level. That time is delay, and is stated ([`Last::delay_ns`]). With no
//!   look-ahead the gain goes down at the peak itself: no delay, and a loud peak is
//!   bent (only whole samples are looked at then).
//! - **Dither** for an output of 16 or 24 bits: noise of two steps' width at most,
//!   added before the samples are rounded elsewhere, so that the rounding does not
//!   follow the sound. Digital silence stays digital silence.
//! - **Counted:** how often the gain had to come down, by how much at most, and how
//!   many samples still had to be cut (none, unless the settings are out of proportion).
//!
//! After it is made, a stage allocates nothing, locks nothing and waits for nothing.

use crate::time::{length_ns, samples_up};

/// How many samples each side of a place the level between samples is worked out from.
const HALF: usize = 6;
/// How many samples that takes in all.
const TAPS: usize = 2 * HALF;
/// The places between two samples that are looked at.
const BETWEEN: usize = 3;
/// How long a change of gain takes, in nanoseconds.
const GAIN_NS: i64 = 5_000_000;

/// How an output's last stage works.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LastSettings {
    /// The highest level that leaves, in dB below full scale (0 or less). The default,
    /// -1, leaves room for what a later converter or codec adds.
    pub ceiling_db: f32,
    /// How far the stage looks ahead, in nanoseconds: the delay it adds. 0: none, and
    /// peaks are bent. Otherwise at least eight samples.
    pub look_ahead_ns: i64,
    /// How fast the gain comes back after a peak: the time to come back by two thirds,
    /// in milliseconds.
    pub release_ms: f32,
    /// The word length the output is rounded to after this stage (16 or 24), for
    /// dither. `None`: none (a float output, or 32 bits).
    pub bits: Option<u8>,
}

impl Default for LastSettings {
    fn default() -> Self {
        Self {
            ceiling_db: -1.0,
            look_ahead_ns: 1_000_000,
            release_ms: 120.0,
            bits: None,
        }
    }
}

/// What a last stage has done since it was made.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LastStats {
    /// How often the gain had to come down: each time it left full gain.
    pub limited: u64,
    /// For how many samples it was down.
    pub limited_samples: u64,
    /// The most it was down by, in dB (0 or more).
    pub most_db: f32,
    /// Samples that were still over the ceiling after it and were cut. Always 0 unless
    /// a setting is out of all proportion.
    pub cut: u64,
}

/// The last stage of one output of some channels. See the module's text.
pub struct Last {
    settings: LastSettings,
    rate: u32,
    ceiling: f32,
    /// The delay in samples, and how many samples the gain takes to come down.
    delay: usize,
    window: usize,
    /// The weights for the places between samples: for each place, one for each of the
    /// last [`TAPS`] samples, the newest first. And the most they can make of sound of
    /// height 1.
    between: [[f32; TAPS]; BETWEEN],
    most_between: f32,
    /// Each channel's last samples after the gain, as a ring. All are written at the
    /// same place.
    past: Vec<Box<[f32]>>,
    at: usize,
    mask: usize,
    /// How many samples in a row could not have been over the ceiling between them.
    low: usize,
    /// The level between the two samples before the newest pair.
    before: f32,
    /// The lowest gain wanted of the last `window` samples: (when, gain), oldest and
    /// lowest first.
    lowest: Box<[(u64, f32)]>,
    lowest_from: usize,
    lowest_len: usize,
    /// The gain after the slow way back, and its last `window` values with their sum.
    back: f64,
    release: f64,
    run: Box<[f32]>,
    run_sum: f64,
    count: u64,
    /// The gain asked for, the gain now, and its step a sample.
    gain_to: f32,
    gain: f32,
    gain_step: f32,
    gain_left: usize,
    /// Dither: a step's height (0: none) and each channel's noise.
    step: f32,
    noise: Vec<u64>,
    down: bool,
    /// The lowest gain so far.
    lowest_gain: f32,
    stats: LastStats,
}

impl Last {
    /// For an output of `channels` channels at `rate` Hz.
    pub fn new(rate: u32, channels: usize, settings: LastSettings) -> Self {
        let rate = rate.max(1);
        let ahead = samples_up(settings.look_ahead_ns.max(0), rate) as usize;
        // With a look-ahead: the filter's half and at least a few samples to come down
        // in.
        let delay = if ahead == 0 {
            0
        } else {
            ahead.clamp(HALF + 2, 1 << 16)
        };
        let window = if delay == 0 { 1 } else { delay - HALF + 1 };
        let ring = (delay + TAPS + 1).next_power_of_two();
        let between = weights();
        let most_between = between
            .iter()
            .map(|w| w.iter().map(|x| x.abs()).sum::<f32>())
            .fold(1.0, f32::max);
        let release_s = f64::from(settings.release_ms.clamp(1.0, 10_000.0)) / 1_000.0;
        let step = match settings.bits {
            Some(bits @ 8..=24) => 2.0 / (1u64 << bits) as f32,
            _ => 0.0,
        };
        Self {
            settings,
            rate,
            ceiling: 10f32.powf(settings.ceiling_db.clamp(-60.0, 0.0) / 20.0),
            delay,
            window,
            between,
            most_between,
            past: (0..channels.max(1))
                .map(|_| vec![0.0; ring].into())
                .collect(),
            at: 0,
            mask: ring - 1,
            low: TAPS,
            before: 0.0,
            lowest: vec![(0, 1.0); window + 1].into(),
            lowest_from: 0,
            lowest_len: 0,
            back: 1.0,
            release: 1.0 - (-1.0 / (release_s * f64::from(rate))).exp(),
            run: vec![1.0; window].into(),
            run_sum: window as f64,
            count: 0,
            gain_to: 1.0,
            gain: 1.0,
            gain_step: 0.0,
            gain_left: 0,
            step,
            noise: (0..channels.max(1) as u64)
                .map(|c| 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(c + 1) | 1)
                .collect(),
            down: false,
            lowest_gain: 1.0,
            stats: LastStats::default(),
        }
    }

    /// Goes on from `old`, which this stage takes the place of on the same output: what that
    /// still held back is given by this one, as far as it holds the sound back as long (from
    /// new it would give silence first), and its gain goes on. What a stage with a shorter
    /// look-ahead has no place for is left out. Nothing for another rate; up to eight
    /// channels. Allocates nothing.
    pub fn go_on_from(&mut self, old: &Last) {
        const MOST: usize = 8;
        let channels = self.past.len().min(old.past.len()).min(MOST);
        if self.rate != old.rate {
            return;
        }
        self.back = old.back;
        self.run.fill(old.back as f32);
        self.run_sum = f64::from(old.back as f32) * self.window as f64;
        // (What is held back, and what the level between its samples is worked out from.)
        let held = (old.delay + TAPS).min(old.mask + 1);
        for k in (1..=held).rev() {
            let from = old.at.wrapping_sub(k) & old.mask;
            let mut row = [[0.0f32; 1]; MOST];
            for (x, past) in row.iter_mut().zip(&old.past) {
                x[0] = past[from];
            }
            self.process(&mut row[..channels]);
        }
        // (That sound has had its gain, and was counted where it came from.)
        (self.gain_to, self.gain) = (old.gain_to, old.gain);
        self.gain_step = old.gain_step;
        self.gain_left = old.gain_left;
        self.stats = LastStats::default();
        self.lowest_gain = 1.0;
    }

    /// The settings as given.
    pub fn settings(&self) -> LastSettings {
        self.settings
    }

    /// How many channels the output has.
    pub fn channels(&self) -> usize {
        self.past.len()
    }

    /// The delay the stage adds, in samples: its look-ahead.
    pub fn delay(&self) -> usize {
        self.delay
    }

    /// The same in nanoseconds.
    pub fn delay_ns(&self) -> i64 {
        length_ns(self.delay as i64, self.rate)
    }

    /// The output's gain from here on (1: as it comes), moved to over a few
    /// milliseconds.
    pub fn set_gain(&mut self, gain: f32) {
        let gain = if gain.is_finite() {
            gain.clamp(0.0, 1_000.0)
        } else {
            0.0
        };
        if gain == self.gain_to {
            return;
        }
        self.gain_to = gain;
        self.gain_left = samples_up(GAIN_NS, self.rate).max(1) as usize;
        self.gain_step = (gain - self.gain) / self.gain_left as f32;
    }

    /// What the stage has done so far.
    pub fn stats(&self) -> LastStats {
        LastStats {
            most_db: if self.lowest_gain < 1.0 {
                -20.0 * self.lowest_gain.max(1e-9).log10()
            } else {
                0.0
            },
            ..self.stats
        }
    }

    /// One block, in place: `block[c]` is channel `c`, all of one length. What comes out
    /// is what went in [`Last::delay`] samples before.
    pub fn process<B: AsMut<[f32]>>(&mut self, block: &mut [B]) {
        let len = block
            .iter_mut()
            .map(|b| b.as_mut().len())
            .min()
            .unwrap_or(0);
        let channels = self.past.len().min(block.len());
        for i in 0..len {
            if self.gain_left > 0 {
                self.gain_left -= 1;
                self.gain = if self.gain_left == 0 {
                    self.gain_to
                } else {
                    self.gain + self.gain_step
                };
            }
            // The newest samples, after the gain.
            let mut high = 0.0f32;
            for (past, b) in self.past.iter_mut().zip(block.iter_mut()).take(channels) {
                let x = b.as_mut()[i] * self.gain;
                // (A number that is none would stay in every sum from here on.)
                let x = if x.is_finite() { x } else { 0.0 };
                past[self.at] = x;
                high = high.max(x.abs());
            }
            let level = if self.delay == 0 {
                high
            } else {
                self.level_between(channels, high)
            };
            let wanted = if level > self.ceiling {
                self.ceiling / level
            } else {
                1.0
            };
            let gain = self.gain_for(wanted);
            if gain < 1.0 {
                self.stats.limited += u64::from(!self.down);
                self.stats.limited_samples += 1;
                self.lowest_gain = self.lowest_gain.min(gain);
            }
            self.down = gain < 1.0;
            let from = self.at.wrapping_sub(self.delay) & self.mask;
            let mut silent = true;
            for (past, b) in self.past.iter().zip(block.iter_mut()).take(channels) {
                let y = past[from] * gain;
                silent &= y == 0.0;
                b.as_mut()[i] = y;
            }
            for (c, b) in block.iter_mut().enumerate().take(channels) {
                let y = &mut b.as_mut()[i];
                if self.step > 0.0 && !silent {
                    *y += self.step * two_dice(&mut self.noise[c]);
                }
                if y.abs() > 1.0 {
                    // (Only with a ceiling at full scale and dither on top, or with no
                    // look-ahead and sound between samples.)
                    *y = y.clamp(-1.0, 1.0);
                    self.stats.cut += 1;
                }
            }
            self.at = (self.at + 1) & self.mask;
            self.count += 1;
        }
    }

    /// The highest level at and after the sample [`HALF`] before the newest: itself, the
    /// places up to the next one, and the places before it (a sample is turned down for
    /// the sound on both its sides). `high` is the newest samples' height.
    fn level_between(&mut self, channels: usize, high: f32) -> f32 {
        // Sound this low cannot be over the ceiling between samples either.
        if high * self.most_between < self.ceiling {
            self.low = self.low.saturating_add(1);
        } else {
            self.low = 0;
        }
        let mut level = 0.0f32;
        if self.low < TAPS {
            for past in self.past.iter().take(channels) {
                level = level.max(past[self.at.wrapping_sub(HALF) & self.mask].abs());
                for weights in &self.between {
                    let mut sum = 0.0;
                    for (k, w) in weights.iter().enumerate() {
                        sum += w * past[self.at.wrapping_sub(k) & self.mask];
                    }
                    level = level.max(sum.abs());
                }
            }
        }
        let both = level.max(self.before);
        self.before = level;
        both
    }

    /// The gain for the sample that leaves now, given the gain the newest level wants:
    /// the lowest wanted of the last `window`, back up slowly, then evened out over the
    /// same length. So it is down in time for each peak and never jumps.
    fn gain_for(&mut self, wanted: f32) -> f32 {
        let (cap, now) = (self.lowest.len(), self.count);
        // Those that are no lower than the new one will never be the lowest again.
        while self.lowest_len > 0 {
            let last = (self.lowest_from + self.lowest_len - 1) % cap;
            if self.lowest[last].1 < wanted {
                break;
            }
            self.lowest_len -= 1;
        }
        self.lowest[(self.lowest_from + self.lowest_len) % cap] = (now, wanted);
        self.lowest_len += 1;
        if self.lowest[self.lowest_from].0 + self.window as u64 <= now {
            self.lowest_from = (self.lowest_from + 1) % cap;
            self.lowest_len -= 1;
        }
        let lowest = self.lowest[self.lowest_from].1;
        // (The last ten-thousandth at once: by ever smaller steps it would never be
        // whole again, and sound that needs nothing must leave bit for bit.)
        let up = self.back + (1.0 - self.back) * self.release;
        self.back = f64::from(lowest).min(if up > 0.9999 { 1.0 } else { up });
        let back = self.back as f32;
        let slot = (now % self.window as u64) as usize;
        self.run_sum += f64::from(back) - f64::from(self.run[slot]);
        self.run[slot] = back;
        if slot == 0 {
            // (Summed afresh now and then: what rounding adds does not stay.)
            self.run_sum = self.run.iter().map(|g| f64::from(*g)).sum();
        }
        ((self.run_sum / self.window as f64) as f32).min(1.0)
    }
}

/// The weights that give the sound at one, two and three quarters of the way from the
/// sample [`HALF`] before the newest to the one after it, from the last [`TAPS`] samples
/// (the newest first): the curve of a band-limited sound, shortened smoothly.
fn weights() -> [[f32; TAPS]; BETWEEN] {
    let mut all = [[0.0f32; TAPS]; BETWEEN];
    for (p, weights) in all.iter_mut().enumerate() {
        let part = (p + 1) as f64 / (BETWEEN + 1) as f64;
        let mut sum = 0.0;
        for (k, w) in weights.iter_mut().enumerate() {
            // The place lies `part` after the sample HALF back; sample k back lies
            // this far from it.
            let t = part + k as f64 - HALF as f64;
            let x = std::f64::consts::PI * t;
            let curve = if t == 0.0 { 1.0 } else { x.sin() / x };
            let shape = (std::f64::consts::FRAC_PI_2 * t / HALF as f64)
                .cos()
                .powi(2);
            *w = (curve * shape) as f32;
            sum += curve * shape;
        }
        // A steady level stays that level.
        for w in weights.iter_mut() {
            *w = (f64::from(*w) / sum) as f32;
        }
    }
    all
}

/// Noise for dither: the sum of two even throws, each from -0.5 to 0.5. Its own small
/// generator: the same sound gives the same output every time.
fn two_dice(state: &mut u64) -> f32 {
    let mut throw = || {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 40) as f32 / (1u64 << 24) as f32 - 0.5
    };
    throw() + throw()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    const RATE: u32 = 48_000;

    fn run(last: &mut Last, sound: &[f32]) -> Vec<f32> {
        let mut out = sound.to_vec();
        for block in out.chunks_mut(64) {
            last.process(&mut [block]);
        }
        out
    }

    fn tone(hz: f64, height: f64, phase: f64, len: usize) -> Vec<f32> {
        (0..len)
            .map(|n| (height * (TAU * hz * n as f64 / f64::from(RATE) + phase).sin()) as f32)
            .collect()
    }

    /// The level between samples, worked out finely and by another way than the stage's:
    /// the band-limited curve through many samples, at 16 places between each two.
    fn true_peak(sound: &[f32]) -> f32 {
        let reach = 48i64;
        let mut most = 0.0f64;
        for n in reach as usize..sound.len() - reach as usize - 1 {
            for part in 0..16 {
                let at = n as f64 + f64::from(part) / 16.0;
                let mut sum = 0.0;
                for j in n as i64 - reach + 1..=n as i64 + reach {
                    let t = at - j as f64;
                    let x = std::f64::consts::PI * t;
                    let curve = if t == 0.0 { 1.0 } else { x.sin() / x };
                    let shape = (std::f64::consts::FRAC_PI_2 * t / reach as f64)
                        .cos()
                        .powi(2);
                    sum += f64::from(sound[j as usize]) * curve * shape;
                }
                most = most.max(sum.abs());
            }
        }
        most as f32
    }

    #[test]
    fn sound_under_the_ceiling_leaves_as_it_came_one_look_ahead_later() {
        let mut last = Last::new(RATE, 1, LastSettings::default());
        assert_eq!(last.delay(), 48);
        assert_eq!(last.delay_ns(), 1_000_000);
        let sound = tone(997.0, 0.5, 0.3, 9_600);
        let out = run(&mut last, &sound);
        assert!(out[..48].iter().all(|x| *x == 0.0));
        assert_eq!(out[48..], sound[..9_600 - 48]);
        assert_eq!(last.stats(), LastStats::default());
    }

    /// A stage that takes the place of another in the middle of a sound: with as long a
    /// look-ahead or a longer one nothing of it is missing, and where the first had it turned
    /// down the second goes on from there.
    #[test]
    fn a_stage_that_takes_over_goes_on_with_what_was_held_back() {
        let ahead = |ms: i64| LastSettings {
            look_ahead_ns: ms * 1_000_000,
            ..LastSettings::default()
        };
        let sound = tone(997.0, 0.5, 0.3, 9_600);
        for ms in [1, 2, 10] {
            let mut first = Last::new(RATE, 1, ahead(1));
            run(&mut first, &sound[..4_800]);
            let mut second = Last::new(RATE, 1, ahead(ms));
            second.go_on_from(&first);
            let out = run(&mut second, &sound[4_800..]);
            // (From where the first one ended: before that it was given.)
            let late = second.delay();
            assert_eq!(out[late - 48..], sound[4_752..9_600 - late], "{ms} ms");
            assert_eq!(second.stats(), LastStats::default(), "{ms} ms");
        }
        let loud = tone(997.0, 2.0, 0.0, 48_000);
        let mut first = Last::new(RATE, 1, ahead(1));
        run(&mut first, &loud[..24_000]);
        let mut second = Last::new(RATE, 1, ahead(2));
        second.go_on_from(&first);
        let out = run(&mut second, &loud[24_000..]);
        let peak = out.iter().fold(0.0f32, |most, x| most.max(x.abs()));
        let ceiling = 10f32.powf(-1.0 / 20.0);
        assert!((0.8..=ceiling * 1.001).contains(&peak), "{peak}");
    }

    #[test]
    fn a_tone_over_full_scale_leaves_at_the_ceiling_and_is_still_a_tone() {
        let mut last = Last::new(RATE, 1, LastSettings::default());
        let ceiling = 10f32.powf(-1.0 / 20.0);
        // 6 dB over full scale.
        let out = run(&mut last, &tone(997.0, 2.0, 0.0, 48_000));
        let settled = &out[24_000..];
        let peak = true_peak(settled);
        assert!(peak <= ceiling * 1.003, "{peak} between samples");
        assert!(peak > ceiling * 0.9, "{peak}: turned down too far");
        // Still a tone: the gain is steady, so each sample is what a tone of that
        // height has there.
        let height = f64::from(peak);
        let off = settled
            .iter()
            .enumerate()
            .map(|(i, y)| {
                let n = (24_000 + i - 48) as f64;
                (f64::from(*y) - height * (TAU * 997.0 * n / f64::from(RATE)).sin()).abs()
            })
            .fold(0.0, f64::max);
        assert!(off < 0.02, "{off} from a tone");
        let stats = last.stats();
        assert_eq!((stats.limited, stats.cut), (1, 0));
        assert!((6.5..7.5).contains(&stats.most_db), "{} dB", stats.most_db);
    }

    /// A quarter of the rate, between its peaks: every sample is 0.85, and the sound
    /// between them reaches 1.2.
    #[test]
    fn sound_that_is_only_over_between_its_samples_is_turned_down_too() {
        let mut last = Last::new(RATE, 1, LastSettings::default());
        let sound = tone(12_000.0, 1.2, TAU / 8.0, 24_000);
        assert!(sound.iter().all(|x| x.abs() < 0.86));
        let out = run(&mut last, &sound);
        let peak = true_peak(&out[12_000..]);
        let ceiling = 10f32.powf(-1.0 / 20.0);
        assert!(peak <= ceiling * 1.01, "{peak} between samples");
        assert!(last.stats().limited_samples > 10_000);
    }

    /// Loud noise with single high samples in it: nothing leaves over the ceiling, the
    /// gain is down before each peak, and it never jumps.
    #[test]
    fn nothing_leaves_over_the_ceiling_and_the_gain_never_jumps() {
        let settings = LastSettings {
            ceiling_db: -1.0,
            ..LastSettings::default()
        };
        let mut last = Last::new(RATE, 2, settings);
        let ceiling = 10f32.powf(-1.0 / 20.0);
        let mut seed = 7u64;
        let mut left: Vec<f32> = (0..96_000).map(|_| 0.4 * two_dice(&mut seed)).collect();
        let right: Vec<f32> = left.iter().map(|x| -0.5 * x).collect();
        for n in (5_000..96_000).step_by(7_919) {
            left[n] = 3.0;
        }
        let (mut l, mut r) = (left.clone(), right.clone());
        for (a, b) in l.chunks_mut(128).zip(r.chunks_mut(128)) {
            last.process(&mut [a, b]);
        }
        let most = l.iter().chain(&r).fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(most <= ceiling * 1.0001, "{most}");
        assert_eq!(last.stats().cut, 0);
        // The right channel is the left turned down by half all the way: one gain for
        // both. And that gain moves by little from one sample to the next.
        let mut before = (48usize, 1.0f32);
        let mut step = 0.0f32;
        for n in 48..96_000 {
            let (x, y) = (right[n - 48], r[n]);
            if x.abs() > 0.01 {
                let gain = y / x;
                // (A sample: where the sound was too low to tell, shared out.)
                step = step.max((gain - before.1).abs() / (n - before.0).max(1) as f32);
                before = (n, gain);
                assert!((l[n] - left[n - 48] * gain).abs() < 1e-4, "at {n}");
            }
        }
        assert!(step < 0.03, "a step of {step} in the gain");
        assert!(last.stats().limited_samples > 80_000);
    }

    /// After a peak the gain comes all the way back: sound that needs nothing leaves bit
    /// for bit again.
    #[test]
    fn after_a_peak_the_sound_leaves_as_it_came_again() {
        let mut last = Last::new(RATE, 1, LastSettings::default());
        let mut sound = tone(997.0, 0.5, 0.0, 4 * 48_000);
        sound[1_000] = 2.5;
        let out = run(&mut last, &sound);
        let stats = last.stats();
        assert_eq!((stats.limited, stats.cut), (1, 0));
        assert!(
            stats.limited_samples < 2 * 48_000,
            "{}",
            stats.limited_samples
        );
        assert_eq!(out[3 * 48_000..], sound[3 * 48_000 - 48..4 * 48_000 - 48]);
    }

    #[test]
    fn with_no_look_ahead_there_is_no_delay_and_no_sample_over_the_ceiling() {
        let settings = LastSettings {
            look_ahead_ns: 0,
            ..LastSettings::default()
        };
        let mut last = Last::new(RATE, 1, settings);
        assert_eq!((last.delay(), last.delay_ns()), (0, 0));
        let quiet = tone(997.0, 0.5, 0.0, 4_800);
        assert_eq!(run(&mut last, &quiet), quiet);
        let out = run(&mut last, &tone(997.0, 2.0, 0.0, 48_000));
        let ceiling = 10f32.powf(-1.0 / 20.0);
        let most = out.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(most <= ceiling * 1.0001, "{most}");
    }

    #[test]
    fn the_gain_is_moved_to_without_a_step() {
        let mut last = Last::new(RATE, 1, LastSettings::default());
        run(&mut last, &vec![0.5; 4_800]);
        last.set_gain(0.25);
        let out = run(&mut last, &vec![0.5; 4_800]);
        let step = out.windows(2).map(|w| (w[1] - w[0]).abs());
        assert!(step.fold(0.0f32, f32::max) < 0.002);
        assert_eq!(out[4_799], 0.125);
        // 5 ms and the look-ahead later it is there.
        assert_eq!(out[240 + 48], 0.125);
        assert!(out[200] > 0.125);
    }

    #[test]
    fn dither_is_two_steps_wide_and_silence_stays_silent() {
        let settings = LastSettings {
            bits: Some(16),
            ..LastSettings::default()
        };
        let mut last = Last::new(RATE, 1, settings);
        assert!(run(&mut last, &vec![0.0; 4_800]).iter().all(|x| *x == 0.0));
        let sound = vec![0.25f32; 48_000];
        let out = run(&mut last, &sound);
        let step = 2.0 / 65_536.0f64;
        let noise: Vec<f64> = out[4_800..]
            .iter()
            .map(|y| (f64::from(*y) - 0.25) / step)
            .collect();
        let mean = noise.iter().sum::<f64>() / noise.len() as f64;
        let power = noise.iter().map(|x| x * x).sum::<f64>() / noise.len() as f64;
        assert!(mean.abs() < 0.02, "mean {mean} steps");
        // Two even throws: a sixth of a step squared.
        assert!((power - 1.0 / 6.0).abs() < 0.01, "power {power}");
        assert!(noise.iter().all(|x| x.abs() <= 1.0 + 1e-3));
        // Without a word length: nothing is added.
        let mut plain = Last::new(RATE, 1, LastSettings::default());
        assert_eq!(run(&mut plain, &sound)[4_800..], sound[..43_200]);
    }

    #[test]
    fn the_weights_keep_a_level_and_follow_a_tone() {
        let w = weights();
        for weights in &w {
            assert!((weights.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        }
        // A tone of 3 kHz: the places between two samples lie on it.
        let sound = tone(3_000.0, 1.0, 0.4, 64);
        for (p, weights) in w.iter().enumerate() {
            let newest = 40usize;
            let got: f32 = (0..TAPS).map(|k| weights[k] * sound[newest - k]).sum();
            let at = (newest - HALF) as f64 + (p + 1) as f64 / 4.0;
            let want = (TAU * 3_000.0 * at / f64::from(RATE) + 0.4).sin();
            assert!(
                (f64::from(got) - want).abs() < 0.01,
                "place {p}: {got} for {want}"
            );
        }
    }
}
