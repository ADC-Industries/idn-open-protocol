//! Sound cards on the sound engine's own ends (`idn-sound`): what a card takes is
//! numbered on the site's timeline and sent with its account, and what arrives with an
//! account is played by its numbers, each sample the path's delay after it was taken.

use crate::channels::TakeOver;
use crate::timed_recv::ReceiverOut;
use idn_common::sync::LockOk as _;
use idn_sound::delay::{Delay, HoldSettings, LearnSettings, NetWait, PARTS, Part};
use idn_sound::ends::{CardOut, Grade, NetIn};
use idn_sound::fit::FitSettings;
use idn_sound::moment::{Moment, Moments};
use idn_sound::needs::Needs;
use idn_sound::play::{Edge, PlaySettings};
use idn_sound::ring::ring;
use idn_sound::take::TakeSettings;
use idn_sound::time::{Account, Clock, Ns, Trip, length_ns};
use idn_sound::together::SoundEnd;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// What is allowed on top of what a path is known and found to need, in nanoseconds.
const SAFETY_NS: i64 = 300_000;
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
    /// Faults the card told of (frames lost), counted where they are told.
    faults: AtomicU64,
    /// Blocks that arrived, and their channels and rate.
    blocks: AtomicU64,
    source: [AtomicU64; 2],
    playing: AtomicBool,
    /// The card's frames a second.
    card_rate: AtomicU32,
    /// The delay of the group this sound belongs to ([`TimedIn::follow_group`]), in
    /// nanoseconds; 0: it belongs to none.
    group_ns: AtomicI64,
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
            format!(
                "sound engine: {} blocks in ({} ch {} Hz), delay {:.2} ms (wanted {:.2}: {}; most since the last \
                 look {:.2}: {}), card {:+.1} ppm ({:+.1} found, fitted {} times), missing {} samples, rises {}",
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
            )
        })
    }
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
    /// What is allowed for the network, and what its arrivals ask for, in nanoseconds.
    network_ns: Option<(i64, i64)>,
}

impl SoundEnd for TimedIn {
    fn how_taken(&self) -> Option<(bool, u64)> {
        TimedIn::how_taken(self)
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
            network_ns: None,
        }
    }

    /// How long the network is waited for ([`NetWait`]), from the next block on. Changed
    /// while it plays, the sound goes on: to a longer delay with one cross-fade, to a
    /// shorter one a little faster or in a quiet moment. The pictures shown with it are
    /// told the same ([`idn_sound::together::Together::set_wait`]).
    pub fn set_wait(&mut self, wait: NetWait) {
        self.wait = wait;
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
    /// it is heard no sooner than that after it was taken. 0: it belongs to none.
    pub fn follow_group(&self, delay_ns: i64) {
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
        let net = NetIn::new(
            rate,
            (0..channels).map(|_| ring(RING).0).collect(),
            LearnSettings {
                wait: self.wait,
                ..LearnSettings::default()
            },
            FitSettings::default(),
            TakeSettings::default(),
        );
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
        let (now, clock) = now();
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
        net.arrived(account, &channels[..used], now, clock);
        let needs = net.needs(now).with(Part::Safety, SAFETY_NS);
        self.network_ns = Some((needs.part(Part::Network), net.own_need(now)));
        let (wrote, net_anew) = (net.wrote(), net.taken_anew());
        let waits = net.waits_anew();
        if net_anew != self.net_anew {
            self.net_anew = net_anew;
            self.begin_anew();
        }
        let changed = std::mem::replace(&mut self.net_waits, waits) != waits;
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
        let (now, clock) = now();
        self.add_at(mix, channels, latency_ns, now, clock);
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
        anew |= self.last.is_some_and(|(at, on, held)| {
            let gone = if on == clock {
                now - at
            } else {
                (now - at).abs()
            };
            gone > Ns::from(held + STALL_NS)
        });
        let held = length + latency_ns.clamp(0, 1_000_000_000);
        self.last = Some((now, clock, held));
        let (out, rows) = ends.playing(plain);
        if anew {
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
        if waits_anew != self.waits_anew {
            self.waits_anew = waits_anew;
            // (The sound goes on, and goes to its new place from where it is.)
            out.hold_anew();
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
        if at_once && let Some((old, _)) = &mut before {
            old.delay_at_once();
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
        let stated = out.block(rows, now, latency_ns, clock, needs);
        // (Nothing is stated while the card's first calls only tell the time.)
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
        s.rises.store(out.player().stats().rises, Ordering::Relaxed);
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
