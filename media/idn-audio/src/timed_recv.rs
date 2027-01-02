//! A receiver's sound card on the sound engine: any number of sources, each played by its
//! numbers at a delay of its own, onto the card's channels its map names.
//!
//! The card has one clock, so it is fitted once, for all its sources, from the moment it
//! is opened: a source that begins later is played at its delay from its first sample.
//!
//! # The delay
//!
//! [`DelayMode`] says how it is chosen:
//!
//! - **Automatic**: what the path needs (its known parts, what its lateness has taught,
//!   the safety) and the machine's margin on top (`crate::card_margin`).
//! - **Lowest**: what the path needs.
//! - **Set by hand**: that figure exactly, from the first sample on. What the path needs
//!   is still worked out and told, but not followed: sound that comes too late is missing,
//!   is covered, and is counted.
//!
//! In the first two the site's floor for the receiver counts too: the sound waits for the
//! other receivers it is to be heard with.
//!
//! Of what the path needs, the wait for the network can be held under a ceiling or set to a
//! fixed figure ([`ReceiveSettings::net_wait`]). That is no part of a delay set by hand.
//!
//! # When something changes
//!
//! Another map, another way to choose the delay, a source that begins anew: each time a
//! new playing end (a voice) is made off the card's thread and handed over. It fades in
//! while the one before it fades out, over the same short time, so nothing steps. A source
//! that is no longer routed fades out in the same way.
//!
//! Where only the map or the source's channels are others (a route was added or removed, and
//! the transmitter sends that many channels from then on), the new voice goes on from the
//! one before it: what is heard on both is played on to the sample, at the same delay and
//! with the same counts, and only what comes or goes is faded. The rings are the channels'
//! own, by the transmitter's numbers.

use crate::channels::{Channels, Numbers};
use crate::kept_delays::KeptDelay;
use idn_common::sync::LockOk as _;
pub use idn_open_protocol::node::routing::{DelayMode, RoutePlayout};
use idn_sound::convert::Position;
use idn_sound::dead::DeadTold;
use idn_sound::delay::{Delay, Held, HoldSettings, LearnSettings, Learned, NetWait, PARTS, Part};
use idn_sound::ends::NetIn;
use idn_sound::fit::{Fit, FitSettings};
use idn_sound::moment::{Moment, Moments};
use idn_sound::needs::Needs;
use idn_sound::play::{Edge, PlaySettings, Player};
use idn_sound::ring::{Reader, ring};
use idn_sound::safety::Safety;
use idn_sound::still::Still;
use idn_sound::take::TakeSettings;
use idn_sound::time::{Account, Clock, Ns, Trip, length_ns};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A ring's length in samples: over five seconds at 48 kHz, longer than any delay that
/// may be set.
const RING: usize = 1 << 18;
/// The most voices at once, those fading out included.
const MOST_VOICES: usize = 256;
/// The longest block a card's call is expected to ask for, in frames. (A longer one is
/// played too; it takes memory once.)
const MOST_BLOCK: usize = 4_096;
/// The stretch the evenest calls of a card are looked for in, in nanoseconds (the last one
/// to two of them).
const CALLS_NS: Ns = 10_000_000_000;

/// The source a receiver's own tone comes from (`crate::identify`): it is heard beside what
/// is received, and is none of what the receiver needs for that.
pub(crate) const OWN_TONE: &str = "identify tone";

/// How a receiver plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiveSettings {
    /// On top of what a path needs in [`DelayMode::Auto`], in nanoseconds
    /// (`crate::card_margin`).
    pub margin_ns: i64,
    /// Allowed on top of what a path is known and found to need: a share of that, and
    /// at least a fixed room ([`crate::timed::usual_safety`]). With a delay set by hand that
    /// least alone, so what the path needs is told without the share.
    pub safety: Safety,
    /// How long a voice takes to fade out, in nanoseconds. (A new one fades in over the
    /// engine's own time, `ConcealSettings::fade_ms`: the same by default.)
    pub fade_ns: i64,
    /// A source that has sent nothing for this long is away, in nanoseconds: what is
    /// missing from then on is a source that stopped, not sound lost on the way.
    pub away_ns: i64,
    /// A delay set by hand that is found off by more than this (the card lost frames) is
    /// set right at once, with a cross-fade, in nanoseconds.
    pub set_off_ns: i64,
    /// How long the network is waited for, in the two modes that follow what the path
    /// needs: as learned, no longer than a ceiling, or a fixed time.
    pub net_wait: NetWait,
    /// A network that brings nothing for longer than this, in nanoseconds, and then all of it
    /// at once, was dead for a moment, and no delay is learned from it
    /// ([`LearnSettings::dead_ns`]); 0: all is learned.
    pub dead_ns: i64,
}

impl Default for ReceiveSettings {
    fn default() -> Self {
        Self {
            margin_ns: crate::card_margin::MarginSettings::default().first_ns,
            safety: crate::timed::usual_safety(),
            fade_ns: 2_500_000,
            away_ns: 200_000_000,
            set_off_ns: 1_000_000,
            net_wait: NetWait::Auto,
            dead_ns: LearnSettings::default().dead_ns,
        }
    }
}

/// A block that arrived for a receiver.
#[derive(Clone, Copy, Debug)]
pub struct Arrival<'a> {
    /// The transmitter.
    pub source: &'a str,
    /// The block's place on its clock's timeline.
    pub account: &'a Account,
    /// The round trip of the connection it came over (`AudioIn::trip`).
    pub trip: Option<Trip>,
    /// Its channels as they came.
    pub channels: &'a [Vec<f32>],
    /// Which of the transmitter's channels those are (from 0; `RoutedBlock::numbers`).
    /// `None`: all of them, in order.
    pub numbers: Option<&'a [u16]>,
    /// Which of them goes to which of the card's channels (both from 0).
    pub map: &'a [(usize, u16)],
    /// How the source's delay is chosen.
    pub mode: DelayMode,
}

/// One source of a receiver: what its receiving thread and the card's thread share.
struct Source {
    key: String,
    /// The receiving thread's own.
    rx: Mutex<Rx>,
    /// No longer received: its voice fades out.
    gone: AtomicBool,
    /// What its path up to the rings needs, part by part, the safety included.
    needs: Needs,
    /// `NetIn::waits_anew`: with another count what was held for the network is let go of.
    waits_anew: AtomicU64,
    /// What is allowed for the network, and what would be if nothing were set
    /// ([`ReceiveSettings::net_wait`]), in nanoseconds.
    net_ns: AtomicI64,
    net_learned_ns: AtomicI64,
    /// Its network's dead moments.
    dead: DeadTold,
    /// When its last block arrived, on the timeline.
    heard_ns: AtomicI64,
    blocks: AtomicU64,
    channels: AtomicU32,
    rate: AtomicU32,
    /// From here on the card's thread writes, for the state. The mode played: the ms set by
    /// hand, or one of the two below.
    mode: AtomicI64,
    /// The delay played, the delay needed (0: nothing has played yet) and the margin.
    played_ns: AtomicI64,
    needed_ns: AtomicI64,
    margin_ns: AtomicI64,
    /// The delay wanted at the last block, part by part, and the largest since the state
    /// was last read.
    parts: [AtomicI64; PARTS.len()],
    top_ns: AtomicI64,
    top_parts: [AtomicI64; PARTS.len()],
    found_ppm: AtomicU64,
    missing: AtomicU64,
    missing_ns: AtomicU64,
    concealed: AtomicU64,
    faded: AtomicU64,
    rises: AtomicU64,
    away: AtomicBool,
}

const MODE_AUTO: i64 = -1;
const MODE_LOWEST: i64 = -2;

/// The receiving side of a source.
#[derive(Default)]
struct Rx {
    net: Option<NetIn>,
    /// The rate the rings were made for and whose sound each holds, and a count of the
    /// paths begun: one for each time all rings were made or the source was taken anew.
    /// What was learned of one says nothing of the next. (Another channel is the same path.)
    rate: u32,
    numbers: Numbers,
    rings: u64,
    /// The source's `NetIn::taken_anew` as last seen.
    taken_anew: u64,
    /// What the newest voice was made for (`None`: a new one is due).
    playing: Option<(DelayMode, Vec<(usize, u16)>)>,
}

impl Source {
    fn new(key: &str) -> Self {
        let none = || std::array::from_fn(|_| AtomicI64::new(0));
        Self {
            key: key.to_owned(),
            rx: Mutex::default(),
            gone: AtomicBool::new(false),
            needs: Needs::default(),
            waits_anew: AtomicU64::new(0),
            net_ns: AtomicI64::new(0),
            net_learned_ns: AtomicI64::new(0),
            dead: DeadTold::default(),
            heard_ns: AtomicI64::new(0),
            blocks: AtomicU64::new(0),
            channels: AtomicU32::new(0),
            rate: AtomicU32::new(0),
            mode: AtomicI64::new(MODE_AUTO),
            played_ns: AtomicI64::new(0),
            needed_ns: AtomicI64::new(0),
            margin_ns: AtomicI64::new(0),
            parts: none(),
            top_ns: AtomicI64::new(0),
            top_parts: none(),
            found_ppm: AtomicU64::new(0),
            missing: AtomicU64::new(0),
            missing_ns: AtomicU64::new(0),
            concealed: AtomicU64::new(0),
            faded: AtomicU64::new(0),
            rises: AtomicU64::new(0),
            away: AtomicBool::new(false),
        }
    }

    fn mode(&self) -> DelayMode {
        match self.mode.load(Ordering::Relaxed) {
            MODE_AUTO => DelayMode::Auto,
            MODE_LOWEST => DelayMode::Lowest,
            ms => DelayMode::Set(ms.clamp(0, i64::from(u32::MAX)) as u32),
        }
    }

    /// The state for a status. `None` until something has played.
    fn playout(&self, card_errors: u64) -> Option<RoutePlayout> {
        let needed = self.needed_ns.load(Ordering::Relaxed);
        (needed > 0).then(|| RoutePlayout {
            mode: self.mode(),
            delay_ms: self.played_ns.load(Ordering::Relaxed).max(0) as f64 / 1e6,
            needs_ms: needed as f64 / 1e6,
            missing_samples: self.missing.load(Ordering::Relaxed),
            concealed: self.concealed.load(Ordering::Relaxed) + self.faded.load(Ordering::Relaxed),
            concealed_ms: self.missing_ns.load(Ordering::Relaxed) as f64 / 1e6,
            faded_out: self.faded.load(Ordering::Relaxed),
            rises: self.rises.load(Ordering::Relaxed),
            card_errors,
        })
    }
}

struct Inner {
    card_rate: u32,
    card_channels: usize,
    settings: ReceiveSettings,
    sources: Mutex<Vec<Arc<Source>>>,
    /// What is remembered of sources' paths, for those that appear from here on.
    kept: Mutex<Vec<KeptDelay>>,
    /// Voices made for the card's thread to take, and whether there are any.
    fresh: Mutex<Vec<Voice>>,
    waiting: AtomicBool,
    /// Voices the card's thread is done with: let go of where memory may be freed.
    grave: Mutex<Vec<Voice>>,
    /// The site's floor for this receiver, in nanoseconds; 0: none.
    floor_ns: AtomicI64,
    /// Faults the card told of.
    faults: AtomicU64,
    /// When the card's thread stood still: what arrived meanwhile was not late on its way.
    still: Arc<Still>,
    /// How late the card's calls came, in nanoseconds; less than 0: not known yet.
    late_ns: AtomicI64,
    card_ppm: AtomicU64,
    fits: AtomicU64,
}

/// A receiver's own side: arrivals go in here, from each source's thread, and its state is
/// read here. Another handle on the same receiver when cloned.
#[derive(Clone)]
pub struct Receiver(Arc<Inner>);

/// Both sides of a receiver on a card of `card_rate` frames a second and `card_channels`
/// channels: whoever has the card calls [`ReceiverOut::add_at`] for each of its blocks,
/// from its first on. With the time given to both sides, a receiver runs in pretend time.
pub fn ends(
    card_rate: u32,
    card_channels: u16,
    settings: ReceiveSettings,
) -> (Receiver, ReceiverOut) {
    crate::timed::name_machine_clock();
    let inner = Arc::new(Inner {
        card_rate: card_rate.max(1),
        card_channels: usize::from(card_channels.max(1)),
        settings,
        sources: Mutex::default(),
        kept: Mutex::default(),
        fresh: Mutex::default(),
        waiting: AtomicBool::new(false),
        grave: Mutex::new(Vec::with_capacity(MOST_VOICES)),
        floor_ns: AtomicI64::new(0),
        faults: AtomicU64::new(0),
        still: Arc::default(),
        late_ns: AtomicI64::new(-1),
        card_ppm: AtomicU64::new(0),
        fits: AtomicU64::new(0),
    });
    let out = ReceiverOut {
        fit: Fit::new(inner.card_rate, FitSettings::default()),
        moments: Moments::default(),
        frames: 0,
        begun: false,
        voices: Vec::with_capacity(MOST_VOICES),
        done: Vec::with_capacity(MOST_VOICES),
        calls: Calls::new(inner.card_rate),
        steps: 0,
        sooner: 0,
        inner: inner.clone(),
    };
    (Receiver(inner), out)
}

impl Receiver {
    /// A block has arrived. On its source's receiving thread, not on a sound card's: a
    /// source's first block and every change take memory. The blocks of one source come
    /// one at a time.
    pub fn arrived(&self, arrival: &Arrival<'_>) {
        let (now, clock) = crate::timed::now();
        self.arrived_at(arrival, now, clock);
    }

    /// [`Receiver::arrived`] at the time `now`, read from `clock`.
    pub fn arrived_at(&self, a: &Arrival<'_>, now: Ns, clock: Clock) {
        let inner = &*self.0;
        if a.channels.is_empty() {
            return;
        }
        // (What the card's thread let go of is freed here.)
        inner.grave.lock_ok().clear();
        let known = {
            let list = inner.sources.lock_ok();
            list.iter().find(|s| s.key == a.source).cloned()
        };
        let source = known.unwrap_or_else(|| {
            let new = Arc::new(Source::new(a.source));
            inner.sources.lock_ok().push(new.clone());
            new
        });
        source.blocks.fetch_add(1, Ordering::Relaxed);
        source
            .channels
            .store(a.channels.len() as u32, Ordering::Relaxed);
        source.rate.store(a.account.rate, Ordering::Relaxed);
        source.heard_ns.store(on_the_line(now), Ordering::Relaxed);
        let mut rx = source.rx.lock_ok();
        let rx = &mut *rx;
        let channels = Channels {
            rows: a.channels,
            numbers: a.numbers,
        };
        if rx.net.is_none() || rx.rate != a.account.rate {
            let writers = (0..a.channels.len()).map(|_| ring(RING).0).collect();
            let mut net = NetIn::new(
                a.account.rate,
                writers,
                LearnSettings {
                    dead_ns: inner.settings.dead_ns,
                    ..LearnSettings::default()
                },
                FitSettings::default(),
                TakeSettings::default(),
            );
            // It begins with what its path was found to need before, if it is known.
            let kept = {
                let list = inner.kept.lock_ok();
                list.iter()
                    .find(|k| k.source == a.source)
                    .map(KeptDelay::start)
            };
            if let Some(kept) = kept {
                net.remember(kept, now, clock);
            }
            net.excused_by(inner.still.clone());
            rx.net = Some(net);
            rx.rate = a.account.rate;
            rx.numbers = Numbers::of(channels);
            rx.rings += 1;
            rx.taken_anew = 0;
            rx.playing = None;
        }
        let Some(net) = &mut rx.net else {
            return;
        };
        if let Some(from) = rx.numbers.follow(channels) {
            // Others than before: those that stay go on in their rings.
            net.change_channels(&from);
            rx.playing = None;
        }
        // (A delay set by hand is all of it: what its path needs is told as it is.)
        let (wait, safety) = match a.mode {
            DelayMode::Auto | DelayMode::Lowest => (inner.settings.net_wait, inner.settings.safety),
            DelayMode::Set(_) => (NetWait::Auto, inner.settings.safety.alone()),
        };
        net.set_wait(wait, now);
        net.follow_trip(a.trip, now);
        net.arrived(a.account, a.channels, now, clock);
        let needs = safety.on(net.needs(now), wait);
        (source.net_ns).store(needs.part(Part::Network), Ordering::Relaxed);
        (source.net_learned_ns).store(net.own_need(now), Ordering::Relaxed);
        source.dead.tell(net.dead_moments());
        source.needs.tell(&needs, net.taken_anew());
        // (After the need: whoever sees the count finds the need that goes with it.)
        source.waits_anew.store(net.waits_anew(), Ordering::Release);
        if net.taken_anew() != rx.taken_anew {
            // Its numbers are taken another way from here on: its sound begins anew, at
            // what it needs now and not at the delay held for the old numbers.
            rx.taken_anew = net.taken_anew();
            rx.rings += 1;
            rx.playing = None;
        }
        let playing = rx
            .playing
            .as_ref()
            .is_some_and(|(mode, map)| *mode == a.mode && map.as_slice() == a.map);
        if playing || !net.wrote() {
            return;
        }
        if let Some(voice) = Voice::new(&source, net, rx.rings, a, inner) {
            inner.fresh.lock_ok().push(voice);
            inner.waiting.store(true, Ordering::Release);
        }
        rx.playing = Some((a.mode, a.map.to_vec()));
    }

    /// What is remembered of sources' paths from before: a source that appears from here
    /// on begins with what is known of it. Not on a card's thread.
    pub fn set_kept(&self, kept: Vec<KeptDelay>) {
        *self.0.kept.lock_ok() = kept;
    }

    /// What has been learned of the paths of the sources received, at `now_s` (seconds
    /// since 1970): to be kept for another run. Nothing of a source whose clock is not
    /// believed or of which too little was heard, and no delay set by hand. Not on a
    /// card's thread.
    pub fn learned(&self, now_s: u64) -> Vec<KeptDelay> {
        self.learned_at(now_s, crate::timed::now().0)
    }

    /// [`Receiver::learned`] at the time `now`.
    pub fn learned_at(&self, now_s: u64, now: Ns) -> Vec<KeptDelay> {
        let list = self.0.sources.lock_ok().clone();
        list.iter()
            .filter_map(|s| {
                let learned = s.rx.lock_ok().net.as_ref()?.learned()?;
                let silent_ns = on_the_line(now).saturating_sub(s.heard_ns.load(Ordering::Relaxed));
                Some(KeptDelay::new(&s.key, learned, silent_ns, now_s))
            })
            .collect()
    }

    /// How many channels the card plays.
    pub fn channels(&self) -> u16 {
        self.0.card_channels.min(usize::from(u16::MAX)) as u16
    }

    /// `source` is no longer received: what it plays fades out.
    pub fn gone(&self, source: &str) {
        let inner = &*self.0;
        inner.grave.lock_ok().clear();
        inner.sources.lock_ok().retain(|s| {
            let stays = s.key != source;
            if !stays {
                s.gone.store(true, Ordering::Release);
            }
            stays
        });
    }

    /// The site's floor for this receiver, in ms (`None`: none): sound whose delay is not
    /// set by hand is heard no sooner than that after it was taken.
    pub fn follow_floor(&self, ms: Option<u32>) {
        self.0
            .floor_ns
            .store(i64::from(ms.unwrap_or(0)) * 1_000_000, Ordering::Relaxed);
    }

    /// The largest delay a source of this receiver is to have by itself, in ms, without
    /// the site's floor. `None` while none plays whose delay is not set by hand.
    pub fn need_ms(&self) -> Option<f64> {
        let list = self.0.sources.lock_ok();
        list.iter()
            .filter(|s| s.key != OWN_TONE)
            .filter(|s| s.mode().set_ms().is_none() && !s.away.load(Ordering::Relaxed))
            .map(|s| (s.needed_ns.load(Ordering::Relaxed), s))
            .filter(|(needed, _)| *needed > 0)
            .map(|(needed, s)| needed + s.margin_ns.load(Ordering::Relaxed))
            .max()
            .map(|ns| ns as f64 / 1e6)
    }

    /// How `source` is played and what went wrong. `None` until it has played.
    pub fn playout(&self, source: &str) -> Option<RoutePlayout> {
        let errors = self.0.faults.load(Ordering::Relaxed);
        let list = self.0.sources.lock_ok();
        list.iter()
            .find(|s| s.key == source)
            .and_then(|s| s.playout(errors))
    }

    /// How late the card's calls came: the lateness that two seconds apart reached, in
    /// nanoseconds (`crate::card_margin`). `None` until the card has run for a while.
    pub fn calls_late_ns(&self) -> Option<i64> {
        Some(self.0.late_ns.load(Ordering::Relaxed)).filter(|ns| *ns >= 0)
    }

    /// Each source that has played, with a line for the status. (The largest delay wanted
    /// is looked for anew after each call.)
    pub fn lines(&self) -> Vec<(String, String)> {
        let inner = &*self.0;
        inner.grave.lock_ok().clear();
        let list = inner.sources.lock_ok().clone();
        let errors = inner.faults.load(Ordering::Relaxed);
        list.iter()
            .filter_map(|s| Some((s.key.clone(), inner.line(s, &s.playout(errors)?))))
            .collect()
    }
}

impl Inner {
    fn line(&self, s: &Source, p: &RoutePlayout) -> String {
        let parts = |from: &[AtomicI64]| {
            PARTS
                .iter()
                .zip(from)
                .map(|(part, ns)| (part.name(), ns.load(Ordering::Relaxed)))
                .filter(|(_, ns)| *ns != 0)
                .map(|(name, ns)| format!("{name} {:.2}", ns as f64 / 1e6))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let wanted: i64 = s.parts.iter().map(|ns| ns.load(Ordering::Relaxed)).sum();
        let mode = match p.mode {
            DelayMode::Auto => format!(
                "automatic, {:.2} ms on top",
                s.margin_ns.load(Ordering::Relaxed) as f64 / 1e6
            ),
            DelayMode::Lowest => "the lowest".to_owned(),
            DelayMode::Set(ms) if p.too_short() => format!("set to {ms} ms, TOO SHORT"),
            DelayMode::Set(ms) => format!("set to {ms} ms"),
        };
        let wait = match (p.mode, self.settings.net_wait) {
            (DelayMode::Set(_), _) | (_, NetWait::Auto) => "",
            (_, NetWait::Ceiling(_)) => " (at most as set)",
            (_, NetWait::Fixed(_)) => " (fixed)",
        };
        let top_ns = s.top_ns.swap(0, Ordering::Relaxed);
        let dead = s.dead.now();
        format!(
            "sound engine: {} blocks in ({} ch {} Hz), delay {:.2} ms (wanted {:.2}: {}; most since the last \
             look {:.2}: {}), card {:+.1} ppm ({:+.1} found, fitted {} times), missing {} samples, rises {}; \
             delay {mode}, the path needs {:.2} ms, {} gaps covered ({:.1} ms, {} to silence), \
             the network is waited for {:.2} ms{wait} and asks for {:.2}, dead moments {} (the longest {:.0} ms){}",
            s.blocks.load(Ordering::Relaxed),
            s.channels.load(Ordering::Relaxed),
            s.rate.load(Ordering::Relaxed),
            p.delay_ms,
            wanted as f64 / 1e6,
            parts(&s.parts),
            top_ns as f64 / 1e6,
            parts(&s.top_parts),
            f64::from_bits(self.card_ppm.load(Ordering::Relaxed)),
            f64::from_bits(s.found_ppm.load(Ordering::Relaxed)),
            self.fits.load(Ordering::Relaxed) + 1,
            p.missing_samples,
            p.rises,
            p.needs_ms,
            p.concealed,
            p.concealed_ms,
            p.faded_out,
            s.net_ns.load(Ordering::Relaxed) as f64 / 1e6,
            s.net_learned_ns.load(Ordering::Relaxed) as f64 / 1e6,
            dead.count,
            dead.longest_ms(),
            if s.away.load(Ordering::Relaxed) {
                ", nothing arrives now"
            } else {
                ""
            },
        )
    }
}

/// A time on the timeline as an atomic holds it.
fn on_the_line(now: Ns) -> i64 {
    now.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// The counts of a player as last seen.
#[derive(Clone, Copy, Default)]
struct Seen {
    missing: u64,
    concealed: u64,
    faded: u64,
    rises: u64,
}

impl Seen {
    /// Of the channel that was worst off.
    fn of(player: &Player) -> Self {
        let mut seen = Self {
            rises: player.stats().rises,
            ..Self::default()
        };
        for m in (0..player.channels()).filter_map(|c| player.missing(c)) {
            seen.missing = seen.missing.max(m.missing_samples);
            seen.concealed = seen.concealed.max(m.concealed);
            seen.faded = seen.faded.max(m.faded_out);
        }
        seen
    }
}

/// A row of a voice on its way to one of the card's channels.
#[derive(Clone, Copy)]
struct Way {
    row: usize,
    to: usize,
    /// How many frames of its fade in are done; [`RISEN`]: all, or it needs none.
    risen: usize,
}

/// [`Way::risen`] of one that is at its full height.
const RISEN: usize = usize::MAX;

/// One playing end of a source.
struct Voice {
    source: Arc<Source>,
    player: Player,
    rate: u32,
    /// Which of the source's paths it plays ([`Rx::rings`]): voices of the same share
    /// what was learned.
    rings: u64,
    /// The rows the player fills, and which goes to which of the card's channels.
    rows: Vec<Vec<f32>>,
    map: Vec<Way>,
    mode: DelayMode,
    margin_ns: i64,
    /// What the path needs, as in force, and [`Source::waits_anew`] as last seen.
    held: Held,
    waits_anew: u64,
    /// Whether a whole block has been there yet: the delay it holds is one that works.
    began: bool,
    seen: Seen,
    /// The frames faded out so far; `None`: it plays.
    leaving: Option<usize>,
}

/// One call of the card, as its voices need it.
#[derive(Clone, Copy)]
struct Call {
    now: Ns,
    /// When the block's first frame is heard, and how long after the call that is.
    heard: Ns,
    output_ns: i64,
    frames: usize,
    /// The card's channels, and its frames a second.
    channels: usize,
    rate: u32,
    ppm: f64,
    floor_ns: i64,
    /// A fade's length in frames.
    fade: usize,
    away_ns: i64,
}

impl Voice {
    /// A new playing end on the rings of `net`. `None` when nothing of it goes to a channel
    /// the card has, or the rates are too far apart to convert.
    fn new(
        source: &Arc<Source>,
        net: &NetIn,
        rings: u64,
        a: &Arrival<'_>,
        inner: &Inner,
    ) -> Option<Self> {
        let map: Vec<(usize, usize)> = a
            .map
            .iter()
            .map(|&(from, to)| (from, usize::from(to)))
            .filter(|&(from, to)| from < a.channels.len() && to < inner.card_channels)
            .collect();
        let mut played: Vec<usize> = map.iter().map(|m| m.0).collect();
        played.sort_unstable();
        played.dedup();
        let readers: Vec<Reader> = played.iter().filter_map(|&c| net.reader(c)).collect();
        if readers.len() != played.len() {
            return None;
        }
        let mut play = PlaySettings::default();
        if a.mode.set_ms().is_some() {
            // Never moved to slowly: it is where it was set, or it is put there.
            play.jump_ns = inner.settings.set_off_ns;
            play.most_ease_ns = inner.settings.set_off_ns;
        }
        let player = Player::new(
            Edge::Foreign,
            a.account.rate,
            inner.card_rate,
            readers,
            play,
        )?;
        Some(Self {
            source: source.clone(),
            player,
            rate: a.account.rate,
            rings,
            rows: played
                .iter()
                .map(|_| Vec::with_capacity(MOST_BLOCK))
                .collect(),
            map: map
                .iter()
                .filter_map(|&(from, to)| {
                    // (Its first sound is faded in by the player.)
                    Some(Way {
                        row: played.binary_search(&from).ok()?,
                        to,
                        risen: RISEN,
                    })
                })
                .collect(),
            mode: a.mode,
            margin_ns: match a.mode {
                DelayMode::Auto => inner.settings.margin_ns.max(0),
                DelayMode::Lowest | DelayMode::Set(_) => 0,
            },
            held: Held::new(HoldSettings::default()),
            waits_anew: source.waits_anew.load(Ordering::Acquire),
            began: false,
            seen: Seen::default(),
            leaving: None,
        })
    }

    /// Goes on from `old`, a voice on the same rings that played until now: what both have
    /// is played on as if nothing had happened, and `old` is left with what only it has, to
    /// fade out. `false`: it can't, and nothing has changed.
    fn go_on_from(&mut self, old: &mut Voice) -> bool {
        if self.mode != old.mode || !self.player.go_on_from(&old.player) {
            return false;
        }
        self.held = old.held.clone();
        self.waits_anew = old.waits_anew;
        self.began = old.began;
        // (What was counted so far has been told.)
        self.seen = Seen::of(&self.player);
        let (player, its) = (&self.player, &old.player);
        let same = |way: &Way, was: &Way| way.to == was.to && player.shares(way.row, its, was.row);
        for way in &mut self.map {
            let was = old.map.iter().find(|was| same(way, was));
            way.risen = was.map_or(0, |was| was.risen);
        }
        let map = &self.map;
        // (What was never heard need not fade out.)
        old.map
            .retain(|was| was.risen > 0 && !map.iter().any(|way| same(way, was)));
        true
    }

    /// The sound begins anew: another timeline.
    fn begin_anew(&mut self) {
        self.player.begin_anew();
        self.held.begin_anew();
        self.began = false;
    }

    /// Adds its sound to the card's block. True once it has faded out.
    fn add(&mut self, mix: &mut [f32], call: &Call) -> bool {
        for row in &mut self.rows {
            row.resize(call.frames, 0.0);
        }
        let s = &*self.source;
        // (Before the need is read: that was told first.)
        let waits = s.waits_anew.load(Ordering::Acquire);
        if std::mem::replace(&mut self.waits_anew, waits) != waits {
            // (The sound goes on, and goes to its new place at once.)
            self.held.not_needed();
        }
        let own = s
            .needs
            .now()
            .with(Part::Converter, self.player.look_ahead_ns())
            .with(Part::Block, length_ns(call.frames as i64, call.rate))
            .with(Part::Output, call.output_ns);
        if self.player.paused() {
            // (Nothing of it is heard: what was held is let go of.)
            self.held.begin_anew();
        }
        let needed = self.held.follow(own.total_ns(), call.now);
        let (delay, wanted) = match self.mode {
            DelayMode::Set(ms) => (i64::from(ms) * 1_000_000, own),
            DelayMode::Auto | DelayMode::Lowest => {
                let by_itself = needed + self.margin_ns;
                let waits = (call.floor_ns - by_itself).max(0);
                let wanted = own
                    .with(Part::Safety, self.margin_ns)
                    .with(Part::Together, waits);
                (by_itself + waits, wanted)
            }
        };
        if self.held.leaves(self.player.delay_ns(), delay, call.now) {
            self.player.at_once();
        }
        self.player.set_drift(call.ppm);
        self.player.play(
            Position::at_time(call.heard, self.rate),
            delay,
            &mut self.rows,
        );
        let out = mix.chunks_exact_mut(call.channels);
        let rising = self.map.iter().any(|way| way.risen < call.fade);
        if rising || self.leaving.is_some() {
            for (i, frame) in out.enumerate() {
                let stays = self
                    .leaving
                    .map_or(1.0, |done| 1.0 - smooth(done + i + 1, call.fade));
                for way in &self.map {
                    let risen = smooth(way.risen.saturating_add(i + 1), call.fade);
                    frame[way.to] += self.rows[way.row][i] * (risen * stays);
                }
            }
            for way in &mut self.map {
                way.risen = way.risen.saturating_add(call.frames);
            }
        } else {
            for (i, frame) in out.enumerate() {
                for way in &self.map {
                    frame[way.to] += self.rows[way.row][i];
                }
            }
        }
        if let Some(done) = &mut self.leaving {
            *done += call.frames;
            return *done >= call.fade;
        }
        self.tell(needed, &wanted, call);
        false
    }

    /// Its state, for whoever asks.
    fn tell(&mut self, needed: i64, wanted: &Delay, call: &Call) {
        let s = &*self.source;
        let quiet = on_the_line(call.now).saturating_sub(s.heard_ns.load(Ordering::Relaxed));
        let away = quiet > call.away_ns;
        let seen = Seen::of(&self.player);
        let before = std::mem::replace(&mut self.seen, seen);
        let missing = seen.missing.saturating_sub(before.missing);
        let add = |to: &AtomicU64, now: u64, before: u64| {
            to.fetch_add(now.saturating_sub(before), Ordering::Relaxed);
        };
        // (The player counts from the source's first sample on: also under a delay set so
        // short that none is ever there in time.)
        if !away {
            s.missing.fetch_add(missing, Ordering::Relaxed);
            let ns = length_ns(missing as i64, self.rate).max(0);
            s.missing_ns.fetch_add(ns as u64, Ordering::Relaxed);
        }
        add(&s.concealed, seen.concealed, before.concealed);
        add(&s.faded, seen.faded, before.faded);
        if self.began {
            add(&s.rises, seen.rises, before.rises);
        } else {
            self.began = missing == 0;
        }
        s.away.store(away, Ordering::Relaxed);
        s.mode.store(
            match self.mode {
                DelayMode::Auto => MODE_AUTO,
                DelayMode::Lowest => MODE_LOWEST,
                DelayMode::Set(ms) => i64::from(ms),
            },
            Ordering::Relaxed,
        );
        s.margin_ns.store(self.margin_ns, Ordering::Relaxed);
        s.played_ns.store(self.player.delay_ns(), Ordering::Relaxed);
        s.needed_ns.store(needed, Ordering::Relaxed);
        s.found_ppm
            .store(self.player.found_ppm().to_bits(), Ordering::Relaxed);
        for (to, part) in s.parts.iter().zip(PARTS) {
            to.store(wanted.part(part), Ordering::Relaxed);
        }
        if wanted.total_ns() > s.top_ns.load(Ordering::Relaxed) {
            s.top_ns.store(wanted.total_ns(), Ordering::Relaxed);
            for (to, part) in s.top_parts.iter().zip(PARTS) {
                to.store(wanted.part(part), Ordering::Relaxed);
            }
        }
    }
}

/// How far a fade has come: from 0 to 1, with no corner at either end. (The engine's own
/// fade in has the same shape, so the two add up to one.)
pub(crate) fn smooth(done: usize, whole: usize) -> f32 {
    let t = (done as f32 / whole.max(1) as f32).min(1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How evenly a card's calls come.
///
/// How long after a call its block is heard is the same at every even call. At a late one
/// it is less, by as much as the call is late. So a call's lateness is the most of it in
/// the last seconds less this call's. What the card is held to be late by is the lateness
/// that two seconds apart reached, as with a network ([`Learned`]).
struct Calls {
    learned: Learned,
    /// The most in the running stretch and in the one before, and when this one ends.
    most: [i64; 2],
    stretch_end: Option<Ns>,
    rate: i64,
    /// The card's frame from which on its calls count.
    from: i64,
}

impl Calls {
    fn new(card_rate: u32) -> Self {
        let rate = i64::from(card_rate);
        Self {
            learned: Learned::new(LearnSettings {
                first_ns: 0,
                first_seconds: 0,
                ..LearnSettings::default()
            }),
            most: [0; 2],
            stretch_end: None,
            rate,
            // (A card's first moments are not like the rest.)
            from: 3 * rate,
        }
    }

    /// The card lost frames before its frame `frame`: its next moments do not count.
    fn fault(&mut self, frame: i64) {
        self.from = self.from.max(frame + self.rate);
        self.most = [0; 2];
        self.stretch_end = None;
    }

    /// The time is read from another clock from the card's frame `frame` on.
    fn another_clock(&mut self, frame: i64) {
        self.fault(frame);
        self.learned.forget();
    }

    /// Notes the call for frame `frame`, whose block is heard `output_ns` after it. Gives
    /// how late the card's calls come, once ten seconds were seen.
    fn note(&mut self, frame: i64, output_ns: i64, now: Ns) -> Option<i64> {
        if frame < self.from {
            return None;
        }
        let end = *self.stretch_end.get_or_insert(now + CALLS_NS);
        if now >= end {
            self.most = [0, self.most[0]];
            self.stretch_end = Some(now + CALLS_NS);
        }
        self.most[0] = self.most[0].max(output_ns);
        let most = self.most[0].max(self.most[1]);
        self.learned.note(most - output_ns, now);
        (self.learned.seconds() >= 10).then(|| self.learned.need(now))
    }
}

/// The card's side of a receiver. Lives on the card's thread: it takes no memory, waits for
/// nothing and lets go of nothing there.
pub struct ReceiverOut {
    inner: Arc<Inner>,
    fit: Fit,
    moments: Moments,
    /// The card's count of the next frame, and whether its first second is over.
    frames: i64,
    begun: bool,
    voices: Vec<Voice>,
    /// Voices that have faded out, until they can be handed back.
    done: Vec<Voice>,
    calls: Calls,
    /// How often the fit had moved its line at once, and found it too late, as last seen here.
    steps: u64,
    sooner: u64,
}

impl ReceiverOut {
    /// The card told of `n` faults (frames lost): what its calls told before no longer
    /// holds. Its frames are set against the timeline anew at the next call, and each source
    /// goes to its delay there with one cross-fade. (For a caller that knows it left blocks
    /// out, [`ReceiverOut::begin_anew`] too.)
    pub fn card_fault(&mut self, n: u64) {
        self.inner.faults.fetch_add(n, Ordering::Relaxed);
        self.fit.lost_frames();
        self.calls.fault(self.frames);
    }

    /// The card's blocks begin anew: its calls stood still, or it left blocks out. Its count
    /// of frames says nothing of the time any more: its clock is found again from the next
    /// call on, and each source goes on at its delay. Takes no memory.
    pub fn begin_anew(&mut self) {
        self.fit.reset();
        self.calls.another_clock(self.frames);
        for voice in &mut self.voices {
            voice.begin_anew();
        }
    }

    /// Adds the sources' sound to `mix`, the card's block of `channels` channels side by
    /// side, which is asked for at `now`, read from `clock`, and heard `latency_ns` later.
    /// To be called for every block of the card, also while nothing plays: its clock is
    /// learned from the calls.
    pub fn add_at(
        &mut self,
        mix: &mut [f32],
        channels: usize,
        latency_ns: i64,
        now: Ns,
        clock: Clock,
    ) {
        let card_rate = self.inner.card_rate;
        let channels = channels.max(1);
        let frames = mix.len() / channels;
        self.take_fresh();
        let played_ns = length_ns(self.frames, card_rate);
        let Moment { now, anew, .. } = self.moments.take(now, clock, played_ns);
        if anew {
            // Another clock: its times say nothing of the old one's.
            self.begin_anew();
        }
        if !self.begun && self.frames >= i64::from(card_rate) {
            // A card's first second is not like the rest: let go of.
            self.begun = true;
            self.fit.forget();
            for voice in &mut self.voices {
                voice.held.let_go();
            }
        }
        let latency = i128::from(latency_ns.max(0));
        let holds_ns = length_ns(frames as i64, card_rate).saturating_add(latency_ns.max(0));
        self.inner.still.called(now, holds_ns);
        let first = self.frames;
        self.fit.note(first, now + latency);
        let steps = self.fit.steps();
        if std::mem::replace(&mut self.steps, steps) != steps {
            // (The card's frames are heard at another time than was thought: the sound goes
            // back to its delay at once, or the next loss would come on top.)
            for voice in &mut self.voices {
                voice.player.at_once();
            }
        }
        let sooner = self.fit.sooner();
        if std::mem::replace(&mut self.sooner, sooner) != sooner {
            // The clock was set back, and until this was found the card seemed to hold its
            // sound for longer than it does: that is not held, nor are its calls late by it.
            for voice in &mut self.voices {
                voice.held.begin_anew();
            }
            self.calls.fault(first);
        }
        self.frames += frames as i64;
        let heard = self.fit.time_of(first as f64).unwrap_or(now);
        let output_ns = (heard - now).clamp(0, latency + 1_000_000_000) as i64;
        if first < i64::from(card_rate / 20) {
            // The first calls only tell the time: one of them alone may have come late.
            return;
        }
        if let Some(late) = self.calls.note(first, output_ns, now) {
            self.inner.late_ns.store(late, Ordering::Relaxed);
        }
        let inner = &*self.inner;
        inner
            .card_ppm
            .store(self.fit.ppm().to_bits(), Ordering::Relaxed);
        inner.fits.store(self.fit.restarts(), Ordering::Relaxed);
        // (A map names only channels the card was opened with.)
        if frames == 0 || channels < inner.card_channels {
            return;
        }
        let call = Call {
            now,
            heard,
            output_ns,
            frames,
            channels,
            rate: card_rate,
            ppm: self.fit.ppm(),
            floor_ns: inner.floor_ns.load(Ordering::Relaxed),
            fade: (length_frames(inner.settings.fade_ns, card_rate)).max(1),
            away_ns: inner.settings.away_ns,
        };
        let mut i = 0;
        while let Some(voice) = self.voices.get_mut(i) {
            if voice.leaving.is_none() && voice.source.gone.load(Ordering::Acquire) {
                voice.leaving = Some(0);
            }
            // (Kept, silent, while there is no room to hand it back.)
            if voice.add(mix, &call) && self.done.len() < self.done.capacity() {
                self.done.push(self.voices.swap_remove(i));
            } else {
                i += 1;
            }
        }
        if !self.done.is_empty()
            && let Ok(mut grave) = inner.grave.try_lock()
        {
            while grave.len() < grave.capacity()
                && let Some(voice) = self.done.pop()
            {
                grave.push(voice);
            }
        }
    }

    /// Takes the voices made since the last block. Each takes over from the one its source
    /// had.
    fn take_fresh(&mut self) {
        if !self.inner.waiting.swap(false, Ordering::Acquire) {
            return;
        }
        // (Being put there this moment, or no room: taken at a later block.)
        let Ok(mut fresh) = self.inner.fresh.try_lock() else {
            self.inner.waiting.store(true, Ordering::Release);
            return;
        };
        let room = self.voices.capacity() - self.voices.len();
        let n = fresh.len().min(room);
        for mut voice in fresh.drain(..n) {
            for old in &mut self.voices {
                if old.leaving.is_some() || !Arc::ptr_eq(&old.source, &voice.source) {
                    continue;
                }
                old.leaving = Some(0);
                // On the same path, and only what is played where is another: the sound that
                // stays goes on. Else, on the same path, what it was found to need holds.
                if old.rings == voice.rings && !voice.go_on_from(old) && old.began {
                    voice.held = old.held.clone();
                }
            }
            self.voices.push(voice);
        }
        if !fresh.is_empty() {
            self.inner.waiting.store(true, Ordering::Release);
        }
    }
}

/// A length in nanoseconds as whole frames at `rate`.
fn length_frames(ns: i64, rate: u32) -> usize {
    idn_sound::time::samples_up(ns.max(0), rate).max(0) as usize
}

#[cfg(test)]
mod tests;
