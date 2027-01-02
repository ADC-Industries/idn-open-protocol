//! Sound cards on the sound engine's own ends (`idn-sound`): what a card takes is
//! numbered on the site's timeline and sent with its account, and what arrives with an
//! account is played by its numbers, each sample the path's delay after it was taken.

use crate::channels::TakeOver;
use crate::timed_recv::ReceiverOut;
use idn_common::sync::LockOk as _;
use idn_sound::dead::{DeadMoments, DeadTold};
use idn_sound::delay::{Delay, HoldSettings, LearnSettings, NetWait, PARTS, Part};
use idn_sound::ends::{CardOut, Grade, NetIn};
use idn_sound::fit::FitSettings;
use idn_sound::moment::{Moment, Moments};
use idn_sound::needs::Needs;
use idn_sound::play::{Edge, PlaySettings};
use idn_sound::ring::ring;
use idn_sound::safety::Safety;
use idn_sound::still::Still;
use idn_sound::take::TakeSettings;
use idn_sound::time::{Account, Clock, Ns, Trip, length_ns};
use idn_sound::together::SoundEnd;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// What a path is given on top of what it is known and found to need, in a program that has no
/// setting of its own for it: `IDN_SOUND_SAFETY_PCT`, the share of what it needs itself in hundredths,
/// else the usual one. Read once.
pub fn usual_safety() -> Safety {
    static USUAL: OnceLock<Safety> = OnceLock::new();
    *USUAL
        .get_or_init(|| safety_from(idn_common::switches::value("IDN_SOUND_SAFETY_PCT").as_deref()))
}

/// [`usual_safety`] for what the variable says. What is no possible share counts as not set.
fn safety_from(says: Option<&str>) -> Safety {
    let pct = says.and_then(|v| v.trim().parse().ok());
    pct.filter(|pct| *pct <= Safety::MOST_PCT)
        .map_or_else(Safety::default, Safety::of_pct)
}

/// How often a card taken for the leading one may have its frames set anew before it is
/// taken for a card of its own.
const MOST_MOVES: u64 = 8;
/// A ring's length in samples: a few seconds at any rate.
const RING: usize = 1 << 18;
/// The longest block a card's call is expected to ask for, in frames: room for it is made
/// with the playing end. (A longer one takes memory once.)
pub(crate) const ROOM_FRAMES: usize = 4_096;
/// A card that did not call for this long after what it held had been played stood still,
/// in nanoseconds: its count of frames says nothing any more, and its end begins anew at
/// the present moment.
const STALL_NS: i64 = 100_000_000;

/// The time now and the clock it is read from: the site's (or the machine's own, as the
/// Node says), else this machine's steady clock, which is nobody else's. No lock and no
/// allocation.
pub fn now() -> (Ns, Clock) {
    at(idn_open_protocol::ptp::mono_ns())
}

/// The same for the moment this machine's steady clock (`ptp::mono_ns`) shows `mono`: for
/// whoever needs both times of one moment.
pub fn at(mono: i64) -> (Ns, Clock) {
    let heard = idn_open_protocol::node::clock::sound_clock();
    // No site clock: the card that leads, where there is one.
    if !matches!(heard, Some(c) if matches!(c.clock, Clock::Site(_)))
        && let Some((Some(at), clock)) = with_led(|led| (led.at(Ns::from(mono)), led.clock()))
    {
        return (at, clock);
    }
    match heard {
        Some(c) => (c.mapping.site(mono), c.clock),
        None => (Ns::from(mono), MACHINE.get().copied().unwrap_or_default()),
    }
}

/// Whether a site clock is there to lead: a card leads only without one.
pub(crate) fn site_leads() -> bool {
    matches!(
        idn_open_protocol::node::clock::sound_clock(),
        Some(c) if matches!(c.clock, Clock::Site(_))
    )
}

/// The card that leads this program's timeline while there is no site clock
/// (`idn_sound::lead`): one at most, set as its capture starts.
static LED: std::sync::RwLock<Option<idn_sound::lead::Led>> = std::sync::RwLock::new(None);

/// `f` of the leading card's clock. (Never waits: while it is being changed, none. Looked
/// at in its place, not copied: the last copy would be freed by whoever holds it, and that
/// may be a sound thread.)
fn with_led<R>(f: impl FnOnce(&idn_sound::lead::Led) -> R) -> Option<R> {
    LED.try_read().ok()?.as_ref().map(f)
}

/// The clock of the card that leads now, if one does and no site clock is there.
pub(crate) fn leading() -> Option<Clock> {
    if site_leads() {
        return None;
    }
    with_led(|l| l.clock())
}

/// A card begins to lead (`Some`), or the one with this clock no longer does.
#[doc(hidden)]
pub fn set_led(led: Option<idn_sound::lead::Led>, of: Clock) {
    let mut slot = LED.write().unwrap_or_else(|e| e.into_inner());
    match led {
        Some(l) => *slot = Some(l),
        None if slot.as_ref().is_some_and(|l| l.clock() == of) => *slot = None,
        None => {}
    }
}

/// This machine's steady clock, named: the same in every program on the machine since
/// it started, so two of them need no converter between them
/// ([`idn_common::clock_mark`]). Where the machine has no such name, a clock nothing is
/// known of.
static MACHINE: std::sync::OnceLock<Clock> = std::sync::OnceLock::new();

/// Finds the name of this machine's steady clock. Not for a sound thread (it reads a
/// file, or the registry): once, where an end is made.
pub fn name_machine_clock() {
    MACHINE
        .get_or_init(|| idn_common::clock_mark::clock_mark().map_or(Clock::Unlocked, Clock::Own));
}

/// The playing ends made for a source, with room for the card's blocks.
struct Ends {
    /// For sound numbered by this card itself, where that can be.
    plain: Option<CardOut>,
    /// For any other sound.
    foreign: CardOut,
    rows: Vec<Vec<f32>>,
}

impl Ends {
    /// Goes on where `old` is, if both play the same source: it then has another count of
    /// channels, and the first of them stays. Takes no memory.
    fn go_on_from(&mut self, old: &Ends) -> bool {
        if !self.foreign.player().shares(0, old.foreign.player(), 0) {
            return false;
        }
        if let (Some(plain), Some(old)) = (&mut self.plain, &old.plain) {
            plain.go_on_from(old);
        }
        self.foreign.go_on_from(&old.foreign)
    }

    /// The one of the two ends that plays, and the room for its sound.
    fn playing(&mut self, plain: bool) -> (&mut CardOut, &mut [Vec<f32>]) {
        let out = match (plain, &mut self.plain) {
            (true, Some(plain)) => plain,
            _ => &mut self.foreign,
        };
        (out, &mut self.rows)
    }
}

/// What the receiving thread and the card's thread share.
#[derive(Default)]
pub(crate) struct Shared {
    /// The playing ends made for a new source, or for one whose channels are now more or
    /// fewer, for the card's thread to take. It leaves those it played before in their
    /// place (`back`), so they are not freed on it.
    made: Mutex<Option<Ends>>,
    waiting: AtomicBool,
    back: AtomicBool,
    /// Which of the two ends plays ([`Ends::plain`]).
    plain: AtomicBool,
    /// What the path up to the rings needs, part by part, and how often its source was
    /// taken anew ([`TimedIn::taken_anew`]).
    needs: Needs,
    /// How often the wait for the network was changed ([`TimedIn::set_wait`]).
    waits_anew: AtomicU64,
    /// That count as the card's thread last played by it: until it is the one above,
    /// what the figures here say is of the time before.
    heard_anew: AtomicU64,
    /// For the status line: the delay played and the delay wanted, in nanoseconds, the
    /// samples that were missing (of the sound due since the source's first) and the times
    /// the delay had to rise.
    played_ns: AtomicI64,
    stated_ns: AtomicI64,
    missing: AtomicU64,
    rises: AtomicU64,
    /// The times a delay that was too long was left at once: with its group, or after a fault
    /// of the card (what was due while it stood still is then left out, not played later).
    falls: AtomicU64,
    /// The wanted delay part by part, the card's drift as fitted and what the player
    /// found on top (both as `f64` bits), and how often the fit began again.
    parts: [AtomicI64; PARTS.len()],
    /// The largest delay wanted at one block since the status was last read, and its
    /// parts at that block: the delay played follows the largest, not the last.
    top_ns: AtomicI64,
    top_parts: [AtomicI64; PARTS.len()],
    card_ppm: AtomicU64,
    found_ppm: AtomicU64,
    fits: AtomicU64,
    /// How often the playing end set the card's frames against the timeline anew.
    moves: AtomicU64,
    /// How often more was stated for the card than it takes, until its clock was fitted again
    /// ([`CardOut::overstated`]).
    overstated: AtomicU64,
    /// Faults the card told of (frames lost), counted where they are told.
    faults: AtomicU64,
    /// How often its calls stood still for so long that its end began anew ([`STALL_NS`]).
    stalls: AtomicU64,
    /// For how long the card played nothing because its end began anew in the middle of the
    /// sound, in nanoseconds: what it stood still for beyond what it held, and its first
    /// calls after that, which only tell the time. Not among the missing samples.
    silent_ns: AtomicU64,
    /// The time is read as it goes on from the clock the sound began by
    /// ([`TimedIn::keeps_its_clock`]), and from which count of the clocks' jumps on
    /// (`node::clock::turned_ns`).
    keeps_clock: AtomicBool,
    turned: AtomicI64,
    /// When the card's thread stood still: what arrived meanwhile was not late on its way.
    still: Arc<Still>,
    /// The network's dead moments ([`TimedIn::dead_moments`]).
    dead: DeadTold,
    /// Blocks that arrived, and their channels and rate.
    blocks: AtomicU64,
    source: [AtomicU64; 2],
    playing: AtomicBool,
    /// The card's frames a second.
    card_rate: AtomicU32,
    /// The delay of the group this sound belongs to ([`TimedIn::follow_group`]), in
    /// nanoseconds; 0: it belongs to none.
    group_ns: AtomicI64,
    /// Whoever tells that delay also says when it is gone to at once.
    grouped: AtomicBool,
    /// How often that delay was to be gone to at once ([`TimedIn::group_anew`]).
    group_anew: AtomicU64,
    /// The most this sound needed by itself since it was last looked at, without the wait
    /// for its group.
    own_ns: AtomicI64,
    /// The card's first second is over ([`TimedIn::settled`]).
    settled: AtomicBool,
    /// A receiver's playing side, for the card's thread to take (`crate::timed_recv`).
    receiver: Mutex<Option<ReceiverOut>>,
    receiver_waiting: AtomicBool,
}

impl Shared {
    /// The time at `mono` and its clock ([`TimedIn::read_at`]). `clock`: the one it was read
    /// from last, kept by whoever reads. No lock and no allocation.
    fn read_at(&self, mono: i64, clock: &mut Clock) -> (Ns, Clock) {
        if self.keeps_clock.load(Ordering::Acquire) {
            let from = self.turned.load(Ordering::Acquire);
            let (heard, turned) = idn_open_protocol::node::clock::sound_clock_turned();
            if turned != from {
                let now = heard.map_or(Ns::from(mono), |c| c.mapping.site(mono));
                return (now + Ns::from(turned) - Ns::from(from), *clock);
            }
        }
        let read = at(mono);
        *clock = read.1;
        read
    }

    /// The card told of a fault (frames lost). From any thread.
    pub(crate) fn card_fault(&self) {
        self.faults.fetch_add(1, Ordering::Relaxed);
    }

    /// From here on the card also plays a receiver's sources. One for each card opened:
    /// a second is not taken.
    pub(crate) fn play_receiver(&self, out: ReceiverOut) {
        *self.receiver.lock_ok() = Some(out);
        self.receiver_waiting.store(true, Ordering::Release);
    }

    /// For a state. `None` while nothing plays this way.
    pub(crate) fn plays(&self) -> Option<CardPlays> {
        let ms = |ns: &AtomicI64| ns.load(Ordering::Relaxed) as f64 / 1e6;
        let count = |n: &AtomicU64| n.load(Ordering::Relaxed);
        self.playing.load(Ordering::Relaxed).then(|| CardPlays {
            delay_ms: ms(&self.played_ns),
            wanted_ms: ms(&self.stated_ns),
            faults: count(&self.faults),
            stalls: count(&self.stalls),
            silent_ms: count(&self.silent_ns) as f64 / 1e6,
            falls: count(&self.falls),
            rises: count(&self.rises),
            missing_samples: count(&self.missing),
        })
    }

    /// For a status line. `None` while nothing plays this way.
    pub(crate) fn line(&self) -> Option<String> {
        self.playing.load(Ordering::Relaxed).then(|| {
            let parts: Vec<String> = PARTS
                .iter()
                .zip(&self.parts)
                .map(|(part, ns)| (part.name(), ns.load(Ordering::Relaxed)))
                .filter(|(_, ns)| *ns != 0)
                .map(|(name, ns)| format!("{name} {:.2}", ns as f64 / 1e6))
                .collect();
            let top: Vec<String> = PARTS
                .iter()
                .zip(&self.top_parts)
                .map(|(part, ns)| (part.name(), ns.load(Ordering::Relaxed)))
                .filter(|(_, ns)| *ns != 0)
                .map(|(name, ns)| format!("{name} {:.2}", ns as f64 / 1e6))
                .collect();
            // (Begun again for the next reader; a block between the two reads is lost
            // to this figure only.)
            let top_ns = self.top_ns.swap(0, Ordering::Relaxed);
            let dead = self.dead.now();
            format!(
                "sound engine: {} blocks in ({} ch {} Hz), delay {:.2} ms (wanted {:.2}: {}; most since the last \
                 look {:.2}: {}), card {:+.1} ppm ({:+.1} found, fitted {} times), missing {} samples, rises {}, \
                 card faults {}, silent for {:.0} ms (it stood still {} times), falls at once {}, dead moments {} (the longest {:.0} ms)",
                self.blocks.load(Ordering::Relaxed),
                self.source[0].load(Ordering::Relaxed),
                self.source[1].load(Ordering::Relaxed),
                self.played_ns.load(Ordering::Relaxed) as f64 / 1e6,
                self.stated_ns.load(Ordering::Relaxed) as f64 / 1e6,
                parts.join(", "),
                top_ns as f64 / 1e6,
                top.join(", "),
                f64::from_bits(self.card_ppm.load(Ordering::Relaxed)),
                f64::from_bits(self.found_ppm.load(Ordering::Relaxed)),
                self.fits.load(Ordering::Relaxed) + 1,
                self.missing.load(Ordering::Relaxed),
                self.rises.load(Ordering::Relaxed),
                self.faults.load(Ordering::Relaxed),
                self.silent_ns.load(Ordering::Relaxed) as f64 / 1e6,
                self.stalls.load(Ordering::Relaxed),
                self.falls.load(Ordering::Relaxed),
                dead.count,
                dead.longest_ms(),
            )
        })
    }
}

/// How a card plays what it is given ([`TimedIn::plays`],
/// [`crate::timed_desk::DeskCards::output`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardPlays {
    /// The delay that is really played, from when the sound was taken by its numbers to when
    /// it is heard, and the one that is wanted, in ms. The first above the second for long
    /// is sound that is played later than it need be.
    pub delay_ms: f64,
    pub wanted_ms: f64,
    /// Faults the card told of: its buffer ran empty, or it was opened again.
    pub faults: u64,
    /// How often its calls stood still for so long that it was begun anew.
    pub stalls: u64,
    /// For how long nothing was played of the sound because of that, or because the time
    /// jumped (another clock), in ms, the card's first calls after it included. These samples
    /// are not among the missing ones: nobody asked for them.
    pub silent_ms: f64,
    /// How often a delay that was too long was left at once, and how often it had to rise.
    pub falls: u64,
    pub rises: u64,
    /// Samples that were not there at their moment.
    pub missing_samples: u64,
}

/// The receiving side of a playback: blocks that arrive with an account go in here.
pub struct TimedIn {
    shared: Arc<Shared>,
    device_rate: u32,
    device_channels: usize,
    net: Option<NetIn>,
    /// The round trip of the connection its blocks come over.
    trip: Option<Trip>,
    /// The rate and channels the rings were made for (no more than the card has).
    made_for: (u32, usize),
    /// The playing ends that wait for their first sound.
    fresh: Option<Ends>,
    /// The card also takes the sound the timeline is led by: its frames are the
    /// timeline's samples while it leads.
    leads: bool,
    /// Whether the sound is numbered by this card itself.
    plain: bool,
    /// How often the source was taken anew: as the receiving end counts it, over all
    /// the receiving ends made here.
    anew: u64,
    net_anew: u64,
    /// What this sound was last found to need by itself.
    own_ns: i64,
    /// How long the network is waited for, and how often that was changed as the receiving
    /// end counts it.
    wait: NetWait,
    net_waits: u64,
    /// What it is given on top of what its path needs.
    safety: Safety,
    /// [`Shared::overstated`] as last seen here.
    overstated: u64,
    /// What is allowed for the network, and what its arrivals ask for, in nanoseconds.
    network_ns: Option<(i64, i64)>,
    /// When the thread that hands the sound on stood still ([`TimedIn::excused_by`]).
    still: Option<Arc<Still>>,
    /// How its lateness is learned.
    learn: LearnSettings,
    /// The clock the time was read from while there was no other ([`TimedIn::read_at`]).
    clock: Clock,
    /// How long the next block lay here ([`TimedIn::lay_here`]).
    lay_ns: i64,
}

impl SoundEnd for TimedIn {
    fn how_taken(&self) -> Option<(bool, u64)> {
        TimedIn::how_taken(self)
    }

    fn waits_anew(&self) -> u64 {
        TimedIn::waits_anew(self)
    }

    fn need(&mut self) -> Option<Delay> {
        TimedIn::need(self)
    }

    fn settled(&self) -> bool {
        TimedIn::settled(self)
    }

    fn played_ns(&self) -> Option<i64> {
        TimedIn::played_ns(self)
    }

    fn follow_group(&self, delay_ns: i64) {
        TimedIn::follow_group(self, delay_ns);
    }

    fn group_anew(&self) {
        TimedIn::group_anew(self);
    }

    fn only_since(&mut self, from: Ns) {
        if let Some(net) = &mut self.net {
            net.only_since(from);
        }
    }
}

/// Both sides of a playback on a card that is not opened here: whoever has it calls
/// [`TimedOut::add_at`] for each of its blocks. With the time given to both sides, a path
/// runs in pretend time.
pub fn ends(device_rate: u32, device_channels: u16) -> (TimedIn, TimedOut) {
    let shared = Arc::new(Shared::default());
    (
        TimedIn::new(shared.clone(), device_rate, device_channels),
        TimedOut::new(shared),
    )
}

impl TimedIn {
    pub(crate) fn new(shared: Arc<Shared>, device_rate: u32, device_channels: u16) -> Self {
        name_machine_clock();
        shared.card_rate.store(device_rate, Ordering::Relaxed);
        Self {
            shared,
            device_rate,
            device_channels: usize::from(device_channels.max(1)),
            net: None,
            trip: None,
            made_for: (0, 0),
            fresh: None,
            leads: false,
            plain: false,
            anew: 0,
            net_anew: 0,
            own_ns: 0,
            wait: NetWait::Auto,
            net_waits: 0,
            safety: usual_safety(),
            overstated: 0,
            network_ns: None,
            still: None,
            learn: LearnSettings::default(),
            clock: Clock::default(),
            lay_ns: 0,
        }
    }

    /// Sound that is numbered by no clock of this machine's goes on without a break when the
    /// Node says another clock than before (the site's, a while after a program's start): the
    /// time goes on as it was, for the blocks that arrive ([`TimedIn::read_at`]) and for the
    /// card. Only sound numbered by the new clock goes over to it. Before the first block.
    pub fn keeps_its_clock(self) -> Self {
        self.go_over();
        self.shared.keeps_clock.store(true, Ordering::Release);
        self
    }

    /// The time at the moment this machine's steady clock shows `mono`, and its clock, as this
    /// sound goes by it: [`at`], or as that would go on had the clock not changed
    /// ([`TimedIn::keeps_its_clock`]).
    pub fn read_at(&mut self, mono: i64) -> (Ns, Clock) {
        if self.net.is_none() {
            self.go_over();
        }
        self.shared.read_at(mono, &mut self.clock)
    }

    /// Before the time of a block is read: its numbers belong to `clock` (`None`: they are
    /// counted here).
    pub fn numbered_by(&self, clock: Option<Clock>) {
        let heard = idn_open_protocol::node::clock::sound_clock();
        if (clock.zip(heard)).is_some_and(|(theirs, heard)| theirs.same_as(&heard.clock)) {
            self.go_over();
        }
    }

    /// The time is read by the clock that is heard now from here on: nothing plays.
    pub fn go_over(&self) {
        let turned = idn_open_protocol::node::clock::turned_ns();
        self.shared.turned.store(turned, Ordering::Release);
    }

    /// The next block had come `ns` nanoseconds before it is given to
    /// [`TimedIn::arrived_at`]: by so much it is late through this program, not through the
    /// network ([`NetIn::lay_here`]).
    pub fn lay_here(&mut self, ns: i64) {
        self.lay_ns = ns;
    }

    /// The source is played by a program that has only just started: what comes late in its
    /// first seconds is waited for only a little longer than that, unless it goes on
    /// ([`LearnSettings::just_started`]). Before the first block.
    pub fn just_started(mut self) -> Self {
        self.learn = self.learn.just_started();
        self
    }

    /// A network that brings nothing for longer than `ns` nanoseconds, and then all of it at
    /// once, was dead for a moment: that is not learned ([`LearnSettings::dead_ns`], which is
    /// what holds until this is said; 0: all is learned). Before the first block.
    pub fn dead_after(mut self, ns: i64) -> Self {
        self.learn.dead_ns = ns;
        self
    }

    /// The network's dead moments since the source began ([`NetIn::dead_moments`]).
    pub fn dead_moments(&self) -> DeadMoments {
        self.shared.dead.now()
    }

    /// How the card plays it, and what went wrong there. `None` while nothing plays.
    pub fn plays(&self) -> Option<CardPlays> {
        self.shared.plays()
    }

    /// `still` is told of each turn of the thread that hands this sound on (a desk's): what a
    /// block is late by because that stood still is not learned either, as with the card's own
    /// thread. Before the first block.
    pub(crate) fn excused_by(&mut self, still: Arc<Still>) {
        self.still = Some(still);
    }

    /// Both sides' figures, for whoever shows them ([`Shared::plays`]).
    pub(crate) fn figures(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    /// How long the network is waited for ([`NetWait`]), from the next block on. Changed
    /// while it plays, the sound goes on: to a longer delay with one cross-fade, and so to a
    /// shorter one, but no more than once in a few seconds
    /// ([`HoldSettings::leave_rest_ns`]); meanwhile it goes there a little faster. The
    /// pictures shown with it are told the same
    /// ([`idn_sound::together::Together::set_wait`]).
    pub fn set_wait(&mut self, wait: NetWait) {
        self.wait = wait;
    }

    /// What its path is given on top of what it is known and found to need, from the next
    /// block on ([`usual_safety`] until this is said).
    pub fn set_safety(&mut self, safety: Safety) {
        self.safety = safety;
    }

    /// What is allowed for the network, and what would be if nothing were set
    /// ([`TimedIn::set_wait`]), in nanoseconds. `None` before the first block.
    pub fn network_ns(&self) -> Option<(i64, i64)> {
        self.network_ns
    }

    /// The card is also the one whose input leads the timeline where no site clock does
    /// (a desk's card with inputs and outputs): what is numbered by it plays with no
    /// converter.
    pub fn on_the_leading_card(mut self) -> Self {
        self.leads = true;
        self
    }

    /// The delay of the group this sound belongs to (`idn_sound::group`), in nanoseconds:
    /// it is heard no sooner than that after it was taken. 0: it waits for none. Whoever
    /// tells it also says from then on when a shorter delay is gone to at once
    /// ([`TimedIn::group_anew`]): sound that belongs to no group goes there by itself.
    pub fn follow_group(&self, delay_ns: i64) {
        self.shared.grouped.store(true, Ordering::Relaxed);
        self.shared
            .group_ns
            .store(delay_ns.max(0), Ordering::Relaxed);
    }

    /// The group's delay last told ([`TimedIn::follow_group`]) is not to be moved to slowly
    /// from the one before: from its next block on the card plays at it, with one cross-fade.
    /// The source stays as it is taken, and what is known of it stays known.
    pub fn group_anew(&self) {
        self.shared.group_anew.fetch_add(1, Ordering::Release);
    }

    /// What this sound needs by itself, part by part, without the wait for its group: the
    /// most since this was last asked. `None` until the card has played some, and after
    /// the source was taken anew until it has played some of that.
    pub fn need(&mut self) -> Option<Delay> {
        if !self.heard_anew() {
            return None;
        }
        match self.shared.own_ns.swap(0, Ordering::Relaxed) {
            0 => {}
            most => self.own_ns = most,
        }
        if self.own_ns == 0 {
            return None;
        }
        let mut need = Delay::none();
        for (from, part) in self.shared.parts.iter().zip(PARTS) {
            if part != Part::Together {
                need = need.set(part, from.load(Ordering::Relaxed));
            }
        }
        // (The parts are the last block's. What the most was more is the card's: its calls
        // come unevenly.)
        Some(need.with(Part::Output, self.own_ns - need.total_ns()))
    }

    /// How often the source was taken anew ([`NetIn::taken_anew`], or its rate changed):
    /// what was known of its delay before, here and in its group, says nothing of what
    /// comes.
    pub fn taken_anew(&self) -> u64 {
        self.anew
    }

    /// How often it was let go of how long the source was waited for on the network's account
    /// ([`NetIn::waits_anew`]), or for the card's where more was stated for it than it takes
    /// ([`CardOut::overstated`]): the delay goes from where it is to what is needed now.
    pub fn waits_anew(&self) -> u64 {
        self.shared.waits_anew.load(Ordering::Relaxed)
    }

    /// Whether the source names this machine's clock and that cannot be right
    /// ([`NetIn::clock_off_ns`]): its sound is placed by its arrivals, and what else it
    /// stamps by that clock (its pictures) is as wrong.
    pub fn clock_wrong(&self) -> bool {
        self.net.as_ref().and_then(NetIn::clock_off_ns).is_some()
    }

    /// Whether the card's thread has played by the last count of [`TimedIn::taken_anew`].
    fn heard_anew(&self) -> bool {
        self.shared.heard_anew.load(Ordering::Acquire) == self.anew
    }

    /// The delay that is really played, in nanoseconds. `None` while nothing is.
    pub fn played_ns(&self) -> Option<i64> {
        if !self.heard_anew() {
            return None;
        }
        let ns = self.shared.played_ns.load(Ordering::Relaxed);
        (self.shared.playing.load(Ordering::Relaxed) && ns > 0).then_some(ns)
    }

    /// Samples that were missing at their moment so far, on the channel that missed most:
    /// covered, not heard as a gap. From nothing for each new source.
    pub fn missing_samples(&self) -> u64 {
        self.shared.missing.load(Ordering::Relaxed)
    }

    /// Whether the card's first second with this source is over: what the sound needed
    /// before says little of what comes.
    pub fn settled(&self) -> bool {
        self.shared.settled.load(Ordering::Relaxed)
    }

    /// The moment on this machine's timeline for the moment `taken` on the source's: the
    /// same where both are on one clock and the source is believed for it, else by the fit
    /// of the source's numbers to their arrivals, as its sound is played
    /// ([`NetIn::here`]). `None` before the first block.
    pub fn here(&self, taken: Ns) -> Option<Ns> {
        self.net.as_ref()?.here(taken)
    }

    /// How the source's numbers are taken, for what is to be seen with its sound: `true`
    /// as they are, `false` by when its sound arrives; and how often that has changed or
    /// the source's clock was set ([`NetIn::taken_anew`]). `None` before the first block.
    pub fn how_taken(&self) -> Option<(bool, u64)> {
        let net = self.net.as_ref()?;
        Some((net.grade()? == Grade::Measured, self.anew))
    }

    /// Makes the rings and the playing ends for sound of `rate` in `channels` channels,
    /// so that its first block takes no memory. Not on a sound thread.
    pub(crate) fn make_ready(&mut self, rate: u32, channels: usize) {
        if channels > 0 {
            self.made(rate, channels.min(self.device_channels));
        }
    }

    /// Sees to it that there are rings and playing ends for sound of `rate` in `channels`
    /// channels. False if there can be none for this rate.
    fn made(&mut self, rate: u32, channels: usize) -> bool {
        if self.net.is_some() && self.made_for == (rate, channels) {
            return true;
        }
        (self.made_for.0 == rate && self.change(channels)) || self.make(rate, channels)
    }

    /// The same source in another count of channels: those it had go on in their rings, by
    /// all that is known of the path, and the card's thread goes on with them to the sample.
    fn change(&mut self, channels: usize) -> bool {
        let Some(mut net) = self.net.take() else {
            return false;
        };
        let (rate, before) = self.made_for;
        let from: Vec<_> = (0..channels).map(|c| (c < before).then_some(c)).collect();
        net.change_channels(&from);
        let ends = self.ends_of(&net, rate, channels);
        self.net = Some(net);
        self.made_for = (rate, channels);
        let made = ends.is_some();
        self.fresh = ends;
        made
    }

    /// The playing ends for the `channels` channels of `net`.
    fn ends_of(&self, net: &NetIn, rate: u32, channels: usize) -> Option<Ends> {
        let mut readers: Vec<_> = (0..channels).filter_map(|c| net.reader(c)).collect();
        // One channel plays on the first two, as it always has.
        if readers.len() == 1 && self.device_channels > 1 {
            readers.push(readers[0].clone());
        }
        let end = |edge, readers| {
            CardOut::new(
                edge,
                rate,
                self.device_rate,
                readers,
                FitSettings::default(),
                PlaySettings::default(),
                HoldSettings::default(),
            )
        };
        let rows = (0..readers.len())
            .map(|_| Vec::with_capacity(ROOM_FRAMES))
            .collect();
        let plain = if self.leads && rate == self.device_rate {
            end(Edge::Site, readers.clone())
        } else {
            None
        };
        Some(Ends {
            plain,
            foreign: end(Edge::Foreign, readers)?,
            rows,
        })
    }

    /// The rings, the receiving end and both playing ends: which of the two plays may
    /// change with the clock, and then neither is made nor freed. False if there can be
    /// none for this rate.
    fn make(&mut self, rate: u32, channels: usize) -> bool {
        let mut net = NetIn::new(
            rate,
            (0..channels).map(|_| ring(RING).0).collect(),
            LearnSettings {
                wait: self.wait,
                ..self.learn
            },
            FitSettings::default(),
            TakeSettings::default(),
        );
        net.excused_by(self.shared.still.clone());
        if let Some(still) = &self.still {
            net.excused_by(still.clone());
        }
        let Some(ends) = self.ends_of(&net, rate, channels) else {
            return false;
        };
        if self.net.is_some() {
            // (What was known of the sound before says nothing of this one.)
            self.begin_anew();
        }
        (self.net_anew, self.net_waits) = (0, 0);
        self.net = Some(net);
        self.made_for = (rate, channels);
        self.fresh = Some(ends);
        self.own_ns = 0;
        true
    }

    /// The round trip of the connection the blocks from here on come over (`AudioIn::trip`):
    /// said before each. `None`: not known, as where they come from this program.
    pub fn over(&mut self, trip: Option<Trip>) {
        self.trip = trip;
    }

    /// A block has arrived: a row for each of the card's channels, from its first on. A
    /// source whose rows become more or fewer goes on unbroken in those that stay. Not for a
    /// sound thread: the first block of a source takes memory, unless its ends were made
    /// ready before (as a desk's are).
    pub fn arrived(&mut self, account: &Account, channels: &[Vec<f32>]) {
        // (By the clock it began by, where it keeps that.)
        self.numbered_by(Some(account.clock));
        let (now, clock) = self.read_at(idn_open_protocol::ptp::mono_ns());
        self.arrived_at(account, channels, now, clock);
    }

    /// [`TimedIn::arrived`] at the time `now`, read from `clock`.
    pub fn arrived_at<C: AsRef<[f32]>>(
        &mut self,
        account: &Account,
        channels: &[C],
        now: Ns,
        clock: Clock,
    ) {
        let lay_ns = std::mem::take(&mut self.lay_ns);
        if channels.is_empty() {
            return;
        }
        self.shared.blocks.fetch_add(1, Ordering::Relaxed);
        self.shared.source[0].store(channels.len() as u64, Ordering::Relaxed);
        self.shared.source[1].store(u64::from(account.rate), Ordering::Relaxed);
        // (A card taken for the leading one whose frames keep moving against it is
        // another card, or loses frames: fitted and converted like any other from here.)
        if self.plain && self.shared.moves.load(Ordering::Relaxed) >= MOST_MOVES {
            self.leads = false;
        }
        let plain = self.leads
            && account.rate == self.device_rate
            && leading().is_some_and(|c| c == account.clock);
        // (What the card's thread played before the ends it has now is freed here.)
        if self.shared.back.load(Ordering::Relaxed) {
            let old = self.shared.made.try_lock_ok().and_then(|mut made| {
                let back = self.shared.back.swap(false, Ordering::Relaxed);
                if back { made.take() } else { None }
            });
            drop(old);
        }
        // (What the card has no channel for is not taken.)
        let used = channels.len().min(self.device_channels);
        if !self.made(account.rate, used) {
            return;
        }
        if self.plain != plain {
            self.plain = plain;
            // (Another end of the card, not another source: that the receiving end tells.)
            self.shared.plain.store(plain, Ordering::Release);
            self.own_ns = 0;
        }
        let Some(net) = &mut self.net else {
            return;
        };
        net.set_wait(self.wait, now);
        net.follow_trip(self.trip, now);
        net.lay_here(lay_ns);
        net.arrived(account, &channels[..used], now, clock);
        self.shared.dead.tell(net.dead_moments());
        let needs = self.safety.on(net.needs(now), net.wait());
        self.network_ns = Some((needs.part(Part::Network), net.own_need(now)));
        let (wrote, net_anew) = (net.wrote(), net.taken_anew());
        let waits = net.waits_anew();
        if net_anew != self.net_anew {
            self.net_anew = net_anew;
            self.begin_anew();
        }
        // (What the card was wrongly said to need is held by the group as well.)
        let over = self.shared.overstated.load(Ordering::Relaxed);
        let card = std::mem::replace(&mut self.overstated, over) != over;
        let changed = std::mem::replace(&mut self.net_waits, waits) != waits || card;
        if changed {
            // (Its group's delay goes with it, as in [`TimedIn::begin_anew`].)
            self.own_ns = 0;
            self.shared.group_ns.store(0, Ordering::Relaxed);
        }
        self.shared.needs.tell(&needs, self.anew);
        if changed {
            // (After the need: whoever sees the count finds the need that goes with it.)
            self.shared.waits_anew.fetch_add(1, Ordering::Release);
        }
        if wrote
            && self.fresh.is_some()
            // (The card's thread at it this moment: at the next block.)
            && let Some(mut made) = self.shared.made.try_lock_ok()
        {
            // The playing ends go to the card's thread once there is sound for them.
            *made = self.fresh.take();
            self.shared.back.store(false, Ordering::Relaxed);
            self.shared.waiting.store(true, Ordering::Release);
        }
    }

    /// The source is taken anew: what it needed by itself and with its group is let go
    /// of. The card's thread hears of it with the new need ([`Needs`]), which is told
    /// after this: it must not begin anew with the old group's delay.
    fn begin_anew(&mut self) {
        self.anew += 1;
        self.own_ns = 0;
        self.shared.group_ns.store(0, Ordering::Relaxed);
    }
}

/// The card's side of a playback: fills the card's blocks. Lives on the card's thread.
pub struct TimedOut {
    shared: Arc<Shared>,
    /// The card's faults as last seen here.
    faults: u64,
    out: Option<Ends>,
    /// Those that played until the source's channels changed, until they are faded out and
    /// can be handed back, and how far that is.
    before: Option<Ends>,
    over: TakeOver,
    /// Which of the two ends plays.
    plain: bool,
    /// The last call: its time, the clock that was read from, and how long after it the
    /// card had sound to play.
    last: Option<(Ns, Clock, i64)>,
    /// The time as it is read at the calls, against how long all blocks before were, in
    /// nanoseconds.
    moments: Moments,
    asked_ns: i64,
    /// The clock it was read from ([`TimedIn::keeps_its_clock`]).
    clock: Clock,
    /// The end began anew in the middle of the sound, and has played nothing since.
    silent: bool,
    /// How often the source was taken anew, and the wait for the network changed, as last
    /// seen here.
    anew: u64,
    waits_anew: u64,
    /// How often its group's delay was to be gone to at once, as last seen here.
    group_anew: u64,
    /// The frames played of this source.
    frames: i64,
    /// A receiver's sources, where the card plays them, and the card's faults as last told
    /// to it.
    receiver: Option<ReceiverOut>,
    told: u64,
}

impl TimedOut {
    pub(crate) fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            faults: 0,
            out: None,
            before: None,
            over: TakeOver::default(),
            plain: false,
            last: None,
            moments: Moments::default(),
            asked_ns: 0,
            clock: Clock::default(),
            silent: false,
            anew: 0,
            waits_anew: 0,
            group_anew: 0,
            frames: 0,
            receiver: None,
            told: 0,
        }
    }

    /// The card told of a fault (frames lost: it ran out of sound, or was opened again): its
    /// frames are set against the timeline anew at the next block.
    pub fn card_fault(&self) {
        self.shared.card_fault();
    }

    /// Adds a receiver's sources to the card's block, where it has a receiver.
    fn add_receiver(&mut self, mix: &mut [f32], channels: usize, latency_ns: i64) {
        let s = &*self.shared;
        if self.receiver.is_none()
            && s.receiver_waiting.load(Ordering::Acquire)
            // (Being put there this moment: taken at the next block.)
            && let Ok(mut made) = s.receiver.try_lock()
        {
            self.receiver = made.take();
            self.told = s.faults.load(Ordering::Relaxed);
            s.receiver_waiting.store(false, Ordering::Relaxed);
        }
        let Some(receiver) = &mut self.receiver else {
            return;
        };
        let faults = s.faults.load(Ordering::Relaxed);
        if faults != self.told {
            receiver.card_fault(faults.wrapping_sub(self.told));
            self.told = faults;
        }
        let (now, clock) = now();
        receiver.add_at(mix, channels, latency_ns, now, clock);
    }

    /// Adds what plays this way to `mix`, the card's block of `channels` channels side
    /// by side, which is heard `latency_ns` from now.
    pub(crate) fn add(&mut self, mix: &mut [f32], channels: usize, latency_ns: i64) {
        self.add_receiver(mix, channels, latency_ns);
        if self.out.is_none() && !self.shared.waiting.load(Ordering::Relaxed) {
            return;
        }
        let (now, clock) = self.read_at(idn_open_protocol::ptp::mono_ns());
        self.add_at(mix, channels, latency_ns, now, clock);
    }

    /// The time at the moment this machine's steady clock shows `mono`, and its clock, as the
    /// sound given to the receiving side goes by it ([`TimedIn::read_at`]).
    pub fn read_at(&mut self, mono: i64) -> (Ns, Clock) {
        self.shared.read_at(mono, &mut self.clock)
    }

    /// Takes the playing ends made for it, if any wait, and leaves those it is done with in
    /// their place, to be freed elsewhere. True: what plays from here on is another source.
    fn take(&mut self) -> bool {
        let s = &*self.shared;
        // (Those that are faded out are handed back first: there is room for one.)
        let free = self.over.is_over();
        if !free || (self.before.is_none() && !s.waiting.load(Ordering::Acquire)) {
            return false;
        }
        // (Being put there this moment: taken at the next block.)
        let Some(mut made) = s.made.try_lock_ok() else {
            return false;
        };
        if !s.waiting.swap(false, Ordering::Acquire) && made.is_some() {
            // (The last ones handed back still lie there.)
            return false;
        }
        let new = std::mem::replace(&mut *made, self.before.take());
        s.back.store(made.is_some(), Ordering::Relaxed);
        let Some(mut new) = new else {
            return false;
        };
        let old = self.out.as_ref();
        let goes_on = old.is_some_and(|old| new.go_on_from(old));
        self.before = self.out.replace(new);
        if goes_on {
            self.over = TakeOver::begin(true, s.card_rate.load(Ordering::Relaxed));
        }
        !goes_on
    }

    /// The same for a call at the time `now`, read from `clock`. (Where that is another clock
    /// than before for one call only, the sound goes on as if it had not been.)
    pub fn add_at(
        &mut self,
        mix: &mut [f32],
        channels: usize,
        latency_ns: i64,
        now: Ns,
        clock: Clock,
    ) {
        let mut anew = self.take();
        let s = &*self.shared;
        let Some(ends) = &mut self.out else {
            return;
        };
        let frames = mix.len() / channels.max(1);
        let card_rate = s.card_rate.load(Ordering::Relaxed);
        let length = length_ns(frames as i64, card_rate);
        let Moment { now, clock, .. } = self.moments.take(now, clock, self.asked_ns);
        self.asked_ns = self.asked_ns.saturating_add(length);
        // The other end from here on: the timeline is led by this card, or no longer.
        let plain = s.plain.load(Ordering::Acquire);
        anew |= plain != self.plain;
        self.plain = plain;
        // A card that stood still ran dry, and lost the time since. Its count goes on as if
        // nothing had been: played by it, the sound of that time would come now.
        // Nor does it say anything where the time goes on somewhere else, by another clock.
        let empty = self.last.map_or(0, |(at, on, held)| {
            let gone = if on == clock {
                now - at
            } else {
                (now - at).abs()
            };
            gone - Ns::from(held)
        });
        if empty > Ns::from(STALL_NS) {
            anew = true;
            self.silent = s.playing.load(Ordering::Relaxed);
            // (By another clock the card did not stand still: it was called as ever.)
            if self.last.is_some_and(|(_, on, _)| on == clock) {
                s.stalls.fetch_add(1, Ordering::Relaxed);
                let empty = empty.min(Ns::from(i64::MAX)) as u64;
                s.silent_ns.fetch_add(empty, Ordering::Relaxed);
            }
        }
        let held = length + latency_ns.clamp(0, 1_000_000_000);
        self.last = Some((now, clock, held));
        s.still.called(now, held);
        let (out, rows) = ends.playing(plain);
        if anew {
            // (Nothing is silenced that wasn't heard.)
            self.silent &= !out.player().paused();
            self.over.end();
            out.begin_anew();
            self.frames = 0;
            s.settled.store(false, Ordering::Relaxed);
            s.own_ns.store(0, Ordering::Relaxed);
        }
        let playing = out.player().channels().min(channels).min(rows.len());
        let rows = &mut rows[..playing];
        for row in rows.iter_mut() {
            // (Within the room made with it, but for a block longer than any expected.)
            row.resize(frames, 0.0);
        }
        let waits_anew = s.waits_anew.load(Ordering::Acquire);
        let lets_go = std::mem::replace(&mut self.waits_anew, waits_anew) != waits_anew;
        // (In a group they go to the new delay together, when the group says so.)
        let alone = lets_go && !s.grouped.load(Ordering::Relaxed);
        if lets_go {
            // (The sound goes on, and goes to its new place from where it is.)
            if alone {
                out.let_go();
            } else {
                out.hold_anew();
            }
            s.own_ns.store(0, Ordering::Relaxed);
        }
        // (Before the group's delay is read: that was let go of first.)
        let (needs, changed) = s.needs.look(&mut self.anew);
        if changed {
            // (The card is the same: its clock stays as it was found.)
            self.over.end();
            out.delay_anew();
            s.own_ns.store(0, Ordering::Relaxed);
        }
        // (Before the group's delay is read, too: that was told first.)
        let group_anew = s.group_anew.load(Ordering::Acquire);
        let at_once = std::mem::replace(&mut self.group_anew, group_anew) != group_anew;
        if at_once {
            // (What the sound needs by itself is what it was: only the wait for others fell.)
            out.delay_at_once();
        }
        // What played before the source's channels changed, until it is faded out.
        let mut before = (self.before.as_mut())
            .filter(|_| !self.over.is_over())
            .map(|before| before.playing(plain));
        if let Some((old, _)) = &mut before {
            if alone {
                old.let_go();
            }
            if at_once {
                old.delay_at_once();
            }
        }
        let faults = s.faults.load(Ordering::Relaxed);
        if faults != self.faults {
            self.faults = faults;
            out.card_fault();
            if let Some((old, _)) = &mut before {
                old.card_fault();
            }
        }
        // In a group: it waits for the others, on top of what the path needs by itself.
        let group = s.group_ns.load(Ordering::Relaxed);
        out.follow_group(group);
        if let Some((old, _)) = &mut before {
            old.follow_group(group);
            let hurry = s.waiting.load(Ordering::Relaxed);
            self.over.look(out.player(), old.player(), hurry);
        }
        let before_it = out.overstated();
        let stated = out.block(rows, now, latency_ns, clock, needs);
        if out.overstated() != before_it {
            s.own_ns.store(0, Ordering::Relaxed);
            s.overstated.fetch_add(1, Ordering::Relaxed);
        }
        // (Nothing is stated while the card's first calls only tell the time.)
        self.silent &= stated.total_ns() == 0;
        if self.silent {
            s.silent_ns.fetch_add(length as u64, Ordering::Relaxed);
        }
        let own = stated.total_ns() - stated.part(Part::Together);
        if stated.total_ns() > 0 {
            self.frames += frames as i64;
            if self.frames >= i64::from(card_rate) && !s.settled.load(Ordering::Relaxed) {
                s.own_ns.store(0, Ordering::Relaxed);
                s.settled.store(true, Ordering::Relaxed);
            }
        }
        if let Some((old, old_rows)) = before {
            for row in old_rows.iter_mut() {
                row.resize(frames, 0.0);
            }
            old.block(old_rows, now, latency_ns, clock, needs);
            let both = (out.player(), old.player());
            self.over.add_old(both, old_rows, mix, channels);
            self.over.add_new(both, rows, mix, channels);
            self.over.played(frames);
        } else {
            for (c, row) in rows.iter().enumerate() {
                for (frame, x) in mix.chunks_exact_mut(channels).zip(row) {
                    frame[c] += *x;
                }
            }
        }
        s.played_ns.store(out.delay_ns(), Ordering::Relaxed);
        s.stated_ns.store(stated.total_ns(), Ordering::Relaxed);
        for (to, part) in s.parts.iter().zip(PARTS) {
            to.store(stated.part(part), Ordering::Relaxed);
        }
        if own > 0 {
            s.own_ns.fetch_max(own, Ordering::Relaxed);
        }
        if stated.total_ns() > s.top_ns.load(Ordering::Relaxed) {
            s.top_ns.store(stated.total_ns(), Ordering::Relaxed);
            for (to, part) in s.top_parts.iter().zip(PARTS) {
                to.store(stated.part(part), Ordering::Relaxed);
            }
        }
        s.card_ppm
            .store(out.drift_ppm().to_bits(), Ordering::Relaxed);
        s.found_ppm
            .store(out.player().found_ppm().to_bits(), Ordering::Relaxed);
        s.fits.store(out.restarts(), Ordering::Relaxed);
        s.moves.store(out.moves(), Ordering::Relaxed);
        let missing = (0..playing)
            .filter_map(|c| out.player().missing(c))
            .map(|m| m.missing_samples)
            .max()
            .unwrap_or(0);
        s.missing.store(missing, Ordering::Relaxed);
        let stats = out.player().stats();
        s.rises.store(stats.rises, Ordering::Relaxed);
        s.falls.store(stats.far_jumps, Ordering::Relaxed);
        s.playing.store(true, Ordering::Relaxed);
        if stated.total_ns() > 0 {
            // Last: whoever sees it finds the figures of this block. (Not while the card's
            // first calls only tell the time: an end that played before still has the
            // delay of then.)
            s.heard_anew.store(self.anew, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests;
