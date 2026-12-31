//! The taking end of a path: gives a card's sound its numbers on the site's timeline.
//!
//! A [`Taker`] is handed each block a card has taken, with the card's count of its first
//! frame, and the [`Fit`] of that card's clock. It hands on sound whose every sample has
//! a number: sample `n` is the sound that was at the card at the moment `n` begins on
//! the site's timeline.
//!
//! **A card on the site clock at the site's rate** is only numbered: its frames are the
//! site's samples.
//!
//! **Any other card** goes through the converter ([`crate::convert`]), steered so that
//! the place it reads in the card's frames stays where the fit says the next sample
//! lies. That costs the converter's look-ahead once ([`Taker::look_ahead_ns`]), which
//! belongs in the account of the sound.
//!
//! After it is made, a taker allocates nothing, locks nothing and waits for nothing.

use crate::convert::{Converter, Position, Settings};
use crate::fit::Fit;
use crate::play::Edge;
use crate::time::{SampleNo, sample_at, start_of};

/// The most the converter is steered beside the drift the fit tells, as a share.
const MOST_STEER: f64 = 1e-3;

/// How a taker takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TakeSettings {
    /// The converter, where one is needed.
    pub convert: Settings,
    /// How fast the place read follows the fit, as the corner of the loop in radians a
    /// second.
    pub follow: f64,
    /// The most drift the taker finds by itself beside what the fit tells, in parts in a
    /// million.
    pub most_drift_ppm: f64,
    /// When the place read is off the fit by more than this, in nanoseconds, the taker
    /// starts again there: the card lost frames, or the fit started again. Less is made
    /// up by reading a little faster or slower, so the numbers go on without a break
    /// (a card's first calls often come late, and the fit moves when one comes on time).
    pub jump_ns: i64,
    /// The largest block a card hands over. Larger ones are taken in parts.
    pub most_block: usize,
}

impl Default for TakeSettings {
    fn default() -> Self {
        Self {
            convert: Settings::default(),
            follow: 1.0,
            most_drift_ppm: 200.0,
            jump_ns: 5_000_000,
            most_block: 4_096,
        }
    }
}

/// What a taker has done since it was made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TakeStats {
    /// How often it began to number: once at the start, and again after each break.
    pub starts: u64,
    /// Samples handed on.
    pub samples: u64,
}

/// Numbers the sound of one card. See the module's text.
pub struct Taker {
    settings: TakeSettings,
    in_rate: u32,
    out_rate: u32,
    /// On the site clock at the site's rate: frames are only numbered.
    plain: bool,
    converters: Vec<Converter>,
    /// For a channel whose sound begins: the place in the card's frames from which on it is
    /// handed on, until it is.
    begins: Vec<Option<i64>>,
    half: i64,
    started: bool,
    /// Plain: a frame's number is its count plus this.
    offset: i64,
    /// The card's count of the next frame expected.
    next_frame: i64,
    /// The number of the next sample handed on.
    next: SampleNo,
    found: f64,
    scratch: Box<[f32]>,
    stats: TakeStats,
}

impl Taker {
    /// A taker for a card of `channels` channels and nominally `in_rate` frames a
    /// second, for a site of `out_rate`.
    ///
    /// `None` if there is no channel or the converter cannot be made for these rates.
    pub fn new(
        edge: Edge,
        in_rate: u32,
        out_rate: u32,
        channels: usize,
        settings: TakeSettings,
    ) -> Option<Self> {
        let first = Converter::new(in_rate, out_rate, settings.convert)?;
        if channels == 0 {
            return None;
        }
        let half = first.look_ahead() as i64;
        let most_block = settings.most_block.clamp(16, 1 << 20);
        let ratio = out_rate.div_ceil(in_rate.max(1)) as usize;
        let mut converters = vec![first];
        while converters.len() < channels {
            converters.push(converters[0].another());
        }
        Some(Self {
            settings: TakeSettings {
                most_block,
                ..settings
            },
            in_rate,
            out_rate,
            plain: edge == Edge::Site && in_rate == out_rate,
            begins: vec![None; converters.len()],
            converters,
            half,
            started: false,
            offset: 0,
            next_frame: 0,
            next: 0,
            found: 0.0,
            scratch: vec![0.0; (most_block + 2) * ratio + 16].into(),
            stats: TakeStats::default(),
        })
    }

    /// What the converter adds to the sound's account, in nanoseconds: its look-ahead,
    /// or nothing for a card on the site clock at the site's rate.
    pub fn look_ahead_ns(&self) -> i64 {
        if self.plain {
            0
        } else {
            crate::time::length_ns(self.half, self.in_rate)
        }
    }

    /// Begins to number again with the next block: the card or its clock is another.
    pub fn begin_again(&mut self) {
        self.started = false;
    }

    /// From the next block on its channels are others: `from[c]` says which of those before
    /// is channel `c` now. That one goes on as if nothing had happened, and one that is new
    /// (`None`) begins with its first whole sound at the same place. Takes memory.
    pub(crate) fn change_channels(&mut self, from: &[Option<usize>]) {
        if from.is_empty() {
            return;
        }
        let mut silent = self.converters[0].another();
        silent.go_on_beside(&self.converters[0]);
        // (Beside sound that goes on, from where only its own is in it.)
        let first = self.next_frame + self.half;
        let begins = std::mem::take(&mut self.begins);
        self.begins = moved(begins, from, || Some(first));
        let before = std::mem::take(&mut self.converters);
        self.converters = moved(before, from, || {
            let mut new = silent.another();
            new.go_on_beside(&silent);
            new
        });
    }

    /// What the taker has done so far.
    pub fn stats(&self) -> TakeStats {
        self.stats
    }

    /// The number of the next sample that will be handed on.
    pub fn next(&self) -> SampleNo {
        self.next
    }

    /// Takes one block: `input[c]` are channel `c`'s frames, all of one length, the
    /// first with the card's count `frame`. `fit` must have been told of this card's
    /// calls ([`Fit::note`]); before its first call nothing is taken.
    ///
    /// What is ready is handed to `sink` channel by channel: the number of the first
    /// sample, the channel, the samples.
    pub fn take<C: AsRef<[f32]>>(
        &mut self,
        frame: i64,
        input: &[C],
        fit: &Fit,
        sink: &mut dyn FnMut(SampleNo, usize, &[f32]),
    ) {
        let len = input.iter().map(|c| c.as_ref().len()).min().unwrap_or(0);
        let mut from = 0;
        while from < len {
            let to = (from + self.settings.most_block).min(len);
            if self.plain {
                self.number(frame + from as i64, input, from..to, fit, sink);
            } else {
                self.convert(frame + from as i64, input, from..to, fit, sink);
            }
            from = to;
        }
    }

    /// On the site clock: the frames get their numbers.
    fn number<C: AsRef<[f32]>>(
        &mut self,
        frame: i64,
        input: &[C],
        at: std::ops::Range<usize>,
        fit: &Fit,
        sink: &mut dyn FnMut(SampleNo, usize, &[f32]),
    ) {
        let Some(time) = fit.time_of(frame as f64) else {
            return;
        };
        // The nearest sample: the fit is a little late, never early.
        let half = i128::from(crate::time::length_ns(1, self.out_rate) / 2);
        let wanted = sample_at(time + half, self.out_rate) - frame;
        // A card on the site clock keeps its place. If it is off by more than the fit's
        // own unrest, it has lost frames.
        if !self.started || (self.offset - wanted).abs() > 2 || frame != self.next_frame {
            self.started = true;
            self.offset = wanted;
            self.stats.starts += 1;
        }
        let first = frame + self.offset;
        for (c, channel) in input.iter().enumerate().take(self.converters.len()) {
            sink(first, c, &channel.as_ref()[at.clone()]);
        }
        self.next_frame = frame + at.len() as i64;
        self.next = first + at.len() as i64;
        self.stats.samples += at.len() as u64;
    }

    /// Any other card: through the converter, steered by the fit.
    fn convert<C: AsRef<[f32]>>(
        &mut self,
        frame: i64,
        input: &[C],
        at: std::ops::Range<usize>,
        fit: &Fit,
        sink: &mut dyn FnMut(SampleNo, usize, &[f32]),
    ) {
        let place = |n: SampleNo| fit.frame_at(start_of(n, self.out_rate));
        let now = self.converters[0].position();
        let read = now.whole() as f64 + now.part();
        let mut off = match place(self.next) {
            Some(wanted) if self.started => read - wanted,
            Some(_) => f64::INFINITY,
            None => return,
        };
        let most = self.settings.jump_ns.max(0) as f64 * 1e-9 * f64::from(self.in_rate);
        if off.abs() > most || frame != self.next_frame {
            // Begin here: the first sample whose place has all the sound it needs.
            let Some(time) = fit.time_of((frame - self.half) as f64) else {
                return;
            };
            self.next = sample_at(time, self.out_rate) + 1;
            let Some(wanted) = place(self.next) else {
                return;
            };
            for c in &mut self.converters {
                c.restart(frame);
                c.seek(Position::new(wanted.floor() as i64, wanted.fract()));
            }
            self.begins.fill(Some(frame));
            self.started = true;
            self.stats.starts += 1;
            self.found = 0.0;
            off = 0.0;
        }
        // Read too far on: a little slower. The fit tells the drift; the loop finds
        // what is left.
        let seconds = off / f64::from(self.in_rate);
        let follow = self.settings.follow.clamp(0.01, 100.0);
        let wanted = self.found - 2.0 * follow * seconds;
        let share = wanted.clamp(-MOST_STEER, MOST_STEER);
        if share == wanted {
            let most = self.settings.most_drift_ppm.abs() * 1e-6;
            let passed = at.len() as f64 / f64::from(self.in_rate);
            self.found = (self.found - follow * follow * seconds * passed).clamp(-most, most);
        }
        // A slow card gives fewer frames to a sample.
        let ppm = share * 1e6 - fit.ppm();
        let first = self.next;
        let mut made = 0;
        for (c, (converter, channel)) in self.converters.iter_mut().zip(input).enumerate() {
            converter.set_correction(ppm);
            let mut block = &channel.as_ref()[at.clone()];
            let mut number = first;
            loop {
                let took = converter.push(block);
                block = &block[took..];
                loop {
                    let place = converter.position().whole();
                    let count = converter.pull(&mut self.scratch);
                    if count == 0 {
                        break;
                    }
                    // (The silence before a channel's first frame is not handed on: whoever
                    // plays the channel fades in what comes first, and that is to be its
                    // sound. With silence before it the fade would be over too soon.)
                    let silent = self.begins[c].map_or(0, |begin| {
                        let short = (begin - place).max(0) as f64;
                        ((short / converter.step()).ceil() as usize).min(count)
                    });
                    if silent < count {
                        self.begins[c] = None;
                        sink(number + silent as i64, c, &self.scratch[silent..count]);
                    }
                    number += count as i64;
                }
                if block.is_empty() {
                    break;
                }
            }
            made = number - first;
        }
        self.next_frame = frame + at.len() as i64;
        self.next = first + made;
        self.stats.samples += made as u64;
    }
}

/// What belongs to each channel when the channels become others: `from[c]` says which of
/// those in `before` is channel `c` now. What no channel had, or another has already, is
/// `new`.
pub(crate) fn moved<T>(
    before: Vec<T>,
    from: &[Option<usize>],
    mut new: impl FnMut() -> T,
) -> Vec<T> {
    let mut before: Vec<Option<T>> = before.into_iter().map(Some).collect();
    from.iter()
        .map(|was| {
            was.and_then(|was| before.get_mut(was)?.take())
                .unwrap_or_else(&mut new)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fit::FitSettings;
    use crate::play::{PlaySettings, Player};
    use crate::ring::ring;
    use idn_sound_bench::rng::Rng;
    use std::f64::consts::TAU;

    const BLOCK: usize = 64;

    /// Two tones as a function of time.
    fn chord(seconds: f64) -> f64 {
        0.4 * (TAU * 1_000.0 * seconds).sin() + 0.2 * (TAU * 7_310.0 * seconds + 1.0).sin()
    }

    /// Takes `seconds` from a card that runs `ppm` slow, with calls that are late by
    /// up to 150 µs and sometimes by milliseconds. Gives the taker and how far the
    /// samples of the last `tail` seconds are, at most, from the sound at their time.
    fn run(edge: Edge, card: u32, site: u32, ppm: f64, seconds: f64, tail: f64) -> (Taker, f64) {
        let start = 1_000.000_013;
        let frame_s = (1.0 + ppm * 1e-6) / f64::from(card);
        let mut fit = Fit::new(card, FitSettings::default());
        let mut taker = Taker::new(edge, card, site, 1, TakeSettings::default()).expect("a taker");
        let mut rng = Rng::new(11);
        let blocks = (seconds * f64::from(card)) as usize / BLOCK;
        let from = start + seconds - tail;
        let mut worst = 0.0f64;
        let mut expected = None;
        for k in 0..blocks {
            let frame = (k * BLOCK) as i64;
            let block: Vec<f32> = (0..BLOCK)
                .map(|i| chord(start + (frame + i as i64) as f64 * frame_s) as f32)
                .collect();
            let mut late = rng.unit().powi(4) * 150e-6;
            if rng.chance(0.01) {
                late += rng.unit() * 5e-3;
            }
            let end = frame + BLOCK as i64;
            let at = ((start + end as f64 * frame_s + late) * 1e9).round() as i128;
            fit.note(end, at);
            taker.take(frame, &[&block], &fit, &mut |first, _, samples| {
                // The numbers go on without a break.
                if let Some(expected) = expected {
                    assert_eq!(first, expected);
                }
                expected = Some(first + samples.len() as i64);
                for (i, x) in samples.iter().enumerate() {
                    let time = (first + i as i64) as f64 / f64::from(site);
                    if time >= from {
                        worst = worst.max((f64::from(*x) - chord(time)).abs());
                    }
                }
            });
        }
        (taker, worst)
    }

    #[test]
    fn a_card_on_its_own_clock_gets_its_sound_numbered_by_the_sites_time() {
        for ppm in [90.0, -90.0] {
            let (taker, worst) = run(Edge::Foreign, 48_000, 48_000, ppm, 40.0, 15.0);
            // Each sample is the sound at its own moment, within about a microsecond.
            assert!(worst < 0.02, "{ppm} ppm: off by {worst}");
            let stats = taker.stats();
            assert_eq!(stats.starts, 1);
            // As many samples as the site's time has, not as the card has frames.
            let most = (40.0 * 48_000.0 * (1.0 + ppm * 1e-6) - stats.samples as f64).abs();
            assert!(most < 200.0, "{ppm} ppm: {} samples", stats.samples);
            assert_eq!(taker.look_ahead_ns(), 1_333_333);
        }
    }

    /// A sound that begins, and one that comes back after a break in the card's frames, is
    /// handed on from its first frame and with no silence before it: whoever plays it fades
    /// it in over the whole fade.
    #[test]
    fn a_sound_that_begins_is_faded_in_from_its_first_frame() {
        const HEIGHT: f32 = 0.5;
        const RATE: u32 = 48_000;
        // 100 ms are left out in the middle.
        const HOLE: i64 = 4_800;
        const BLOCKS: i64 = 150;
        let start = 1_000 * 1_000_000_000i128 + 13;
        let time = |frame: i64| start + i128::from(crate::time::length_ns(frame, RATE));
        let mut fit = Fit::new(RATE, FitSettings::default());
        let mut taker =
            Taker::new(Edge::Foreign, RATE, RATE, 1, TakeSettings::default()).expect("a taker");
        let (mut writer, reader) = ring(1 << 16);
        for k in 0..2 * BLOCKS {
            let frame = k * BLOCK as i64 + if k < BLOCKS { 0 } else { HOLE };
            let end = frame + BLOCK as i64;
            fit.note(end, time(end));
            taker.take(frame, &[[HEIGHT; BLOCK]], &fit, &mut |n, _, samples| {
                writer.write(n, samples);
            });
        }
        assert_eq!(taker.stats().starts, 2);
        // What is played, from a little before the first sound on.
        let from = sample_at(time(0), RATE) - 480;
        let mut player = Player::new(
            Edge::Site,
            RATE,
            RATE,
            vec![reader],
            PlaySettings::default(),
        )
        .expect("a player");
        let mut heard = vec![0.0f32; 480 + (BLOCKS * BLOCK as i64 + HOLE) as usize + 960];
        for (k, block) in heard.chunks_mut(BLOCK).enumerate() {
            let place = Position::new(from + (k * BLOCK) as i64, 0.0);
            player.play(place, 0, &mut [block]);
        }
        for begin in [0, BLOCKS * BLOCK as i64 + HOLE] {
            let at = (480 + begin) as usize;
            let rise = &heard[at - 100..at + 480];
            assert!(rise[..99].iter().all(|x| x.abs() < 1e-3), "from {begin}");
            assert!((rise[250] - HEIGHT).abs() < 1e-3, "from {begin}");
            // (The fade's steepest is 1.5 times its mean: 120 samples.)
            let step = rise.windows(2).map(|w| (w[1] - w[0]).abs());
            let most = step.fold(0.0, f32::max);
            assert!(
                most < HEIGHT * 2.0 / 120.0,
                "from {begin}: a step of {most}"
            );
        }
    }

    #[test]
    fn a_card_at_another_rate_is_converted_onto_the_timeline() {
        let (taker, worst) = run(Edge::Foreign, 44_100, 48_000, 30.0, 40.0, 15.0);
        assert!(worst < 0.02, "off by {worst}");
        assert_eq!(taker.stats().starts, 1);
    }

    #[test]
    fn a_card_on_the_site_clock_is_only_numbered() {
        let (taker, worst) = run(Edge::Site, 48_000, 48_000, 0.0, 10.0, 9.0);
        // Its frames lie a fixed part of a sample beside the site's samples (here
        // 0.624 of one): the same sound, bit for bit, at the nearest number.
        assert!(worst < 0.2, "off by {worst}");
        assert_eq!(taker.stats().starts, 1);
        assert_eq!(taker.stats().samples, 480_000);
        assert_eq!(taker.look_ahead_ns(), 0);
    }
}
