//! The flow on the sound engine (`idn-sound`): one buffer and one decision for when a
//! sample is heard.
//!
//! ```text
//! packet ► decoded as it arrives ► a timed ring for each channel, by sample number
//!   ► the personal mix, when the samples' time has come ► two rings (left, right)
//!   ► the engine's playing end ► the card
//! ```
//!
//! - **Numbers.** A packet carries its frame's number and length, so every sample has its
//!   place in the desk's own count at 48 kHz: exact, whatever the network does. The count
//!   goes on while the desk sends nothing, so a number that is missing is sound that is
//!   missing. Only a desk that does not count so leaves time out between two numbers: more
//!   than [`TimedSettings::desk_gap_ns`] of it is put back by the time in the packets, if
//!   the frame came that much later too (else it is the desk's clock that was set).
//! - **Time.** The desk's count is laid against this machine's clock by the desk's own times
//!   where both machines are on the site clock ([`In::arrived`]'s `taken`): the time on the
//!   network is then known, and is part of the delay. Else by the arrivals that come
//!   earliest. Both through `idn_sound::fit`, as the card's count is by its calls. Nothing
//!   is converted on the way in: the one converter is the playing end's, and evens out the
//!   desk's clock and the card's in one step.
//! - **Whose time.** The desk's times are judged by the rules every program of IDN judges a
//!   source's clock by (`idn_sound::ends::SoundJudge`: too old for the way here, by the
//!   session's round trip, ahead, or sliding), and are never gone by where all sound would
//!   come later by them than is waited for. Then the arrivals are gone by, and the status
//!   says that the desk's clock is not believed ([`In::desk_clock`]).
//!   When a desk's times are taken from here on, or no longer, or its clock is found to
//!   have been set, the line is laid anew, what was learned is forgotten, and the delay in
//!   force begins anew: what was held belongs to the old line. A clock that was only set
//!   back takes the line and what was learned with it, and nothing of it is heard. Where the
//!   desk's times can no longer be told on this machine's clock (the site's is gone) nothing
//!   was wrong with them: the line goes on from where it is, by the arrivals less what the
//!   way here was last found to take, and what was learned stays; so it does when they can
//!   be told again.
//! - **Delay.** The parts that are known, what the lateness of arrivals has taught
//!   (`idn_sound::delay::Learned`), and a small safety. That sum is played and stated.
//!   Without the site clock the shortest time a packet takes on the network cannot be seen
//!   from one end: it is not in the sum then ([`Figures::network_whole`]), unless it was
//!   known until the site clock went.
//! - **Held up for a while.** A sender short of processor sends in bursts: all its sound comes,
//!   tens of milliseconds late. That is waited for from the first late frame on, and let go of
//!   at once some seconds after the last (`idn_sound::brief`), beside what is learned. A frame
//!   whose place was covered meanwhile is heard after all then. Where the desk says that it was
//!   late itself ([`crate::wire::SENT_LATE`]), nothing is learned of the network from it.
//! - **Missing sound.** A frame that is not here when its time comes is covered by the
//!   codec, for [`TimedSettings::codec_conceal_ns`]. After that, and where the codec's
//!   cover came too late, the engine's own (`idn_sound::conceal`) takes over, which fades
//!   to silence and back. The codec's cover is made a little before the frame's time
//!   ([`TimedSettings::cover_ahead_ns`]), since the thread that makes it wakes late now and
//!   then. A frame that still comes before its time takes the cover's place.
//! - **The end.** What the card is given has gone through the engine's last stage
//!   (`idn_sound::last`): never above its ceiling, its look-ahead part of the delay.
//!
//! [`In`] is the network's side, [`Out`] the card's. Neither reads a clock: `now` is an
//! argument, the same steady clock for both. The card's side takes no memory and waits for
//! no lock.

use super::mixing::Compiled;
use super::{Config, Counters, LockOk as _};
use crate::wire::{Audio, SENT_LATE, TIME_SITE};
use idn_sound::brief::{Brief, BriefSettings};
use idn_sound::conceal::{Conceal, ConcealSettings};
use idn_sound::convert::Position;
use idn_sound::dead::DeadTold;
use idn_sound::delay::{Delay, Held, HoldSettings, LearnSettings, Learned, NetWait, PARTS, Part};
use idn_sound::ends::{Grade, Judged, SoundJudge, TrustSettings};
use idn_sound::fit::{Fit, FitSettings, NetworkFit};
use idn_sound::last::{Last, LastSettings};
use idn_sound::play::{Edge, PlaySettings, Player};
use idn_sound::ring::{Reader, Writer, ring};
use idn_sound::safety::Safety;
use idn_sound::still::Still;
use idn_sound::time::{Account, Clock, Ns, SampleNo, length_ns, sample_at, samples_up};
use idn_voice_audio::jitter::SeqExtend;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The most frames of the card played in one go; a longer call is played in parts.
const MOST: usize = 4_096;
/// The mix is made in pieces of at most this many samples.
const PIECE: usize = 256;
/// How many of the newest frames' packets are remembered, to know one that comes twice.
const SEEN: u64 = 64;
/// A frame's number this far from the newest is another flow's (seconds).
const FAR: u64 = 400;
/// The longest the thread that covers late frames sleeps, ns.
const LOOK_NS: i64 = 20_000_000;
/// The room between what the mix is made for and what the playing end is sure to read, in
/// samples at 48 kHz, stated as processing.
const ROOM: i64 = 16;
/// Of that, what is kept for the rounding of places.
const ROUNDING: i64 = 4;

/// The figures of the timed path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TimedSettings {
    /// What is learned of the network.
    pub learn: LearnSettings,
    /// What is waited for a while where sound is held up again and again.
    pub brief: BriefSettings,
    /// How the desk's count and the card's are fitted to this machine's clock. (The desk's
    /// by its arrivals: with the figures for a network, [`FitSettings::over_network`].)
    pub fit: FitSettings,
    pub play: PlaySettings,
    pub hold: HoldSettings,
    /// How a channel is covered where the codec has not.
    pub conceal: ConcealSettings,
    /// The room on top: a share of the wait for the network, and at least a fixed one.
    pub safety: Safety,
    /// How long the codec covers frames that are not there, ns.
    pub codec_conceal_ns: i64,
    /// How long before a frame's time its cover is made, ns: what a thread's waking up may
    /// cost. It is less where frames still come so late as a rule: a cover is made no
    /// sooner than nearly every frame is here, else each would be decoded behind a cover.
    /// (On a network that is never late there is only the safety to make it in.)
    pub cover_ahead_ns: i64,
    /// What decoding a frame is allowed, ns: that much must be left for one to take its
    /// cover's place, and no cover is made sooner than that after frames usually come.
    pub decode_ns: i64,
    /// How fast it is learned when frames usually come, ns for each one that comes later
    /// than that ([`Usual`]).
    pub usual_step_ns: i64,
    /// How long a flow's first frames only tell the time, ns.
    pub settle_ns: i64,
    /// Time between two frames that their numbers don't account for: from this on, ns, the
    /// desk left sound out, and the numbers move on by it, if the frame came later by it
    /// too. (Less is its thread's unrest: a desk that counts what it leaves out has none.)
    pub desk_gap_ns: i64,
    /// When the desk's own times are no longer taken, and what counts as its clock being
    /// set: as everywhere.
    pub trust: TrustSettings,
    /// A frame whose time lies further before its place on the line than this, ns, was
    /// stamped by a clock that was set back since: no network makes a time earlier. (Well
    /// inside the safety: up to it nothing is done, and nothing may be lost.)
    pub desk_back_ns: i64,
    /// The gain, the peak control and the dither at the end.
    pub last: LastSettings,
    /// A card whose calls are off its count by more than this, ns, stood still: its clock
    /// is fitted anew.
    pub card_gap_ns: i64,
}

impl Default for TimedSettings {
    fn default() -> Self {
        TimedSettings {
            learn: LearnSettings::default(),
            brief: BriefSettings::default(),
            fit: FitSettings {
                // (A radio link is slower for some seconds now and then: no clock was set.)
                network: NetworkFit {
                    step_windows: 0,
                    ..NetworkFit::default()
                },
                ..FitSettings::default()
            },
            play: PlaySettings {
                // (In the ear a delay left over from a break is not carried for long.)
                most_ease_ns: 50_000_000,
                most_block: MOST,
                ..PlaySettings::default()
            },
            hold: HoldSettings::default(),
            conceal: ConcealSettings::default(),
            safety: Safety::default(),
            codec_conceal_ns: 20_000_000,
            cover_ahead_ns: 1_000_000,
            decode_ns: 100_000,
            usual_step_ns: 500_000,
            settle_ns: 100_000_000,
            desk_gap_ns: 20_000_000,
            trust: TrustSettings::default(),
            desk_back_ns: 100_000,
            last: LastSettings::default(),
            card_gap_ns: 200_000_000,
        }
    }
}

impl TimedSettings {
    /// By the app's configuration. `buffer_ms` is what is allowed in a flow's first seconds,
    /// with a frame of the usual length counted in.
    pub fn of(cfg: &Config) -> TimedSettings {
        let frame_ms = crate::FRAME_SAMPLES as f32 * 1000.0 / crate::RATE as f32;
        // (A second at the most: the rings are made for it.)
        let most_ns = i64::from(NetWait::MOST_MS) * 1_000_000;
        let first_ms = (cfg.buffer_ms - frame_ms).clamp(0.0, NetWait::MOST_MS as f32);
        let base = TimedSettings::default();
        TimedSettings {
            learn: LearnSettings {
                first_ns: (f64::from(first_ms) * 1e6) as i64,
                wait: match cfg.net_wait {
                    NetWait::Fixed(ns) => NetWait::Fixed(ns.min(most_ns)),
                    wait => NetWait::Ceiling(wait.allowed(most_ns)),
                },
                ..base.learn
            },
            safety: Safety::of_pct(cfg.net_safety_pct),
            ..base
        }
    }

    /// How long after it was taken a frame may come and still be heard, ns. `None`: as long
    /// as is learned.
    fn waited_ns(&self) -> Option<i64> {
        let most = self.learn.wait.most_ns()?;
        // (Under a ceiling the share is inside it: beyond it there is the least alone.)
        Some(most.saturating_add(self.safety.least_ns - self.decode_ns))
    }

    /// A ring's length: twice the longest wait for the network, and the rest of the path.
    fn ring(&self) -> usize {
        let longest = self.learn.wait.most_ns().unwrap_or(1_000_000_000);
        samples_up(2 * longest + 300_000_000, crate::RATE) as usize
    }
}

/// What makes sound of a channel's packets.
pub(crate) trait Decode: Sized {
    /// How far the sound it gives lies behind the sound that was coded, in samples.
    const LOOK_AHEAD: usize;
    /// How far the frame before reaches into a frame's sound, in samples.
    const OVERLAP: usize;

    fn make() -> Option<Self>;

    /// A frame's samples; with no `data`, `samples` made up from what came before.
    fn frame(&mut self, data: Option<&[u8]>, samples: usize) -> Option<&[f32]>;
}

impl Decode for crate::codec::Decoder {
    const LOOK_AHEAD: usize = crate::codec::LOOK_AHEAD;
    // (Opus's low-delay coding: 2.5 ms, whatever the frame's length.)
    const OVERLAP: usize = 120;

    fn make() -> Option<Self> {
        crate::codec::Decoder::new().ok()
    }

    fn frame(&mut self, data: Option<&[u8]>, samples: usize) -> Option<&[f32]> {
        self.decode_quiet(data, samples)
    }
}

/// The desk's count against this machine's clock.
#[derive(Clone, Copy, Debug)]
struct Line {
    /// At this moment …
    at: Ns,
    /// … this place of the count would arrive, by the earliest arrivals.
    place: Position,
    /// How much slower than 48 kHz the desk counts, in parts in a million.
    ppm: f64,
}

impl Line {
    fn place_at(&self, t: Ns) -> Position {
        let passed = (t - self.at) as f64 * 1e-9 * f64::from(crate::RATE) / (1.0 + self.ppm * 1e-6);
        let sum = self.place.part() + passed;
        let whole = sum.floor();
        Position::new(self.place.whole() + whole as i64, sum - whole)
    }
}

/// What the network's side tells the card's.
#[derive(Clone, Copy, Debug, Default)]
struct Told {
    /// `None`: nothing to play (no flow, or its first moments).
    line: Option<Line>,
    needs: Delay,
    /// How often the line became another altogether: the delay begins anew with each.
    anew: u64,
    /// How often it was laid elsewhere at all: with each of those, and where it went back
    /// with the desk's clock; and how often more was waited at once for sound that is held up
    /// ([`In::rises`]).
    lines: u64,
    /// How often more was waited than is needed: as the flow's beginning turned out to have
    /// asked for too much ([`Learned::start_over`]), or sound that was held up comes in time
    /// again ([`Brief::let_go`]). The delay held is let go of at once, and the sound goes on.
    waits: u64,
}

/// One channel on the card's side.
struct Voice {
    reader: Reader,
    conceal: Conceal,
    /// The gains now, their step a sample and the steps left to the mix's.
    now: (f32, f32),
    step: (f32, f32),
    left: usize,
    /// Whether any of its sound was there yet.
    heard: bool,
}

impl Voice {
    /// The gains glide to `to` over 5 ms, as with every change of the mix.
    fn aim(&mut self, to: (f32, f32)) {
        self.left = crate::FRAME_SAMPLES;
        let n = self.left as f32;
        self.step = ((to.0 - self.now.0) / n, (to.1 - self.now.1) / n);
    }
}

/// A channel of the mix. No voice: the card's side has it already.
struct Slot {
    id: u16,
    gains: (f32, f32),
    voice: Option<Voice>,
}

/// A new mix on its way to the card's side, and what that side let go of, to be freed here.
#[derive(Default)]
struct Hand {
    next: Option<Vec<Slot>>,
    spent: Option<Vec<Slot>>,
}

/// What the two sides share. The card's side only ever tries the locks.
#[derive(Default)]
pub(crate) struct Shared {
    told: Mutex<Told>,
    hand: Mutex<Hand>,
    /// A mix waits in `hand`.
    waiting: AtomicBool,
    /// The card told of a fault (frames lost).
    fault: AtomicBool,
    /// When the card's thread stood still: what came meanwhile was not late on its way.
    still: Still,
    /// For the status: the delay played, the delay wanted part by part, how often sound was
    /// missing at its time, and how often the delay moved at once.
    played_ns: AtomicI64,
    parts: [AtomicI64; PARTS.len()],
    holes: AtomicU64,
    jumps: AtomicU64,
    /// How long after its earliest arrival a frame is mixed, as it really is: what is
    /// allowed for the network and the safety, with a delay left over from before or one
    /// not reached yet. 0: nothing is played.
    in_force_ns: AtomicI64,
    /// The line that figure is told against ([`Told::lines`]).
    in_force_of: AtomicU64,
    /// For the status: what is allowed for the network, and what would be if nothing were
    /// set.
    net_ns: AtomicI64,
    net_learned_ns: AtomicI64,
    /// And what of it only for a while ([`Brief::ns`]).
    brief_ns: AtomicI64,
    /// The network's dead moments ([`Learned::dead_moments`]).
    dead: DeadTold,
    /// See [`Figures::network_whole`].
    network_whole: AtomicBool,
}

/// How the path does, for the status.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Figures {
    /// The wait for the network with the converter, the last stage and the safety: as
    /// played, and as wanted.
    pub buffer_ms: f32,
    pub target_ms: f32,
    /// What is allowed for the network, and what would be if nothing were set.
    pub net_ms: f32,
    pub net_learned_ms: f32,
    /// What is waited at least for a while, for sound that is held up; 0: nothing.
    pub brief_ms: f32,
    /// How often the network was dead for a moment, and the longest of them.
    pub dead_moments: u64,
    pub longest_dead_ms: f64,
    /// The card's block and its own delay.
    pub output_ms: f32,
    /// From the first sample of a frame at the desk's coder to the ear, without the
    /// shortest time on the network (but see `network_whole`); and the part of it that is
    /// the coder's, which the desk's own figure counts too.
    pub whole_ms: f32,
    pub source_ms: f32,
    /// The desk's times are on this machine's clock, or were until that was gone: all of the
    /// time on the network is in the figures.
    pub network_whole: bool,
}

impl Shared {
    fn figures(&self) -> Figures {
        let part = |p: Part| self.parts[p as usize].load(Ordering::Relaxed);
        let played = self.played_ns.load(Ordering::Relaxed);
        let wanted: i64 = PARTS.iter().map(|p| part(*p)).sum();
        let source = part(Part::Source);
        let output = part(Part::Block) + part(Part::Output);
        let ms = |ns: i64| ns.max(0) as f32 / 1e6;
        Figures {
            buffer_ms: ms(played - source - output),
            target_ms: ms(wanted - source - output),
            net_ms: ms(self.net_ns.load(Ordering::Relaxed)),
            net_learned_ms: ms(self.net_learned_ns.load(Ordering::Relaxed)),
            brief_ms: ms(self.brief_ns.load(Ordering::Relaxed)),
            dead_moments: self.dead.now().count,
            longest_dead_ms: self.dead.now().longest_ms(),
            output_ms: ms(output),
            whole_ms: ms(played),
            source_ms: ms(source),
            network_whole: self.network_whole.load(Ordering::Relaxed),
        }
    }
}

/// One channel on the network's side.
struct InChannel<D> {
    id: u16,
    decoder: D,
    writer: Writer,
    /// The number of the first sample of the frame expected next. `None` until its first.
    next: Option<SampleNo>,
    /// Samples the codec has made up since the last frame that came.
    made_up: usize,
    /// The last cover, and the number of the first sample of the frame it stands for:
    /// that frame may still come in time.
    cover: Vec<f32>,
    covers: Option<SampleNo>,
}

impl<D: Decode> InChannel<D> {
    /// The frame expected next is not coming in time: the codec covers it.
    fn cover(&mut self, samples: usize) {
        let Some(next) = self.next else {
            return;
        };
        self.covers = None;
        if let Some(pcm) = self.decoder.frame(None, samples) {
            self.writer.write(next - D::LOOK_AHEAD as i64, pcm);
            self.cover.clear();
            self.cover.extend_from_slice(pcm);
            self.covers = Some(next);
        }
        self.next = Some(next + samples as i64);
        self.made_up += samples;
    }

    /// The frame that begins at `first` comes after it and others behind it were covered, and it
    /// can still be heard, since more is waited from now on: the channel goes back to it. `false`:
    /// sound of its own came after it already.
    fn go_back(&mut self, first: SampleNo) -> bool {
        let covered = |next: SampleNo| (next - self.made_up as i64..next).contains(&first);
        if !self.next.is_some_and(covered) {
            return false;
        }
        self.next = Some(first);
        self.covers = None;
        self.made_up = 0;
        true
    }

    /// The frame that begins at `first` came after its cover was made, and its time is
    /// still ahead: it takes the cover's place. Whether it could.
    ///
    /// The decoder has gone on by the cover, so the end of the frame before, which is
    /// part of this one's first samples, is right in the cover only: from there the sound
    /// goes over to the frame. All after it is the frame's own, and the next follows it as
    /// if nothing had been.
    fn give_way(&mut self, first: SampleNo, data: &[u8], samples: usize) -> bool {
        if self.covers != Some(first) || self.cover.len() != samples {
            return false;
        }
        let Some(pcm) = self.decoder.frame(Some(data), samples) else {
            return false;
        };
        if pcm.len() < samples {
            return false;
        }
        for (i, (x, new)) in self.cover.iter_mut().zip(pcm).enumerate() {
            *x = if i < D::OVERLAP {
                let share = (i + 1) as f32 / (D::OVERLAP + 1) as f32;
                *x + (new - *x) * share
            } else {
                *new
            };
        }
        self.writer.write(first - D::LOOK_AHEAD as i64, &self.cover);
        self.covers = None;
        self.made_up = 0;
        true
    }
}

/// The newest frame.
#[derive(Clone, Copy)]
struct Newest {
    /// Its number, unwrapped.
    seq: u64,
    /// Its first sample's.
    first: SampleNo,
    samples: usize,
    time: u64,
    flags: u8,
    parts: u8,
}

/// Frames the codec covered, each counted once however many channels it has.
#[derive(Default)]
struct Covered {
    to: SampleNo,
    frames: u64,
}

impl Covered {
    fn note(&mut self, frame: Option<SampleNo>) {
        if let Some(n) = frame.filter(|n| *n >= self.to) {
            self.to = n + 1;
            self.frames += 1;
        }
    }

    /// The frame last counted came in time after all (counted back once, with the first
    /// of its channels).
    fn take_back(&mut self, frame: SampleNo) {
        if self.to == frame + 1 {
            self.to = frame;
            self.frames = self.frames.saturating_sub(1);
        }
    }
}

/// How late frames usually come: all but one in a hundred come sooner. Unlike what is
/// allowed for the network, which is made for the latest of many minutes, it follows within
/// seconds.
#[derive(Debug, Default)]
struct Usual {
    ns: i64,
}

impl Usual {
    /// A frame came this late. Up by a step for one that is later, and down by a hundredth
    /// of it for one that is not: it stays where one in a hundred is.
    fn note(&mut self, late_ns: i64, step_ns: i64) {
        if late_ns > self.ns {
            self.ns = self.ns.saturating_add(step_ns).min(late_ns);
        } else {
            self.ns = (self.ns - step_ns / 100).max(0);
        }
    }
}

/// How the desk's clock is taken, for the status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeskClock {
    /// [`Grade::name`]; "" before the first packet.
    pub name: &'static str,
    /// While its times are not believed: how old they are as a frame arrives, ns (less than
    /// 0: ahead).
    pub off_ns: Option<i64>,
    /// Not believed for being late, and that may as well be the way here: the lateness that
    /// was allowed for, ns.
    pub way_or_ns: Option<i64>,
}

/// The network's side: packets in, decoded into the rings.
pub(crate) struct In<D> {
    settings: TimedSettings,
    shared: Arc<Shared>,
    channels: Vec<InChannel<D>>,
    /// Whether the desk's own times lay its count (else the arrivals). `None`: no packet yet.
    by_desk: Option<bool>,
    /// By the arrivals, where the desk's times were good until none could be told: what the
    /// way here took at least by them, ns. The line lies that much before the arrivals.
    way_ns: Option<i64>,
    /// Which of the two it is to be.
    judge: SoundJudge,
    /// See [`Told::anew`], [`Told::lines`] and [`Told::waits`].
    anew: u64,
    lines: u64,
    waits: u64,
    fit: Fit,
    /// `fit`'s restarts as last seen.
    fits: u64,
    learned: Learned,
    /// What is waited for a while beside that, and how often that became more.
    brief: Brief,
    rises: u64,
    usual: Usual,
    newest: Option<Newest>,
    /// The frames lately seen: their numbers and packets (a bit each).
    seen: [(u64, u64); SEEN as usize],
    /// One past the highest sample number given so far: they only ever grow, so old sound
    /// in a ring is never taken for new.
    end: SampleNo,
    /// Samples since the flow began, while it settles.
    settled: i64,
    covered: Covered,
    loss: f32,
    counters: Counters,
}

impl<D: Decode> In<D> {
    fn new(settings: TimedSettings, shared: Arc<Shared>) -> Self {
        In {
            settings,
            shared,
            channels: Vec::new(),
            by_desk: None,
            way_ns: None,
            judge: SoundJudge::new(settings.trust, settings.waited_ns()),
            anew: 0,
            lines: 0,
            waits: 0,
            fit: Fit::new(crate::RATE, settings.fit.over_network()),
            fits: 0,
            learned: Learned::new(settings.learn),
            brief: Brief::new(settings.brief, settings.learn.wait),
            rises: 0,
            usual: Usual::default(),
            newest: None,
            seen: [(0, 0); SEEN as usize],
            end: 0,
            settled: 0,
            covered: Covered::default(),
            loss: 0.0,
            counters: Counters::default(),
        }
    }

    /// Forgets the flow: silence until another has begun.
    pub fn begin_again(&mut self) {
        self.newest = None;
        self.seen = [(0, 0); SEEN as usize];
        self.end += 2 * self.settings.ring().next_power_of_two() as i64;
        self.by_desk = None;
        self.way_ns = None;
        self.judge.begin_again();
        self.lines += 1;
        self.fit.reset();
        self.forget_lateness();
        self.settled = 0;
        for c in &mut self.channels {
            c.next = None;
            c.made_up = 0;
            c.covers = None;
        }
        self.shared.in_force_ns.store(0, Ordering::Relaxed);
        *self.shared.told.lock_ok() = Told::default();
    }

    /// The mix from now on. Its new channels' decoders and rings are made here.
    pub fn offer(&mut self, mix: &Compiled) {
        self.channels
            .retain(|c| mix.chans.iter().any(|m| m.0 == c.id));
        let shared = self.shared.clone();
        let mut hand = shared.hand.lock_ok();
        // What the card's side let go of: freed here.
        drop(hand.spent.take());
        // A mix it never took: the voices in it go on in this one.
        let mut untaken = hand.next.take().unwrap_or_default();
        let mut slots: Vec<Slot> = Vec::with_capacity(mix.chans.len());
        for &(id, left, right) in &mix.chans {
            if slots.iter().any(|s| s.id == id) {
                continue;
            }
            let voice = if self.channels.iter().any(|c| c.id == id) {
                untaken
                    .iter_mut()
                    .find(|s| s.id == id)
                    .and_then(|s| s.voice.take())
            } else {
                // (One that can't be made is tried again with the next mix.)
                let Some(decoder) = D::make() else {
                    continue;
                };
                let (writer, reader) = ring(self.settings.ring());
                self.channels.push(InChannel {
                    id,
                    decoder,
                    writer,
                    next: None,
                    made_up: 0,
                    cover: Vec::with_capacity(crate::MAX_FRAME_SAMPLES),
                    covers: None,
                });
                Some(Voice {
                    reader,
                    conceal: Conceal::new(crate::RATE, self.settings.conceal),
                    now: (0.0, 0.0),
                    step: (0.0, 0.0),
                    left: 0,
                    heard: false,
                })
            };
            slots.push(Slot {
                id,
                gains: (left, right),
                voice,
            });
        }
        hand.next = Some(slots);
        shared.waiting.store(true, Ordering::Release);
    }

    /// The round trip of the session, measured at `now`, ns; `None`: not known from here on
    /// (another session). Frames that all come later than that explains have old times.
    pub fn round_trip(&mut self, trip_ns: Option<i64>, now: Ns) {
        self.judge.round_trip(trip_ns, now);
    }

    /// How the desk's clock is taken.
    pub fn desk_clock(&self) -> DeskClock {
        let grade = self.judge.grade().unwrap_or(Grade::Estimated);
        DeskClock {
            name: self.newest.map_or("", |_| grade.name()),
            off_ns: self.judge.clock_off_ns(),
            way_or_ns: self.judge.way_or_clock_ns(),
        }
    }

    /// Whether the desk's times lay the count from the frame `a` of `samples` samples on,
    /// whose last sample was `taken` (`None`: no clock says it) and which came at `now`.
    /// `back`: its clock was set back by this just before it, ns.
    fn judge_times(
        &mut self,
        a: &Audio,
        samples: usize,
        taken: Option<Ns>,
        back: i64,
        now: Ns,
    ) -> Judged {
        let Some(taken) = taken else {
            self.judge.begin_again();
            return Judged::default();
        };
        if back > 0 {
            self.judge.set_back(back);
        }
        let off = (now - taken).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        // (Its time as a number, not its place in the count, which goes on by itself.)
        let first = sample_at(Ns::from(a.time), crate::RATE);
        let numbers = Account::taken(first, crate::RATE, Clock::Unlocked);
        let here = match off {
            1.. => self.shared.still.within(now - Ns::from(off), now),
            _ => 0,
        };
        self.judge.note(&numbers, samples as i64, off, here, now)
    }

    /// By how much the desk's clock was set back before the frame that ends with the number
    /// `end` was `taken`, ns; 0: it was not. Its time lies before its place on the line then,
    /// and it is older by that as it comes at `now`. (One whose number alone lies further on
    /// is not.)
    fn set_back_by(&self, end: SampleNo, taken: Ns, now: Ns) -> i64 {
        let Some(due) = self.fit.time_of(end as f64) else {
            return 0;
        };
        let back = (due - taken).clamp(0, i128::from(i64::MAX)) as i64;
        let usual = i128::from(self.judge.least_ns().unwrap_or(0));
        let older = now - taken - usual >= i128::from(back / 2);
        if older && back > self.settings.desk_back_ns.max(0) {
            back
        } else {
            0
        }
    }

    /// The desk's count is laid by its own times from here on, or by the arrivals: another
    /// line altogether. Its own times are as good as a card's; arrivals have a network in
    /// them.
    fn lay_by(&mut self, by_desk: bool) {
        let fit = self.settings.fit;
        let fit = if by_desk { fit } else { fit.over_network() };
        self.fit = Fit::new(crate::RATE, fit);
        self.fits = 0;
        self.by_desk = Some(by_desk);
        self.way_ns = None;
    }

    /// The desk's times can no longer be told, and were good until the frame before: the line
    /// goes on from where it is to the frame that ends with the number `end`, and from there by
    /// the arrivals, each taken to be `way_ns` on its way at least. What was learned against it
    /// is still true, and nothing is heard.
    fn go_on_by_arrivals(&mut self, end: SampleNo, way_ns: i64) {
        let line = self.line_to(end, 0, self.settings.fit.over_network());
        self.lay_by(false);
        self.fit = line;
        self.way_ns = Some(way_ns.max(0));
    }

    /// The line as it is up to the number `end`, laid `sooner_ns` before that, for a fit with
    /// other settings: its place and its slope.
    fn line_to(&self, end: SampleNo, sooner_ns: i64, settings: FitSettings) -> Fit {
        let apart = i64::from(crate::RATE) / 2;
        let points = (0..LINE_POINTS).rev().filter_map(|k| {
            let n = end - k * apart;
            Some((n, self.fit.time_of(n as f64)? - Ns::from(sooner_ns)))
        });
        Fit::of_seen(crate::RATE, settings, points)
    }

    /// The desk's times can be told again, and place the frame that ends with the number `end`
    /// where the line is that went on without them ([`In::go_on_by_arrivals`]), or close by:
    /// they lay it from here on, and what was learned goes with it. `false`: there is no such
    /// line, or it lies elsewhere.
    fn go_on_by_desk(&mut self, end: SampleNo, taken: Option<Ns>) -> bool {
        let due = self.way_ns.and_then(|_| self.fit.time_of(end as f64));
        let (Some(due), Some(taken)) = (due, taken) else {
            return false;
        };
        if (due - taken).abs() > Ns::from(SAME_LINE_NS) {
            return false;
        }
        let earlier = (due - taken) as i64;
        let line = self.line_to(end, earlier, self.settings.fit);
        self.lay_by(true);
        self.fit = line;
        self.learned.all_later_by(earlier);
        self.brief.all_later_by(earlier);
        self.usual.ns = self.usual.ns.saturating_add(earlier).max(0);
        self.lines += 1;
        true
    }

    /// The delay in force belongs to the line before.
    fn begin_line_anew(&mut self) {
        self.anew += 1;
        self.lines += 1;
    }

    /// Lateness against the old line means something else from here on.
    fn forget_lateness(&mut self) {
        self.learned.forget();
        self.waits += u64::from(self.brief.forget());
        self.usual = Usual::default();
    }

    /// What is waited for the network at `now`, ns: as learned, or for a while more.
    fn need(&mut self, now: Ns) -> i64 {
        self.learned.need(now).max(self.brief.ns())
    }

    /// What the path up to the mix needs, the room on top included. (A frame's first sample
    /// waits for the whole frame and the coder's look-ahead.)
    fn needs(&mut self, now: Ns) -> Delay {
        let samples = self.newest.map_or(0, |n| n.samples + D::LOOK_AHEAD);
        let needs = Delay::none()
            .with(Part::Source, length_ns(samples as i64, crate::RATE))
            .with(Part::Network, self.need(now));
        self.settings.safety.on(needs, self.settings.learn.wait)
    }

    fn note_loss(&mut self, share: f32) {
        self.loss += (share - self.loss) * 0.005;
    }

    /// A packet has arrived at `now`. `taken`: when its frame's first sample was taken, on
    /// the clock of `now`, where the desk's time can be told on it (both machines on the
    /// site clock).
    pub fn arrived(&mut self, a: &Audio, now: Ns, taken: Option<Ns>) {
        let samples = usize::from(a.frame_samples).clamp(120, crate::MAX_FRAME_SAMPLES);
        let mut seq = SeqExtend::extend(a.seq, self.newest.map(|n| n.seq));
        if self.newest.is_some_and(|n| seq.abs_diff(n.seq) > FAR) {
            self.counters.restarts += 1;
            self.begin_again();
            seq = SeqExtend::extend(a.seq, None);
        }
        if self.newest.is_some_and(|n| seq + SEEN <= n.seq) {
            self.counters.late += 1;
            return;
        }
        let seen = &mut self.seen[(seq % SEEN) as usize];
        if seen.0 != seq {
            *seen = (seq, 0);
        }
        let bit = 1u64 << (a.part % 64);
        if seen.1 & bit != 0 {
            self.counters.duplicates += 1;
            return;
        }
        let frame_begins = seen.1 == 0;
        seen.1 |= bit;
        self.counters.packets += 1;

        let first = self.place(a, seq, samples, frame_begins, now);
        self.end = self.end.max(first + samples as i64);

        // When it was taken, or came: the count fitted, its lateness learned.
        let end = first + samples as i64;
        let taken = taken.map(|t| t + i128::from(length_ns(samples as i64, crate::RATE)));
        let was = self.by_desk;
        let in_order = frame_begins && self.newest.is_some_and(|n| n.seq == seq);
        let back = match taken.filter(|_| in_order && was == Some(true)) {
            Some(taken) => self.set_back_by(end, taken, now),
            None => 0,
        };
        // (Before the judge forgets it: it does where no time is told. And not what the way
        // takes just now, perhaps slower: the line would lie too early once it is quick again.)
        let way = match (was, taken) {
            (Some(true), None) => self.judge.way_ns(),
            _ => None,
        };
        let sent_late = a.flags & SENT_LATE != 0;
        // (One look a frame: its packets have one time. And none at one that the desk itself sent
        // late: it is not its clock that makes it old.)
        let looks = !(sent_late && was == Some(true) && taken.is_some());
        let judged = if frame_begins && looks {
            self.judge_times(a, samples, taken, back, now)
        } else {
            Judged {
                by_numbers: was == Some(true),
                set: false,
            }
        };
        let by_desk = judged.by_numbers;
        let changed = was != Some(by_desk);
        let set = judged.set && by_desk;
        // Only that its times can't be told any more, or can again, moves nothing.
        let goes_on = match way {
            Some(way) if changed => {
                self.go_on_by_arrivals(end, way);
                true
            }
            _ => changed && by_desk && self.go_on_by_desk(end, taken),
        };
        let changed = changed && !goes_on;
        let other_way = changed && was.is_some();
        if goes_on {
            // (The line is laid.)
        } else if changed {
            self.lay_by(by_desk);
        } else if set {
            // The desk's clock was set: the line is set down again, its slope stays.
            self.fit.reset();
        } else if back > 0 {
            // Set back: the line goes back with it, and what was learned with the line. Both
            // together move nothing that is heard. (Else all frames would look later by it
            // than is waited for, and none would be heard until that was learned.)
            self.fit.forget();
            self.learned.all_later_by(back);
            self.brief.all_later_by(back);
            self.usual.ns = self.usual.ns.saturating_add(back);
            self.lines += 1;
        }
        if changed || set {
            self.forget_lateness();
        }
        if other_way || set {
            self.begin_line_anew();
        }
        // (By what was allowed up to here: that is what the card's side goes by.)
        let mut allowed = self.allowed(now);
        let came = now - Ns::from(self.way_ns.unwrap_or(0));
        let by_time = taken.filter(|_| by_desk);
        // (When one came that was sent late says nothing of the line, once there is one.)
        if by_time.is_some() || !sent_late || self.fit.time_of(end as f64).is_none() {
            self.fit.note(end, by_time.unwrap_or(came));
        }
        if self.fit.restarts() != self.fits {
            // The desk lost sound, or the way here is another: what was late against the
            // old line says nothing of the new.
            self.fits = self.fit.restarts();
            self.forget_lateness();
            // (By the arrivals that is the network, whose unrest the delay in force covers.
            // By the desk's own times it is the desk's clock.)
            if by_desk {
                self.begin_line_anew();
                if !self.judge.placed_anew() {
                    // Its times lie where they can't be right now.
                    self.lay_by(false);
                    self.fit.note(end, now);
                }
            }
        }
        let whole = self.by_desk == Some(true) || self.way_ns.is_some();
        self.shared.network_whole.store(whole, Ordering::Relaxed);
        let late = self
            .fit
            .time_of(end as f64)
            .map_or(0, |due| (now - due).clamp(0, i128::from(i64::MAX)) as i64);
        // (Without the time it lay here because the program stood still.)
        let stood = self.shared.still.within(now - Ns::from(late), now);
        let on_its_way = (late - stood).max(0);
        // (What a network that was dead for a moment held up says nothing of when frames
        // usually come, either. Nor does what the desk was late with.)
        let of_the_way = if sent_late {
            self.counters.desk_late += u64::from(frame_begins);
            self.learned.sent_late(on_its_way, now)
        } else {
            let learns = self.learned.came(on_its_way, now);
            if learns {
                self.usual.note(on_its_way, self.settings.usual_step_ns);
            }
            learns
        };
        self.waits += u64::from(self.brief.let_go(now));
        if of_the_way && in_order {
            let learned = self.learned.own_need(now);
            let length = length_ns(samples as i64, crate::RATE);
            if self.brief.note(on_its_way, learned, length, now) {
                // (By more than the card's side goes by until its next call.)
                self.rises += 1;
                allowed = self.allowed(now);
            }
        }
        self.shared.dead.tell(self.learned.dead_moments());
        self.waits += u64::from(self.learned.start_over());
        // Whether a cover that stands for it can still give way.
        let in_time = late.saturating_add(self.settings.decode_ns) <= allowed;
        if frame_begins && self.settled < i64::MAX / 2 {
            self.settled += samples as i64;
        }

        let most = self.cover_most();
        let mut too_late = false;
        for e in &a.entries {
            let Some(c) = self.channels.iter_mut().find(|c| c.id == e.id) else {
                continue;
            };
            if c.next.is_some_and(|next| first < next) {
                // Covered already.
                if in_time && c.give_way(first, &e.data, samples) {
                    self.covered.take_back(first);
                    continue;
                }
                if !(in_time && c.go_back(first)) {
                    too_late = true;
                    continue;
                }
            }
            // The frames before it that never came.
            while c.made_up < most && c.next.is_some_and(|n| n + samples as i64 <= first) {
                self.covered.note(c.next);
                c.cover(samples);
            }
            c.next = Some(first);
            c.covers = None;
            match c.decoder.frame(Some(&e.data), samples) {
                Some(pcm) => {
                    // (Never past its own frame, whatever the packet holds.)
                    let pcm = &pcm[..pcm.len().min(samples)];
                    c.writer.write(first - D::LOOK_AHEAD as i64, pcm);
                    c.next = Some(first + samples as i64);
                }
                None => {
                    self.covered.note(c.next);
                    c.cover(samples);
                }
            }
            c.made_up = 0;
        }
        self.counters.late += u64::from(too_late);
        self.tell(now);
    }

    /// The number of the first sample of `a`'s frame, `seq` its own number; what the frames
    /// before it lost is counted.
    fn place(
        &mut self,
        a: &Audio,
        seq: u64,
        samples: usize,
        frame_begins: bool,
        now: Ns,
    ) -> SampleNo {
        let Some(n) = self.newest else {
            let first = self.end;
            self.newest = Some(Newest {
                seq,
                first,
                samples,
                time: a.time,
                flags: a.flags,
                parts: a.parts,
            });
            return first;
        };
        if seq == n.seq {
            return n.first;
        }
        if seq < n.seq {
            // Not lost after all, only behind a later one.
            if frame_begins {
                self.counters.lost = self.counters.lost.saturating_sub(1);
            }
            return n.first - (n.seq - seq) as i64 * n.samples as i64;
        }
        let skipped = seq - n.seq - 1;
        let mut first = n.first + n.samples as i64 + skipped as i64 * samples as i64;
        // Time that passed at the desk beyond the count: it sent nothing for a while (no
        // phone listened) or lost sound. (Only on one and the same clock.)
        if a.flags & TIME_SITE == n.flags & TIME_SITE {
            let passed = i128::from(a.time) - i128::from(n.time);
            let beyond = passed - i128::from(length_ns(first - n.first, crate::RATE));
            if beyond > i128::from(self.settings.desk_gap_ns)
                && beyond < HOUR
                && self.passed_here(first + samples as i64, beyond, now)
            {
                // (To the nearest sample.)
                let second = 1_000_000_000;
                first += ((beyond * i128::from(crate::RATE) + second / 2) / second) as i64;
            }
        }
        // The frame before: the share of its packets that never came. Those between: all.
        let seen = self.seen[(n.seq % SEEN) as usize];
        if seen.0 == n.seq {
            let parts = u32::from(n.parts.clamp(1, 64));
            let came = seen.1.count_ones().min(parts);
            self.note_loss(1.0 - came as f32 / parts as f32);
        }
        for _ in 0..skipped {
            self.note_loss(1.0);
        }
        self.counters.lost += skipped;
        self.newest = Some(Newest {
            seq,
            first,
            samples,
            time: a.time,
            flags: a.flags,
            parts: a.parts,
        });
        first
    }

    /// Whether the time `beyond` the count, ns, passed here too before the frame that ends
    /// with the number `end` by the count came at `now`: it is that much later than it would
    /// be. Else only the desk's clock went on, and its sound didn't stop.
    fn passed_here(&self, end: SampleNo, beyond: i128, now: Ns) -> bool {
        let Some(due) = self.fit.time_of(end as f64) else {
            return true;
        };
        // (By the desk's times a frame always comes after its place, by the way here.)
        let usual = match self.by_desk {
            Some(true) => self.judge.least_ns().unwrap_or(0),
            _ => self.way_ns.unwrap_or(0),
        };
        now - due - i128::from(usual) >= beyond / 2
    }

    /// The most samples the codec makes up in a row.
    fn cover_most(&self) -> usize {
        samples_up(self.settings.codec_conceal_ns.max(0), crate::RATE) as usize
    }

    fn settling(&self) -> bool {
        self.settled < samples_up(self.settings.settle_ns.max(0), crate::RATE)
    }

    /// How long after its earliest arrival a frame's time comes, ns: when the mix needs it.
    fn allowed(&mut self, now: Ns) -> i64 {
        // (The card's side stores the line's number last. Until it has played by this line,
        // what it plays by is about to be this.)
        let same_line = self.shared.in_force_of.load(Ordering::Acquire) == self.lines + self.rises;
        match self.shared.in_force_ns.load(Ordering::Relaxed) {
            ns if ns > 0 && same_line => ns,
            _ => {
                let needs = self.needs(now);
                needs.part(Part::Network) + needs.part(Part::Safety)
            }
        }
    }

    /// How long after its earliest arrival a frame that is not here is covered, ns: ahead of
    /// its time, but not while frames usually still come.
    fn cover_after(&mut self, now: Ns) -> i64 {
        let s = self.settings;
        let allowed = self.allowed(now);
        let safety_ns = self.needs(now).part(Part::Safety);
        let usual = self.usual.ns.min(allowed - safety_ns) + s.decode_ns;
        (allowed - s.cover_ahead_ns.max(0)).max(usual).min(allowed)
    }

    /// Covers the frames whose time is near at `now` and that are not here. Gives how long
    /// until the next look is due, ns.
    pub fn overdue(&mut self, now: Ns) -> i64 {
        let Some(n) = self.newest.filter(|_| !self.settling()) else {
            return LOOK_NS;
        };
        let after = i128::from(self.cover_after(now));
        let most = self.cover_most();
        let mut wait = LOOK_NS;
        for c in &mut self.channels {
            while c.made_up < most
                && let Some(next) = c.next
                && let Some(due) = self.fit.time_of((next + n.samples as i64) as f64)
            {
                let left = due + after - now;
                if left > 0 {
                    wait = wait.min(left.min(i128::from(LOOK_NS)) as i64);
                    break;
                }
                self.covered.note(c.next);
                c.cover(n.samples);
            }
        }
        wait
    }

    /// The line and the needs, for the card's side.
    fn tell(&mut self, now: Ns) {
        if self.newest.is_none() || self.settling() {
            return;
        }
        let Some(count) = self.fit.frame_at(now) else {
            return;
        };
        let needs = self.needs(now);
        let network = needs.part(Part::Network);
        self.shared.net_ns.store(network, Ordering::Relaxed);
        let learned = self.learned.own_need(now);
        self.shared.net_learned_ns.store(learned, Ordering::Relaxed);
        let brief = self.brief.ns();
        self.shared.brief_ns.store(brief, Ordering::Relaxed);
        let whole = count.floor();
        let told = Told {
            line: Some(Line {
                at: now,
                place: Position::new(whole as i64, count - whole),
                ppm: self.fit.ppm(),
            }),
            needs,
            anew: self.anew,
            lines: self.lines + self.rises,
            waits: self.waits,
        };
        *self.shared.told.lock_ok() = told;
    }

    /// The share of packets lost lately (0 to 1), and the counts so far. Which cover was
    /// heard is in them: `concealed` counts the frames the codec covered, `underruns` how
    /// often the engine's own had to.
    fn figures(&self) -> (f32, Counters) {
        let mut counters = self.counters;
        counters.concealed = self.covered.frames;
        counters.underruns = self.shared.holes.load(Ordering::Relaxed);
        counters.skips = self.shared.jumps.load(Ordering::Relaxed);
        (self.loss, counters)
    }
}

/// From how many of its places, half a second apart, a line is laid that goes on from another.
const LINE_POINTS: i64 = 8;

/// The desk's times are close to the line that went on without them up to this far, ns.
const SAME_LINE_NS: i64 = 20_000_000;

/// An hour in ns: a time further on than this is not a pause.
const HOUR: i128 = 3_600_000_000_000;

/// The personal mix: the channels' rings into two.
struct Mixer {
    slots: Vec<Slot>,
    /// The mix before, while what is no longer in it glides to silence: then handed back.
    /// A voice it still has is one that leaves. Until then no other mix is taken.
    before: Option<Vec<Slot>>,
    left: Writer,
    right: Writer,
    /// The number of the next sample to mix. `None`: begins where it is asked to.
    next: Option<SampleNo>,
    /// Whether sound was missing at the end of the last piece.
    missing: bool,
    holes: u64,
    gaps: Vec<Range<usize>>,
    one: [f32; PIECE],
    l: [f32; PIECE],
    r: [f32; PIECE],
}

impl Mixer {
    /// Takes the mix offered, if one is. Nothing is made or freed.
    fn take(&mut self, shared: &Shared) {
        if let Some(before) = &self.before {
            let gone = |s: &Slot| s.voice.as_ref().is_none_or(|v| v.left == 0);
            if !before.iter().all(gone) {
                return;
            }
            // (Being offered one this moment, or what was handed back last still lies
            // there: at the next call.)
            match shared.hand.try_lock_ok() {
                Some(mut hand) if hand.spent.is_none() => hand.spent = self.before.take(),
                _ => return,
            }
        }
        if !shared.waiting.swap(false, Ordering::Acquire) {
            return;
        }
        let Some(mut hand) = shared.hand.try_lock_ok() else {
            // Being put there this moment: taken at the next call.
            shared.waiting.store(true, Ordering::Release);
            return;
        };
        let Some(mut new) = hand.next.take() else {
            return;
        };
        for s in &mut new {
            if s.voice.is_none() {
                s.voice = self
                    .slots
                    .iter_mut()
                    .find(|o| o.id == s.id)
                    .and_then(|o| o.voice.take());
            }
            if let Some(v) = &mut s.voice {
                v.aim(s.gains);
            }
        }
        let mut before = std::mem::replace(&mut self.slots, new);
        for v in before.iter_mut().filter_map(|s| s.voice.as_mut()) {
            v.aim((0.0, 0.0));
        }
        self.before = Some(before);
    }

    /// What was leaving the mix is not heard again.
    fn let_go(&mut self) {
        let leaves = self.before.iter_mut().flatten();
        for v in leaves.filter_map(|s| s.voice.as_mut()) {
            v.left = 0;
        }
    }

    /// Mixes what is not mixed yet of the numbers up to `to`; from `from` on where it
    /// begins anew.
    fn mix(&mut self, from: SampleNo, to: SampleNo) {
        let mut at = match self.next {
            Some(next) => next,
            None => {
                for v in self.slots.iter_mut().filter_map(|s| s.voice.as_mut()) {
                    v.conceal.cut();
                }
                self.let_go();
                from
            }
        };
        while at < to {
            let n = ((to - at) as usize).min(PIECE);
            self.piece(at, n);
            at += n as i64;
        }
        self.next = Some(at);
    }

    fn piece(&mut self, at: SampleNo, n: usize) {
        self.l[..n].fill(0.0);
        self.r[..n].fill(0.0);
        let mut missing = false;
        let stays = self.slots.iter_mut().map(|s| (s, false));
        let leaves = self.before.iter_mut().flatten().map(|s| (s, true));
        for (s, leaves) in stays.chain(leaves) {
            let Some(v) = &mut s.voice else { continue };
            if leaves && v.left == 0 {
                continue;
            }
            let one = &mut self.one[..n];
            let found = v.reader.read_gaps(at, one, &mut self.gaps);
            v.heard |= found.missing < n;
            // (What lies before its first sound of all was never to come, also where the mix
            // goes back there, to a longer delay. And nothing arrives any more for one that
            // leaves.)
            let begins = v.reader.first().unwrap_or(SampleNo::MAX);
            let hole = (self.gaps.iter()).any(|gap| at + gap.end as i64 > begins);
            missing |= v.heard && hole && !leaves;
            v.conceal.process(one, &self.gaps);
            for ((x, l), r) in one.iter().zip(&mut self.l[..n]).zip(&mut self.r[..n]) {
                if v.left > 0 {
                    v.left -= 1;
                    v.now.0 += v.step.0;
                    v.now.1 += v.step.1;
                } else if leaves {
                    break;
                }
                *l += x * v.now.0;
                *r += x * v.now.1;
            }
        }
        self.holes += u64::from(missing && !self.missing);
        self.missing = missing;
        self.left.write(at, &self.l[..n]);
        self.right.write(at, &self.r[..n]);
    }
}

/// The card's side: the mix made as its time comes, and played.
pub(crate) struct Out {
    settings: TimedSettings,
    shared: Arc<Shared>,
    told: Told,
    mixer: Mixer,
    card_rate: u32,
    player: Player,
    fit: Fit,
    held: Held,
    /// [`Told::anew`] and [`Told::waits`] as last played by.
    anew: u64,
    waits: u64,
    /// What the card's side of the delay asked for at most lately: all but the flow's needs.
    /// It stays when the delay held for the network is let go of: begun anew from what one
    /// call wants, the delay would be short until the next call that asks for more.
    card: Held,
    /// The card's count of the next frame.
    frames: i64,
    /// Whether the fit has let go of the card's first second.
    begun: bool,
    /// How often the fit had moved its line at once, and found it too late, as last seen here.
    steps: u64,
    sooner: u64,
    /// Where the playing end goes on reading. `None`: it begins anew.
    place: Option<SampleNo>,
    rows: [Box<[f32]>; 2],
    /// What holds the sound under full scale: it goes straight into the ear.
    last: Last,
    /// The mix as played, left and right: peak and mean square ([`super::Meters::output`]).
    pub level: [(f32, f32); 2],
}

impl Out {
    /// For a card at 48 kHz.
    fn new(settings: TimedSettings, shared: Arc<Shared>) -> Option<Self> {
        let (left, l) = ring(settings.ring());
        let (right, r) = ring(settings.ring());
        Some(Out {
            settings,
            shared,
            told: Told::default(),
            mixer: Mixer {
                slots: Vec::new(),
                before: None,
                left,
                right,
                next: None,
                missing: false,
                holes: 0,
                gaps: Vec::with_capacity(PIECE / 2 + 2),
                one: [0.0; PIECE],
                l: [0.0; PIECE],
                r: [0.0; PIECE],
            },
            card_rate: crate::RATE,
            player: Self::player(&settings, crate::RATE, vec![l, r])?,
            fit: Fit::new(crate::RATE, settings.fit),
            held: Held::new(settings.hold),
            anew: 0,
            waits: 0,
            card: Held::new(settings.hold),
            frames: 0,
            begun: false,
            steps: 0,
            sooner: 0,
            place: None,
            rows: [vec![0.0; MOST].into(), vec![0.0; MOST].into()],
            last: Last::new(crate::RATE, 2, settings.last),
            level: [(0.0, 0.0); 2],
        })
    }

    fn player(settings: &TimedSettings, card_rate: u32, rows: Vec<Reader>) -> Option<Player> {
        Player::new(Edge::Foreign, crate::RATE, card_rate, rows, settings.play)
    }

    /// The card's rate.
    pub fn rate(&self) -> u32 {
        self.card_rate
    }

    /// Plays on a card of `card_rate` frames a second from now on. Takes memory: before the
    /// card starts. `false`: a rate it cannot play at; as before then.
    pub fn prepare(&mut self, card_rate: u32) -> bool {
        let rows = vec![self.mixer.left.reader(), self.mixer.right.reader()];
        let Some(player) = Self::player(&self.settings, card_rate, rows) else {
            return false;
        };
        self.player = player;
        self.card_rate = card_rate;
        self.fit = Fit::new(card_rate, self.settings.fit);
        self.last = Last::new(card_rate, 2, self.settings.last);
        self.held = Held::new(self.settings.hold);
        self.card = Held::new(self.settings.hold);
        self.frames = 0;
        self.begun = false;
        self.steps = 0;
        self.place = None;
        true
    }

    /// `card` frames of the card as samples of the mix, rounded up.
    fn covers(&self, card: usize) -> i64 {
        (card as u64 * u64::from(crate::RATE)).div_ceil(u64::from(self.card_rate.max(1))) as i64
    }

    /// Fills one call of the card: `out` is stereo, interleaved. Its first frame is heard
    /// `latency_ns` after `now`, as the card says.
    pub fn block(&mut self, out: &mut [f32], now: Ns, latency_ns: i64) {
        let len = out.len() / 2;
        if len == 0 {
            out.fill(0.0);
            return;
        }
        if let Some(told) = self.shared.told.try_lock_ok() {
            self.told = *told;
        }
        self.mixer.take(&self.shared);

        // The card's clock.
        let call = now + i128::from(latency_ns.max(0));
        let holds_ns = length_ns(len as i64, self.card_rate) + latency_ns.max(0);
        self.shared.still.called(now, holds_ns);
        if self.shared.fault.swap(false, Ordering::Relaxed) {
            self.fit.lost_frames();
        }
        if let Some(t) = self.fit.time_of(self.frames as f64)
            && (call - t).abs() > i128::from(self.settings.card_gap_ns)
        {
            self.fit.reset();
            self.frames = 0;
            self.begun = false;
        }
        if !self.begun && self.frames >= i64::from(self.card_rate) {
            // A card's first second is not like the rest: the fit lets go of it, and so
            // does the delay in force.
            self.begun = true;
            self.fit.forget();
            self.held.let_go();
            self.card.let_go();
        }
        self.fit.note(self.frames, call);
        let sooner = self.fit.sooner();
        if std::mem::replace(&mut self.sooner, sooner) != sooner {
            // (This machine's clock was set back, and the card seemed to hold its sound for
            // longer than it does until this was found: that is not held.)
            self.held.begin_anew();
            self.card.begin_anew();
        }
        let heard_at = self.fit.time_of(self.frames as f64).unwrap_or(call);

        // (The card's first calls only tell the time.)
        let warm = i64::from(self.card_rate / 20);
        match self.told.line.filter(|_| self.frames >= warm) {
            Some(line) => self.play(out, now, heard_at, line),
            None => {
                out.fill(0.0);
                self.shared.in_force_ns.store(0, Ordering::Relaxed);
                // (What the last stage still holds is let go of, not heard at the start of
                // the next flow.)
                let n = len.min(MOST);
                let [l, r] = &mut self.rows;
                l[..n].fill(0.0);
                r[..n].fill(0.0);
                self.last.process(&mut [&mut l[..n], &mut r[..n]]);
                self.frames += len as i64;
                self.place = None;
                self.mixer.let_go();
            }
        }
        let fall = crate::levels::meter_fall(
            len as f32 / self.card_rate.max(1) as f32,
            super::mixing::OUTPUT_METER_S,
        );
        for (side, (peak, ms)) in self.level.iter_mut().enumerate() {
            let samples = out.iter().skip(side).step_by(2).copied();
            crate::levels::measure(peak, ms, samples, fall);
        }
    }

    /// [`Out::block`] while there is a flow: `heard_at` is when the first frame is heard.
    fn play(&mut self, out: &mut [f32], now: Ns, heard_at: Ns, line: Line) {
        let len = out.len() / 2;
        if std::mem::replace(&mut self.waits, self.told.waits) != self.told.waits {
            self.held.not_needed();
        }
        if self.told.anew != self.anew {
            // Another line: from its own delay, not from the one held for the old.
            self.anew = self.told.anew;
            self.held.begin_anew();
            self.player.begin_anew();
            self.place = None;
        }
        // How far the converter's steering may take it in one call.
        let steer = len as i64 / 256;
        let room = ROOM + steer;
        let latency = (heard_at - now).clamp(0, i128::from(i64::MAX)) as i64;
        let stated = self
            .told
            .needs
            .with(Part::Converter, self.player.look_ahead_ns())
            .with(Part::Processing, length_ns(room, crate::RATE))
            .with(Part::Block, length_ns(len as i64, self.card_rate))
            .with(Part::Output, latency);
        let flow = self.told.needs.total_ns();
        let card = self.card.follow(stated.total_ns() - flow, now);
        let delay = self.held.follow(flow + card, now);
        self.player.set_drift(self.fit.ppm() - line.ppm);

        // The mix is made as late as it can be: up to what this call reads. The playing end
        // goes on where it was, unless it is so far off that it moves at once; then the mix
        // is made anew from there, with what has arrived since.
        let wanted = line.place_at(heard_at).whole() - samples_up(delay, crate::RATE);
        let most_back = samples_up(self.settings.play.jump_ns.max(0), crate::RATE);
        let steps = self.fit.steps();
        if self.held.leaves(self.player.delay_ns(), delay, now) {
            // What was waited turned out not to be needed. (All of it came long ago: the mix
            // goes on through what is left out, so there is sound to fade from.)
            self.player.at_once();
        }
        let most_on = if std::mem::replace(&mut self.steps, steps) != steps {
            // The card's frames are heard at another time than was thought, all at once: the
            // sound goes back to its delay at once too, or the next loss would come on top.
            self.player.at_once();
            let play = &self.settings.play;
            let most = play.most_ease_ns.min(play.jump_ns).max(0);
            // (Where it is not sure that it moves, the mix goes on without a hole.)
            samples_up(most, crate::RATE) + 2 + steer
        } else {
            samples_up(self.settings.play.most_ease_ns.max(0), crate::RATE)
        };
        let from = match self.place {
            Some(p) if p - wanted <= most_back + 2 + steer && wanted - p <= most_on => p,
            _ => {
                self.mixer.next = None;
                wanted
            }
        };
        let ahead = samples_up(self.player.look_ahead_ns(), crate::RATE);
        let to = from.max(wanted) + self.covers(len) + ahead + room - ROUNDING;
        self.mixer.mix(from - 1, to);

        for part in out.chunks_mut(2 * MOST) {
            let n = part.len() / 2;
            let at = self
                .fit
                .time_of(self.frames as f64)
                .map_or(heard_at, |t| t.max(heard_at));
            let heard = line.place_at(at);
            let [l, r] = &mut self.rows;
            self.player
                .play(heard, delay, &mut [&mut l[..n], &mut r[..n]]);
            self.last.process(&mut [&mut l[..n], &mut r[..n]]);
            for ((frame, l), r) in part
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(l.iter())
                .zip(r.iter())
            {
                *frame = [*l, *r];
            }
            let began = heard.whole() + (heard.part() - self.player.delay_samples()).floor() as i64;
            self.place = Some(began + self.covers(n));
            self.frames += n as i64;
        }

        // What of the delay is left for the network and the safety: a new need is reached
        // slowly now and then, and an old one let go of slowly.
        let needs = self.told.needs;
        let rest = stated.total_ns() - needs.part(Part::Network) - needs.part(Part::Safety);
        let in_force = delay.min(self.player.delay_ns()) - rest;
        self.shared
            .in_force_ns
            .store(in_force.max(1), Ordering::Relaxed);
        self.shared
            .in_force_of
            .store(self.told.lines, Ordering::Release);

        // (The last stage holds the sound for its look-ahead, on top of what is played.)
        let last = self.last.delay_ns();
        let stated = stated.with(Part::Processing, last);
        let s = &*self.shared;
        s.played_ns
            .store(self.player.delay_ns() + last, Ordering::Relaxed);
        for (to, part) in s.parts.iter().zip(PARTS) {
            to.store(stated.part(part), Ordering::Relaxed);
        }
        s.holes.store(self.mixer.holes, Ordering::Relaxed);
        let stats = self.player.stats();
        s.jumps
            .store(stats.rises + stats.far_jumps, Ordering::Relaxed);
    }
}

/// Both sides, as a receiver has them.
pub(crate) struct Timed {
    pub input: Mutex<In<crate::codec::Decoder>>,
    /// Held by the card's thread while it plays; taken elsewhere only before a card starts.
    pub out: Mutex<Out>,
    shared: Arc<Shared>,
}

impl Timed {
    /// `None` if the playing end can't be made.
    pub fn new(settings: TimedSettings) -> Option<Timed> {
        let shared = Arc::new(Shared::default());
        Some(Timed {
            input: Mutex::new(In::new(settings, shared.clone())),
            out: Mutex::new(Out::new(settings, shared.clone())?),
            shared,
        })
    }

    /// The card told of a fault.
    pub fn card_fault(&self) {
        self.shared.fault.store(true, Ordering::Relaxed);
    }

    /// For the status: how the desk's clock is taken.
    pub fn desk_clock(&self) -> DeskClock {
        self.input.lock_ok().desk_clock()
    }

    /// For the status: the delays, the share lost lately, the counts.
    pub fn figures(&self) -> (Figures, f32, Counters) {
        let (loss, counters) = self.input.lock_ok().figures();
        (self.shared.figures(), loss, counters)
    }
}

#[cfg(test)]
#[path = "timed_tests.rs"]
mod tests;
