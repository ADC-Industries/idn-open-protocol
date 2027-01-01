//! The playing end of a path: gives an output the samples whose time has come.
//!
//! A [`Player`] reads one or more rings (the channels that belong together) and fills
//! the blocks an output asks for. For each block the caller says where on the timeline
//! its first sample will be heard, and the delay in force. The player plays the sample
//! that lies that delay earlier.
//!
//! **On the site clock at the ring's rate** the samples are copied as they are, with no
//! filter and no extra delay. What is missing is covered ([`crate::conceal`]).
//!
//! **At a foreign edge** (an output that is not on the site clock, or runs at another
//! rate) the sound goes through the converter ([`crate::convert`]). The player steers
//! it so the place that is played stays the delay behind the place that is heard. The
//! converter's look-ahead is part of the delay such a path needs:
//! [`Player::look_ahead_ns`].
//!
//! # When the delay changes
//!
//! Nothing ever steps.
//!
//! - **A much longer delay is taken at once** (more than [`PlaySettings::jump_ns`]
//!   longer, or when the sound at the place played is not there anyway). The player
//!   moves back in the sound. The sound it leaves goes on for a moment underneath and
//!   the sound it moves to is cross-faded in, as after a gap.
//! - **A little longer delay is moved to slowly**, by playing a little slower: a small
//!   rise is nearly always sound that is already here. At a foreign edge the converter
//!   does it. On the site clock the samples are read between their places by a short
//!   curve through four of them, which needs no sound ahead of the place played; the
//!   move ends on a whole sample, and from there the samples are copied again. The
//!   curve costs a little of the highest tones for the time of the move.
//! - **A shorter delay is moved to slowly**, by playing a little faster
//!   ([`PlaySettings::ease_ns_per_s`]: a thousandth by default, far less than is heard
//!   as pitch). At a foreign edge the converter is there anyway. On the site clock it is
//!   taken into the path for the time of the move and left again on a whole sample, and
//!   from there the samples are copied again.
//!   Where it is to be there at once ([`Player::at_once`]) it is: the player moves on in
//!   the sound, cross-faded as for a longer delay. So it is where the output left samples
//!   out on the site clock (a program that stood still): the sound of that time is over.
//! - **In a pause of the source** ([`crate::pause`]) nothing is heard: the delay wanted is
//!   there at once, whatever it was, and the sound after the pause begins at it.
//! - The converter needs sound ahead of the place it plays. On the site clock that
//!   sound is only sure to have arrived while the delay is still longer than wanted by
//!   the look-ahead. So such a move ends one look-ahead above the wanted delay, and
//!   **the rest is taken in a quiet moment**, when the move cannot be heard. Small
//!   changes wait for a quiet moment altogether.
//!
//! At a foreign edge a move is a path of its own, from the delay played to the delay
//! wanted. The converter is run at the pace of that path, and the loop that finds the
//! drift only sees how far the sound lies off it. (Held against the delay wanted, the
//! move itself would be taken for drift, and the sound would run past its end.)
//!
//! The delay that is really played is always known: [`Player::delay_ns`].
//!
//! # When the channels change
//!
//! A player's channels are fixed. For others another player is made, away from the sound
//! thread, and there it goes on from the one before it ([`Player::go_on_from`]): a channel
//! both have is played on to the sample.
//!
//! After it is made, a player allocates nothing, locks nothing and waits for nothing.

use crate::conceal::{Conceal, ConcealSettings, ConcealStats};
use crate::convert::{Converter, Position, Settings};
use crate::pause::{PAUSE_NS, Pause};
use crate::ring::Reader;
use crate::time::{SampleNo, fitted};
use std::ops::Range;

/// One sample, as places count: 64 binary places.
const ONE: i128 = 1 << 64;
const ONE_F: f64 = 18_446_744_073_709_551_616.0;

/// What the output's clock is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    /// The site clock: the output's samples are numbered on the site's timeline.
    Site,
    /// Its own clock. The caller says where each block is heard.
    Foreign,
}

/// How a player plays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaySettings {
    /// How missing sound is covered.
    pub conceal: ConcealSettings,
    /// The converter, where one is needed.
    pub convert: Settings,
    /// How fast the delay falls to a shorter one, in nanoseconds a second.
    pub ease_ns_per_s: i64,
    /// On the site clock: a move through the converter is only begun if it wins at
    /// least this much, in nanoseconds. Less waits for a quiet moment.
    pub ease_least_ns: i64,
    /// A delay that is too long by more than this is not moved to slowly: the player
    /// goes there at once, with a cross-fade. In nanoseconds.
    pub most_ease_ns: i64,
    /// A delay that is too short by more than this is made up at once, which is heard
    /// as a break. Less is made up by playing a little slower, which is not: a small
    /// rise is nearly always sound that is already here. In nanoseconds.
    pub jump_ns: i64,
    /// A source of which nothing has come for this long has paused, in nanoseconds (0: it
    /// never does): what is not there is not missing then, and the sound begins again at the
    /// delay wanted. (Where its own numbers say that it had sent on, what was due is missing
    /// after all: [`crate::pause`].)
    pub pause_ns: i64,
    /// Sound whose highest sample is below this counts as quiet (1 is full scale).
    pub quiet: f32,
    /// At a foreign edge: how fast the player follows the place it is told, as the
    /// corner of its loop in radians a second. Lower follows a rough clock more calmly.
    pub follow: f64,
    /// At a foreign edge: the most drift the player finds by itself, in parts in a
    /// million, on top of what [`Player::set_drift`] says.
    pub most_drift_ppm: f64,
    /// The largest block an output asks for. Larger ones are filled in parts.
    pub most_block: usize,
}

impl Default for PlaySettings {
    fn default() -> Self {
        Self {
            conceal: ConcealSettings::default(),
            convert: Settings::default(),
            ease_ns_per_s: 1_000_000,
            ease_least_ns: 250_000,
            most_ease_ns: 500_000_000,
            jump_ns: 2_000_000,
            pause_ns: PAUSE_NS,
            quiet: 0.001,
            follow: 1.0,
            most_drift_ppm: 1_000.0,
            most_block: 4_096,
        }
    }
}

/// What a player has done since it was made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlayStats {
    /// How often the delay had to rise at once.
    pub rises: u64,
    /// On the site clock: how often a rise was moved to slowly, and arrived.
    pub slow_rises: u64,
    /// How often a longer delay than wanted was given up in a quiet moment.
    pub sheds: u64,
    /// How often the converter was taken into a path on the site clock to move to a
    /// shorter delay.
    pub eases: u64,
    /// How often a delay that was far too long was left at once.
    pub far_jumps: u64,
    /// Output samples that could not be made and were left silent. Always 0 unless a
    /// setting is out of all proportion.
    pub unmade: u64,
}

struct Channel {
    reader: Reader,
    conceal: Conceal,
    converter: Converter,
    /// The last samples played as they are, the newest last: what the converter goes on
    /// from when it is taken into the path.
    past: Box<[f32]>,
    pause: Pause,
    /// The samples that were missing, without those of the source's pauses.
    missing: u64,
}

impl Channel {
    /// Reads the sound from ring number `first` on into `out`. What is not there is covered,
    /// and counted if it was sent.
    fn read(&mut self, first: SampleNo, out: &mut [f32], gaps: &mut Vec<Range<usize>>) {
        let len = out.len();
        // (Before the samples: what comes meanwhile is seen the next time.)
        let came = self.reader.came();
        self.reader.read_gaps(first, out, gaps);
        let was = self.conceal.stats().missing_samples;
        // (No delay goes back further before the beginning than the ring is long. Once sound
        // was heard that is a place by another clock: nothing is heard there, and that counts.)
        let held = self.reader.len() as i64;
        let far = (self.reader.first()).is_some_and(|n| n.saturating_sub(first) > held);
        let due = match far && self.conceal.heard() {
            true => 0,
            false => before(&self.reader, first, len),
        };
        self.conceal.process_due(out, gaps, due);
        let absent = self.conceal.stats().missing_samples - was;
        self.missing += self.pause.note(came, first, len, absent as usize);
    }
}

/// Plays the channels of one path. See the module's text.
pub struct Player {
    settings: PlaySettings,
    in_rate: u32,
    out_rate: u32,
    /// On the site clock at the ring's rate: samples are copied unless a move runs.
    plain: bool,
    /// On the site clock, whatever the ring's rate.
    site: bool,
    channels: Vec<Channel>,
    /// The converter's look-ahead, in the ring's samples.
    half: i64,
    started: bool,
    /// Whether the sound goes through the converter now.
    engaged: bool,
    /// On the site clock: a move to a longer delay runs, and how far behind the place
    /// that is copied from the sound is played by now, in samples.
    slow: bool,
    lag: f64,
    /// A shorter delay is to be there at the next block ([`Player::at_once`]).
    at_once: bool,
    /// On the site clock: the place the next block is heard at if no samples are left out.
    follows: Option<i128>,
    /// The stream that is read is numbered without breaks. Its sample `n` is the ring's
    /// sample `n + offset`; a move at once changes the offset.
    offset: i64,
    /// The next sample of the stream to be read from the rings.
    next: SampleNo,
    /// What the loop has found of the drift, as a share.
    found: f64,
    drift_ppm: f64,
    /// At a foreign edge: where the delay should be now on its way to the delay wanted,
    /// in samples with 64 places.
    aim: i128,
    /// The delay played at the start of the last block, in samples with 64 places.
    played: i128,
    scratch: Box<[f32]>,
    gaps: Vec<Range<usize>>,
    stats: PlayStats,
}

impl Player {
    /// A player for the channels behind `readers`, whose sound has `in_rate` samples a
    /// second, for an output of `out_rate`.
    ///
    /// `None` if there is no channel or the converter cannot be made for these rates.
    pub fn new(
        edge: Edge,
        in_rate: u32,
        out_rate: u32,
        readers: Vec<Reader>,
        settings: PlaySettings,
    ) -> Option<Self> {
        let first = Converter::new(in_rate, out_rate, settings.convert)?;
        if readers.is_empty() {
            return None;
        }
        let half = first.look_ahead() as i64;
        let span = first.span();
        let most_block = settings.most_block.clamp(16, 1 << 20);
        let ratio = in_rate.div_ceil(out_rate.max(1)) as usize;
        let scratch = most_block * ratio + 2 * span;
        let pause = Pause::new(crate::time::samples_up(settings.pause_ns.max(0), in_rate));
        let mut converters = vec![first];
        while converters.len() < readers.len() {
            converters.push(converters[0].another());
        }
        let channels = readers
            .into_iter()
            .zip(converters)
            .map(|(reader, converter)| Channel {
                reader,
                conceal: Conceal::new(in_rate, settings.conceal),
                converter,
                past: vec![0.0; span].into(),
                pause,
                missing: 0,
            })
            .collect();
        Some(Self {
            settings: PlaySettings {
                most_block,
                ..settings
            },
            in_rate,
            out_rate,
            plain: edge == Edge::Site && in_rate == out_rate,
            site: edge == Edge::Site,
            channels,
            half,
            started: false,
            engaged: false,
            slow: false,
            lag: 0.0,
            at_once: false,
            follows: None,
            offset: 0,
            next: 0,
            found: 0.0,
            drift_ppm: 0.0,
            aim: 0,
            played: 0,
            scratch: vec![0.0; scratch].into(),
            gaps: Vec::with_capacity(scratch / 2 + 2),
            stats: PlayStats::default(),
        })
    }

    /// How many channels are played.
    pub fn channels(&self) -> usize {
        self.channels.len()
    }

    /// The delay a path with this player needs for the converter, in nanoseconds: its
    /// look-ahead at a foreign edge, nothing on the site clock at the ring's rate.
    pub fn look_ahead_ns(&self) -> i64 {
        if self.plain {
            0
        } else {
            crate::time::length_ns(self.half, self.in_rate)
        }
    }

    /// At a foreign edge: how much slower than its nominal rate the output's clock is
    /// known to run, in parts in a million (below 0: faster). The player finds the rest
    /// itself; with a good figure it has nothing to find.
    pub fn set_drift(&mut self, ppm: f64) {
        if ppm.is_finite() {
            self.drift_ppm = ppm;
        }
    }

    /// At a foreign edge: the drift the player has found by itself on top of what
    /// [`Player::set_drift`] said, in parts in a million.
    pub fn found_ppm(&self) -> f64 {
        self.found * 1e6
    }

    /// The delay that was played at the start of the last block, in nanoseconds: how far
    /// the sample played lies before the place it is heard.
    pub fn delay_ns(&self) -> i64 {
        // (Without the lower half of the part below a sample: the product then has room for
        // any delay there is.)
        let ns = (self.played >> 32) * 1_000_000_000 / i128::from(self.in_rate.max(1));
        fitted(ns >> 32)
    }

    /// The same in samples of the ring's rate.
    pub fn delay_samples(&self) -> f64 {
        self.played as f64 / ONE_F
    }

    /// Whether the sound goes through the converter now.
    pub fn converts(&self) -> bool {
        self.engaged
    }

    /// What the player has done so far.
    pub fn stats(&self) -> PlayStats {
        self.stats
    }

    /// What was missing in a channel so far: of the sound that was due since the first
    /// of it arrived. The silence before that is not counted, also where the player goes back
    /// into it, to a longer delay, once the sound was heard (by no more than the ring is
    /// long: further back is another clock's time); and no sound that the source
    /// did not send, as it paused ([`PlaySettings::pause_ns`]): what is not there after all
    /// that came is counted once more comes. (The gap itself is, at once, and the longest one
    /// may be a pause.)
    pub fn missing(&self, channel: usize) -> Option<ConcealStats> {
        self.channels.get(channel).map(|c| ConcealStats {
            missing_samples: c.missing,
            ..c.conceal.stats()
        })
    }

    /// Whether the source pauses ([`PlaySettings::pause_ns`]) as far as was played: nothing
    /// of it is heard. The next block is played at just the delay it is given, so a delay
    /// that is held for the sound's sake may be let go of before
    /// ([`Held::begin_anew`](crate::delay::Held::begin_anew)).
    pub fn paused(&self) -> bool {
        let mut begun = false;
        for c in self.channels.iter().filter(|c| c.reader.first().is_some()) {
            if !c.pause.now() {
                return false;
            }
            begun = true;
        }
        self.started && begun
    }

    /// Whether the sound of channel `channel` has begun where the player reads: `false` while
    /// all that is played of it lies before the first of it that ever arrived.
    pub fn begun(&self, channel: usize) -> bool {
        let next = self.next + self.offset;
        let first = self.channels.get(channel).and_then(|c| c.reader.first());
        self.started && first.is_some_and(|first| first <= next)
    }

    /// Whether channel `channel` is the sound that channel `its` of `other` is: both read
    /// one ring.
    pub fn shares(&self, channel: usize, other: &Player, its: usize) -> bool {
        match (self.channels.get(channel), other.channels.get(its)) {
            (Some(a), Some(b)) => a.reader.same_ring(&b.reader),
            _ => false,
        }
    }

    /// Goes on where `old` is, from the next block on: for a source whose channels have
    /// changed. A channel both have ([`Player::shares`]) is played as if nothing had
    /// happened, to the sample, with its counts; one that is new begins from silence, at the
    /// delay that is played. `old` stays as it is, so what only it has can be faded out.
    ///
    /// `false`, and nothing has changed: the two were not made for the same rates with the
    /// same settings. Takes no memory.
    pub fn go_on_from(&mut self, old: &Player) -> bool {
        let made_for = |p: &Player| (p.in_rate, p.out_rate, p.plain);
        if made_for(self) != made_for(old) || self.settings != old.settings {
            return false;
        }
        (self.started, self.engaged) = (old.started, old.engaged);
        (self.slow, self.lag, self.at_once) = (old.slow, old.lag, old.at_once);
        self.follows = old.follows;
        (self.offset, self.next) = (old.offset, old.next);
        (self.found, self.drift_ppm) = (old.found, old.drift_ppm);
        (self.aim, self.played) = (old.aim, old.played);
        self.stats = old.stats;
        for c in &mut self.channels {
            let same = |o: &&Channel| o.reader.same_ring(&c.reader);
            if let Some(o) = old.channels.iter().find(same) {
                c.conceal.go_on_from(&o.conceal);
                c.converter.go_on_from(&o.converter);
                c.past.copy_from_slice(&o.past);
                (c.pause, c.missing) = (o.pause, o.missing);
            } else {
                // (A player has one channel at least, and all are at one place.)
                c.converter.go_on_beside(&old.channels[0].converter);
                c.past.fill(0.0);
                c.conceal.cut();
            }
        }
        true
    }

    /// Begins anew: the next block starts at the delay it is given, from silence, as
    /// the first did. For when what is in the rings from here on is not the sound that
    /// was played before (a source that is taken another way).
    pub fn begin_anew(&mut self) {
        self.started = false;
        self.engaged = false;
        self.slow = false;
        self.lag = 0.0;
        self.follows = None;
    }

    /// A shorter delay than the one played is gone to at once from the next block on, with a
    /// cross-fade, not slowly; what is less than [`PlaySettings::jump_ns`] still is. The
    /// sound goes on: for when others heard or seen with it have gone there at once.
    pub fn at_once(&mut self) {
        self.at_once = true;
    }

    /// How much too long a delay may be to be moved to slowly, in samples.
    fn most_ease(&self) -> i64 {
        let s = &self.settings;
        self.samples(match self.at_once {
            true => s.most_ease_ns.min(s.jump_ns),
            false => s.most_ease_ns,
        })
    }

    /// Fills one block for each channel: `out[c]` for channel `c`, all of one length.
    ///
    /// `heard` is the place on the ring's timeline where the first sample of the block
    /// will be heard. On the site clock that is its number. `delay_ns` is the delay in
    /// force: the sample played lies that far before the place heard, or as near as can
    /// be without a step ([`Player::delay_ns`] says how far).
    pub fn play<O: AsMut<[f32]>>(&mut self, heard: Position, delay_ns: i64, out: &mut [O]) {
        let len = out.iter_mut().map(|o| o.as_mut().len()).min().unwrap_or(0);
        let delay = Position::at_time(i128::from(delay_ns.max(0)), self.in_rate).0;
        // How far the place heard moves with each output sample.
        let pace = i128::from(self.in_rate) * ONE / i128::from(self.out_rate);
        if self.paused() {
            self.begin_anew();
        }
        if self.site {
            let next = heard.0 + pace * len as i128;
            let left_out = (self.follows.replace(next)).map_or(0, |next| heard.0 - next);
            // (What was due meanwhile is not played later.)
            self.at_once |= left_out > i128::from(self.samples(self.settings.jump_ns)) * ONE;
        }
        let mut from = 0;
        while from < len {
            let to = (from + self.settings.most_block).min(len);
            let mut at = heard.0 + pace * from as i128;
            if self.plain {
                // A sample's number: no part.
                at = (at >> 64) << 64;
            }
            self.block(at, delay, out, from..to);
            from = to;
        }
    }

    fn block<O: AsMut<[f32]>>(
        &mut self,
        heard: i128,
        delay: i128,
        out: &mut [O],
        at: Range<usize>,
    ) {
        if !self.started {
            self.start(heard, delay);
        }
        if self.plain && self.slow {
            // (To the end of that move first: it is a short one.)
            return self.stretch(heard, delay, out, at);
        } else if self.plain && !self.engaged {
            self.copy(heard, delay, out, at);
        } else if self.plain {
            self.ease(heard, delay, out, at);
        } else {
            self.follow(heard, delay, out, at);
        }
        self.at_once = false;
    }

    /// The first block: begins at the wanted delay, from silence.
    fn start(&mut self, heard: i128, delay: i128) {
        self.started = true;
        self.offset = 0;
        self.aim = delay;
        if self.plain {
            self.next = (heard >> 64) as i64 - up(delay);
        } else {
            let place = Position(heard - delay);
            self.next = place.whole();
            for c in &mut self.channels {
                c.converter.restart_after(place.whole(), &[]);
                c.converter.seek(place);
            }
            self.engaged = true;
        }
        for c in &mut self.channels {
            c.conceal.cut();
        }
    }

    /// The reader moves by `samples` in the sound (below 0: back, to a longer delay).
    fn jump(&mut self, samples: i64) {
        self.offset += samples;
        for c in &mut self.channels {
            c.conceal.cut();
        }
    }

    /// Whether the `len` samples from ring number `first` on are quiet in all channels.
    fn quiet(&mut self, first: SampleNo, len: usize) -> bool {
        let buf = &mut self.scratch[..len];
        self.channels.iter().all(|c| {
            c.reader.read(first, buf);
            buf.iter().all(|x| x.abs() < self.settings.quiet)
        })
    }

    /// On the site clock, no move running: the samples as they are.
    fn copy<O: AsMut<[f32]>>(&mut self, heard: i128, delay: i128, out: &mut [O], at: Range<usize>) {
        let len = at.len();
        let wanted = up(delay);
        let now = (heard >> 64) as i64 - (self.next + self.offset);
        let over = now - wanted;
        if over < 0 {
            self.slow = true;
            self.lag = 0.0;
            return self.stretch(heard, delay, out, at);
        } else if over > self.most_ease() {
            self.jump(over);
            self.stats.far_jumps += 1;
        } else if over > 0 {
            let place = self.next + self.offset;
            if self.quiet(place, len) && self.quiet(place + over, len) {
                self.jump(over);
                self.stats.sheds += 1;
            } else if over >= self.half + self.samples(self.settings.ease_least_ns).max(1) {
                for c in &mut self.channels {
                    c.converter.set_correction(0.0);
                    c.converter.restart_after(self.next, &c.past);
                }
                self.engaged = true;
                self.stats.eases += 1;
                return self.ease(heard, delay, out, at);
            }
        }
        self.played = heard - i128::from(self.next + self.offset) * ONE;
        let first = self.next + self.offset;
        for (c, out) in self.channels.iter_mut().zip(out.iter_mut()) {
            let block = &mut out.as_mut()[at.clone()];
            c.read(first, block, &mut self.gaps);
            let keep = c.past.len();
            if len >= keep {
                c.past.copy_from_slice(&block[len - keep..]);
            } else {
                c.past.copy_within(len.., 0);
                c.past[keep - len..].copy_from_slice(block);
            }
        }
        self.next += len as i64;
    }

    /// On the site clock, on the way to a longer delay: the sound is read a growing part
    /// of a sample behind the place that would be copied, until that is a whole number
    /// of samples and the delay wanted.
    fn stretch<O: AsMut<[f32]>>(
        &mut self,
        heard: i128,
        delay: i128,
        out: &mut [O],
        at: Range<usize>,
    ) {
        let len = at.len();
        let first = self.next + self.offset;
        let base = (heard >> 64) as i64 - first;
        // It ends on a whole sample, also when less is wanted meanwhile.
        let goal = (up(delay) - base).max(self.lag.ceil() as i64).max(0);
        let step = self.settings.ease_ns_per_s.max(0) as f64 * 1e-9;
        // The samples read: up to the goal and two more behind the block's first.
        let window = len + goal as usize + 2;
        let from = first - goal - 2;
        let can = step > 0.0
            && goal <= self.samples(self.settings.jump_ns)
            && window <= self.scratch.len()
            && {
                let buf = &mut self.scratch[..window];
                let mut whole = false;
                // (A channel that is new, whose sound is still to begin, holds up nothing.)
                let there = self.channels.iter().all(|c| {
                    let missing = c.reader.read(from, buf).missing;
                    whole |= missing == 0;
                    missing == 0 || missing == before(&c.reader, from, window)
                });
                there && whole
            };
        if !can {
            // Too far, or the sound is not there: at once, as after a gap.
            self.slow = false;
            self.lag = 0.0;
            self.jump(-goal);
            self.stats.rises += 1;
            return self.copy(heard, delay, out, at);
        }
        self.played = heard - i128::from(first) * ONE + (self.lag * ONE_F) as i128;
        let most = goal as f64;
        let mut end = self.lag;
        for (c, out) in self.channels.iter_mut().zip(out.iter_mut()) {
            let x = &mut self.scratch[..window];
            let found = c.reader.read(from, x);
            let block = &mut out.as_mut()[at.clone()];
            if !found.whole() {
                // Its sound is still to begin, and is faded in then.
                let all = 0..len;
                c.conceal
                    .process_due(block, std::slice::from_ref(&all), len);
                continue;
            }
            let mut lag = self.lag;
            for (i, y) in block.iter_mut().enumerate() {
                lag = (lag + step).min(most);
                let whole = lag.floor();
                let part = lag - whole;
                // The sample `whole` behind the one that would be copied.
                let j = i + goal as usize + 2 - whole as usize;
                *y = if part == 0.0 {
                    x[j]
                } else {
                    // Between the one before it and itself. The sample after it may
                    // not have arrived (the block's last, in the first moments): the
                    // line through the last two stands for it, and it counts little.
                    let (y0, y1, y2) = (x[j - 2], x[j - 1], x[j]);
                    let y3 = x.get(j + 1).copied().unwrap_or(2.0 * y2 - y1);
                    between(y0, y1, y2, y3, (1.0 - part) as f32)
                };
            }
            end = lag;
            // (So what covers a gap goes on from this sound.)
            c.conceal.process_whole(block);
        }
        self.lag = end;
        self.next += len as i64;
        if end < most {
            return;
        }
        // Arrived, on a whole sample: from here the samples are copied again.
        self.offset -= goal;
        self.slow = false;
        self.lag = 0.0;
        self.stats.slow_rises += 1;
        let first = self.next + self.offset;
        for c in &mut self.channels {
            let span = c.past.len();
            c.reader.read(first - span as i64, &mut c.past);
        }
    }

    /// On the site clock, on the way to a shorter delay through the converter.
    fn ease<O: AsMut<[f32]>>(&mut self, heard: i128, delay: i128, out: &mut [O], at: Range<usize>) {
        let len = at.len() as i128;
        let half = i128::from(self.half) * ONE;
        let mut now = self.place(heard);
        // The converter's look-ahead must have arrived.
        if now < delay + half {
            let back = up(delay + half - now);
            self.jump(-back);
            self.stats.rises += 1;
            now += i128::from(back) * ONE;
        }
        let goal = i128::from(up(delay)) * ONE + half;
        if now - goal > i128::from(self.most_ease()) * ONE {
            let on = ((now - goal) >> 64) as i64;
            self.jump(on);
            self.stats.far_jumps += 1;
            now -= i128::from(on) * ONE;
        }
        self.played = now;
        // As fast as allowed, and in the last block just as much as lands on the goal.
        let most = self.settings.ease_ns_per_s.max(0) as f64 * 1e-9;
        let share = (now - goal) as f64 / ONE_F / len as f64;
        let lands = share.abs() <= most;
        let share = share.clamp(-most, most);
        for c in &mut self.channels {
            c.converter.set_correction(share * 1e6);
        }
        self.pull(out, at);
        if !lands {
            return;
        }
        // On a whole sample: from here the samples are copied again.
        let end = heard + len * ONE - goal - i128::from(self.offset) * ONE;
        let near = |c: &Channel| (c.converter.position().0 - end).abs() < ONE >> 16;
        if !self.channels.iter().all(near) {
            return;
        }
        self.next = (end >> 64) as i64;
        let first = self.next + self.offset;
        for c in &mut self.channels {
            c.converter.set_correction(0.0);
            let span = c.past.len();
            c.reader.read(first - span as i64, &mut c.past);
        }
        self.engaged = false;
    }

    /// At a foreign edge: the converter is steered so the place played stays the delay
    /// behind the place heard.
    fn follow<O: AsMut<[f32]>>(
        &mut self,
        heard: i128,
        delay: i128,
        out: &mut [O],
        at: Range<usize>,
    ) {
        let mut now = self.place(heard);
        let over = now - delay;
        if over < -i128::from(self.samples(self.settings.jump_ns)) * ONE {
            let back = up(-over);
            self.jump(-back);
            self.stats.rises += 1;
            now += i128::from(back) * ONE;
            self.aim = now;
        } else if over > i128::from(self.most_ease()) * ONE {
            let on = (over >> 64) as i64;
            self.jump(on);
            self.stats.far_jumps += 1;
            now -= i128::from(on) * ONE;
            self.aim = now;
        }
        self.played = now;
        let follow = self.settings.follow.clamp(0.01, 100.0);
        let most = self.settings.ease_ns_per_s.max(0) as f64 * 1e-9;
        let passed = at.len() as f64 / f64::from(self.out_rate);
        // How far the sound lies off its way, and what that asks for: too much delay, a
        // little faster.
        let off = (now - self.aim) as f64 / ONE_F / f64::from(self.in_rate);
        let mut steer = 2.0 * follow * off;
        if steer.abs() > most {
            // More than a drift does: the clock itself has moved. The way begins anew
            // from here, and it says nothing of the drift.
            self.aim = now;
            steer = 0.0;
        } else {
            // What the error has added up to becomes the drift nobody told.
            let most = self.settings.most_drift_ppm.abs() * 1e-6;
            self.found = (self.found + follow * follow * off * passed).clamp(-most, most);
        }
        // The way to the delay wanted: as fast as allowed, and calmly at its end.
        let span = passed * f64::from(self.in_rate);
        let left = (delay - self.aim) as f64 / ONE_F;
        let toward = (left * (2.0 * follow * passed).min(1.0)).clamp(-most * span, most * span);
        self.aim += (toward * ONE_F) as i128;
        // (A delay that grows is played slower.)
        let ease = if span > 0.0 { -toward / span } else { 0.0 };
        let ppm = self.drift_ppm + (self.found + ease + steer) * 1e6;
        for c in &mut self.channels {
            c.converter.set_correction(ppm);
        }
        self.pull(out, at);
    }

    /// The delay now played, through the converter: how far its place lies before the
    /// place heard.
    fn place(&self, heard: i128) -> i128 {
        heard - self.channels[0].converter.position().0 - i128::from(self.offset) * ONE
    }

    /// Fills the block from the converters, feeding them what they need.
    fn pull<O: AsMut<[f32]>>(&mut self, out: &mut [O], at: Range<usize>) {
        let Self {
            channels,
            scratch,
            gaps,
            stats,
            ..
        } = self;
        let (begin, offset) = (self.next, self.offset);
        let mut end = begin;
        for (c, out) in channels.iter_mut().zip(out.iter_mut()) {
            let block = &mut out.as_mut()[at.clone()];
            let mut next = begin;
            let mut done = 0;
            loop {
                done += c.converter.pull(&mut block[done..]);
                if done == block.len() {
                    break;
                }
                let need = c
                    .converter
                    .needed(block.len() - done)
                    .min(c.converter.room())
                    .min(scratch.len());
                if need == 0 {
                    block[done..].fill(0.0);
                    stats.unmade += (block.len() - done) as u64;
                    break;
                }
                let input = &mut scratch[..need];
                c.read(next + offset, input, gaps);
                c.converter.push(input);
                next += need as i64;
            }
            end = next;
        }
        self.next = end;
    }

    /// A length in nanoseconds as whole samples of the ring's rate, rounded up.
    fn samples(&self, ns: i64) -> i64 {
        crate::time::samples_up(ns.max(0), self.in_rate)
    }
}

/// How many of the `len` samples from number `first` on lie before the first sound that
/// ever arrived: all of them while none has.
fn before(reader: &Reader, first: SampleNo, len: usize) -> usize {
    reader.first().map_or(len, |n| {
        n.saturating_sub(first).clamp(0, len as i64) as usize
    })
}

/// The sound at the part `t` (0 to 1) of the way from `y1` to `y2`, by the curve through
/// four samples in a row that has at each of the two the slope of its neighbours.
fn between(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let a = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let b = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c = 0.5 * (y2 - y0);
    ((a * t + b) * t + c) * t + y1
}

/// A length with 64 places as whole samples, rounded up.
fn up(length: i128) -> i64 {
    ((length + ONE - 1) >> 64) as i64
}
