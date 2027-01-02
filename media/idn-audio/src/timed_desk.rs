//! A desk's sound cards on the sound engine's ends (`idn-sound`): what the input card
//! takes is numbered on the timeline and waits in rings, the desk runs each of its
//! blocks as soon as the block's samples are there, and what it puts out is played by
//! its numbers. Nothing between a card and the desk is buffered to even out two clocks:
//! the timeline leads, and each card is fitted to it once, at its own end.

use crate::channels::{Channels, FADE_NS, Numbers as Following};
use crate::kept_delays::KeptDelay;
use crate::timed::{CardPlays, Shared as Figures, TimedIn};
use crate::timed_recv::smooth;
use idn_common::fine_wait::{FineWait, Timer, Waker};
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::AudioBlock;
use idn_open_protocol::node::routing::{DelayMode, RoutePlayout};
use idn_sound::convert::Position;
use idn_sound::counted::{CountSettings, Counted};
use idn_sound::dead::DeadTold;
use idn_sound::delay::{Held, HoldSettings, LearnSettings, NetWait, Part, too_short_ms};
use idn_sound::ends::{Grade, NetIn};
use idn_sound::fit::FitSettings;
use idn_sound::play::{Edge, PlaySettings, Player};
use idn_sound::ring::ring;
use idn_sound::safety::Safety;
use idn_sound::still::{Still, StillSettings};
use idn_sound::take::TakeSettings;
use idn_sound::time::{Account, Clock, Ns, SampleNo, Trip, length_ns, sample_at, start_of};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod from_card;
use from_card::FromCard;
#[doc(hidden)]
pub use from_card::TakingEnd;

/// A ring's length in samples: a third of a second at 48 kHz.
const RING: usize = 1 << 14;
/// How long past its time a block of the input card is waited for, in nanoseconds, on top
/// of how late the card's blocks are found to come: the desk then runs without it, so one
/// late card holds up nothing else for longer.
const ALLOW_NS: i64 = 300_000;
/// An input card that gave nothing for this long is not waited for at all, in
/// nanoseconds.
const QUIET_NS: i64 = 100_000_000;
/// A network source's ring in samples up to 48 kHz: over a second, longer than any wait for
/// the network that may be set ([`NetWait::MOST_MS`]). At a higher rate, twice that.
const NET_RING: usize = 1 << 16;

/// For how long a source is new, in seconds of its sound: what its path needs is only being
/// learned, so what is missing then is how every source begins and not sound lost on the
/// way. It isn't counted as missing.
pub const FIRST_S: u32 = 2;
/// A network source that has sent nothing for this long counts as away.
const AWAY_NS: i64 = 200_000_000;
/// The desk's thread is held up by up to this now and then, in nanoseconds: its output card
/// waits for that once it was twice, as for a network. What is longer is a stop of the program.
const HICCUP_NS: i64 = 20_000_000;
/// For how long a network source must have been heard, taken the same way all along,
/// before the sources it is tied to are played as late as it is, in nanoseconds
/// ([`DeskCards::set_tie_after`]).
const TIE_AFTER_NS: i64 = 2_000_000_000;
/// The most channels of an output card for which a part of a block can be handed on
/// ([`DeskSide::play_at`]).
const MOST_ROWS: usize = 64;
/// The longest one wait, so a stop is seen soon.
const LONGEST_WAIT: Duration = Duration::from_millis(20);
/// How many network sources the desk's thread has room for from the start. For more, a
/// larger room is made where they arrive and handed to it ([`Inner::room`]).
const FIRST_ROOM: usize = 256;
/// This machine's clock on the way from the desk to its output card, where it has no name
/// ([`crate::timed::name_machine_clock`]).
const UNNAMED: u64 = 0x6465_736B_2D6F_7574;

/// One moment as this module's functions take it: read once where a call comes in, or
/// given by whoever runs a desk on pretend time.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct Moment {
    /// This machine's steady clock, in nanoseconds.
    pub mono: i64,
    /// The timeline's time, and the clock it is read from ([`crate::timed::now`]).
    pub now: Ns,
    pub clock: Clock,
}

impl Moment {
    fn here() -> Self {
        let mono = idn_open_protocol::ptp::mono_ns();
        let (now, clock) = crate::timed::now();
        Self { mono, now, clock }
    }
}

/// What is known of a block that comes without its place on the sample timeline: its
/// samples are counted here ([`idn_sound::counted`]).
#[derive(Clone, Copy, Debug)]
pub struct Unnumbered {
    /// Samples a second.
    pub rate: u32,
    /// Its source's stamp of the first sample, in nanoseconds of whatever clock the source
    /// has ([`idn_sound::counted::stamp_of`]).
    pub stamp: Option<Ns>,
    /// How much room it is given for coming late.
    pub room: FeedRoom,
}

/// How much room a source's sound is given for coming late, where the program it comes from
/// says so: it knows best how long its own threads may be held up. It takes the place of the
/// network's wait ([`DeskCards::set_net_wait`]) for that one source; its blocks, the converter
/// and the safety are added to it as ever. Figures are in milliseconds, 0 to
/// [`NetWait::MOST_MS`]; more counts as that.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FeedRoom {
    /// As the desk waits for its network sources.
    #[default]
    Desk,
    /// The same, but never less than this: what was learned falls no lower, and where more is
    /// needed the desk's wait says whether it is given.
    AtLeast(u32),
    /// Exactly this from the first block on. Nothing that was learned adds to it, and what
    /// comes later is missing where it would have played.
    Fixed(u32),
}

impl FeedRoom {
    /// The same, its figure no more than may be given.
    pub fn within(self) -> Self {
        match self {
            Self::Desk => Self::Desk,
            Self::AtLeast(ms) => Self::AtLeast(ms.min(NetWait::MOST_MS)),
            Self::Fixed(ms) => Self::Fixed(ms.min(NetWait::MOST_MS)),
        }
    }

    /// How its sound is waited for on a desk that waits as `desk` says.
    fn wait(self, desk: NetWait) -> NetWait {
        match self {
            Self::Desk | Self::AtLeast(_) => desk,
            Self::Fixed(ms) => NetWait::Fixed(i64::from(ms) * 1_000_000),
        }
    }

    /// The least that is waited whatever that gives, in nanoseconds.
    fn least_ns(self) -> i64 {
        match self {
            Self::AtLeast(ms) => i64::from(ms) * 1_000_000,
            Self::Desk | Self::Fixed(_) => 0,
        }
    }
}

/// Where a block's numbers come from.
#[derive(Clone, Copy)]
enum Numbers<'a> {
    Given(&'a Account, Option<Trip>),
    Counted(Unnumbered),
}

/// A list for the desk's thread: whoever changes it writes both copies, and the desk's
/// thread swaps the second for the one it had, which takes no memory.
struct Handed<T> {
    asked: Vec<T>,
    ready: Vec<T>,
}

impl<T: Copy + PartialEq> Handed<T> {
    fn of(list: &[T]) -> Self {
        Self {
            asked: list.to_vec(),
            ready: list.to_vec(),
        }
    }

    /// True when `list` is another than before. Not on a sound thread.
    fn set(&mut self, list: &[T]) -> bool {
        let other = self.asked.as_slice() != list;
        if other {
            self.put(list);
        }
        other
    }

    /// Hands `list` over, also where it is the same as before. Not on a sound thread.
    fn put(&mut self, list: &[T]) {
        for copy in [&mut self.asked, &mut self.ready] {
            copy.clear();
            copy.extend_from_slice(list);
        }
    }
}

/// The playing end of a source, and the rows it fills: one for each channel of its blocks.
type End = (Player, Vec<Vec<f32>>);

/// How a source reaches the desk's inputs, for the desk's thread to take. The two go
/// together: a map names the channels of one playing end.
struct Way {
    /// Which of its block's channels goes to which input of the desk.
    map: Handed<(usize, u16)>,
    /// The playing end for its channels, where they are others than before.
    made: Option<End>,
}

/// What the desk's thread no longer plays, to be let go of where memory may be freed.
struct Gone {
    sources: Vec<Playing>,
    /// Playing ends of sources whose channels are others now.
    ends: Vec<End>,
    cards: Vec<FromCard>,
    outs: Vec<(TimedIn, usize)>,
}

impl Gone {
    /// With all its room.
    fn new() -> Self {
        Self {
            sources: Vec::with_capacity(32),
            ends: Vec::with_capacity(32),
            cards: Vec::with_capacity(4),
            outs: Vec::with_capacity(4),
        }
    }

    fn is_empty(&self) -> bool {
        self.sources.is_empty()
            && self.ends.is_empty()
            && self.cards.is_empty()
            && self.outs.is_empty()
    }

    /// As much of `from` as there is room for.
    fn take_from(&mut self, from: &mut Gone) {
        fn moved<T>(from: &mut Vec<T>, to: &mut Vec<T>) {
            while has_room(to)
                && let Some(one) = from.pop()
            {
                to.push(one);
            }
        }
        moved(&mut from.sources, &mut self.sources);
        moved(&mut from.ends, &mut self.ends);
        moved(&mut from.cards, &mut self.cards);
        moved(&mut from.outs, &mut self.outs);
    }
}

/// Whether one more goes into `list` without taking memory.
fn has_room<T>(list: &Vec<T>) -> bool {
    list.len() < list.capacity()
}

/// What a desk's thread that ended was playing, for the one after it.
#[derive(Default)]
struct Left {
    card: Option<FromCard>,
    out: Option<(TimedIn, usize)>,
    net: Vec<Playing>,
    net_turn: u64,
    pairs: Vec<(u16, u16)>,
    pairs_turn: u64,
}

struct Inner {
    rate: u32,
    block: usize,
    /// How many channels the input card may give.
    inputs: usize,
    /// The desk's end of the input card opened last, for the desk's thread to take, and
    /// what that card says of its newest sound, for the state.
    card: Mutex<Option<FromCard>>,
    card_waits: AtomicBool,
    newest: Mutex<Option<Arc<from_card::Newest>>>,
    /// The desk's clock threads, the one that runs last (woken when sound comes in), and
    /// how many there were. All are kept, one for each start of the desk's clock: so a
    /// sound thread that changes to a new one is never the last to let go of the old.
    desks: Mutex<Vec<Waker>>,
    desk_turn: AtomicU64,
    /// What a desk's thread that ended left.
    left: Mutex<Option<Left>>,
    /// The output card's receiving side, when it changed: for the desk's thread to take.
    out: Mutex<Option<Option<(TimedIn, usize)>>>,
    out_changed: AtomicBool,
    /// What that card says of how it plays, for the state.
    out_figures: Mutex<Option<Arc<Figures>>>,
    /// How many outputs the desk has (0: not known before its first block).
    outs: AtomicUsize,
    /// Samples of the input card that were not there when their block ran, and blocks
    /// that ran without waiting for the card to the end.
    missing: AtomicU64,
    unwaited: AtomicU64,
    /// A fade's length in samples ([`FADE_NS`]).
    fade: usize,
    /// The sources that arrive over the network with their numbers, and a count that
    /// goes up when the list changes.
    net: Mutex<Vec<Arc<NetSource>>>,
    net_turn: AtomicU64,
    /// How many of them the desk's thread has room for once it took what is in `room`: a
    /// larger list made for it, for which it leaves its old, empty one.
    room_for: AtomicUsize,
    room: Mutex<Vec<Playing>>,
    /// How sources without numbers are counted: the hole in their stamps that is counted
    /// in, in nanoseconds.
    count_gap_ns: AtomicI64,
    /// The site's floor for the desk's network sources, in nanoseconds (0: none).
    floor_ns: AtomicI64,
    /// What is remembered of sources' paths, for those that appear from here on.
    kept: Mutex<Vec<KeptDelay>>,
    /// What the desk's thread no longer plays ([`Inner::bury`]).
    grave: Mutex<Gone>,
    /// Pairs of the desk's inputs (from 0) of which one stands in for the other, and a
    /// count that goes up when they change.
    pairs: Mutex<Handed<(u16, u16)>>,
    pairs_turn: AtomicU64,
    /// How long a network source's sound is waited for beyond what its account says.
    net_wait: Mutex<NetWait>,
    /// The share of what its path itself needs that a source is given on top, in hundredths
    /// ([`Safety`]).
    safety_pct: AtomicU32,
    /// How long nothing may come from one before that was a dead moment, in nanoseconds.
    dead_ns: AtomicI64,
    /// When the desk's thread stood still: what arrived meanwhile was not late on its way.
    still: Arc<Still>,
    /// The same for the way to the output card, without what is only a hiccup of up to
    /// [`HICCUP_NS`]. The card went on meanwhile, so against that a longer delay does help.
    stops: Arc<Still>,
    /// For how long a source must have been taken the same way before those it is tied
    /// to wait for it, in nanoseconds.
    tie_after_ns: AtomicI64,
}

impl Inner {
    /// A playing end for the `count` channels of `net`. Not on a sound thread.
    fn end_for(&self, net: &NetIn, count: usize) -> Option<End> {
        let readers = (0..count).filter_map(|c| net.reader(c)).collect();
        let settings = PlaySettings::default();
        let player = Player::new(Edge::Site, self.rate, self.rate, readers, settings)?;
        Some((player, vec![vec![0.0; self.block]; count]))
    }

    /// Makes room for `sources` on the desk's thread, where it has less. Not on a sound
    /// thread; before the list's count goes up.
    fn make_room(&self, sources: usize) {
        if sources <= self.room_for.load(Ordering::Relaxed) {
            return;
        }
        let new = Vec::with_capacity(2 * sources);
        self.room_for.store(new.capacity(), Ordering::Relaxed);
        // (What lay there is freed with the lock let go.)
        let _old = std::mem::replace(&mut *self.room.lock_ok(), new);
    }

    /// Frees what the desk's thread let go of. Not on a sound thread.
    fn bury(&self) {
        let _gone = {
            let mut grave = self.grave.lock_ok();
            if grave.is_empty() {
                return;
            }
            // (Freed with the lock let go: the desk's thread may have more to put there.)
            std::mem::replace(&mut *grave, Gone::new())
        };
    }
}

/// One source that arrives over the network, by its own numbers or counted here.
struct NetSource {
    key: String,
    /// The remembered lateness its path began with, in nanoseconds, if it did.
    from_kept_ns: Option<i64>,
    /// The receiving thread's own.
    rx: Mutex<NetRx>,
    /// Where its channels go and what plays them, and a count that goes up when either is
    /// another.
    way: Mutex<Way>,
    way_turn: AtomicU64,
    /// Sound has gone into its rings.
    live: AtomicBool,
    /// What its path needs, safety included, in nanoseconds: by itself, and with the least
    /// it is to be played at.
    own_ns: AtomicI64,
    needs_ns: AtomicI64,
    /// What of it is allowed for the network, and what would be if nothing were set
    /// ([`DeskCards::set_net_wait`]), in nanoseconds; and how often that setting changed
    /// something: the delay it holds begins anew each time.
    net_ns: AtomicI64,
    net_learned_ns: AtomicI64,
    waits_anew: AtomicU64,
    /// What of it is the safety ([`Safety`]), in nanoseconds.
    safety_ns: AtomicI64,
    /// The room it is given ([`FeedRoom`]), as its last block said.
    room: Mutex<FeedRoom>,
    /// Its network's dead moments.
    dead: DeadTold,
    /// That least is the site's latency for the desk's receiver, not its floor.
    latency_set: AtomicBool,
    /// For the state: blocks that arrived, the delay played (ns), samples that were
    /// missing (after its first moments) and times the delay had to rise.
    blocks: AtomicU64,
    played_ns: AtomicI64,
    missing: AtomicU64,
    rises: AtomicU64,
    slow_rises: AtomicU64,
    /// Its gaps: those covered to their end, and those that reached silence.
    concealed: AtomicU64,
    faded: AtomicU64,
    /// How far its time is from this machine's clock while it is not believed for it,
    /// in nanoseconds (more than 0: behind); `i64::MIN`: believed, or another clock.
    clock_off_ns: AtomicI64,
    /// While it is not believed: its time looks right again, and is watched.
    clock_looks_right: AtomicBool,
    /// While that may as well be a way here that takes long: the lateness allowed for, in
    /// nanoseconds; 0: it is the clock.
    way_or_clock_ns: AtomicI64,
    /// How its numbers are taken: 0 not known yet, 1 measured, 2 estimated, 3 not
    /// believed.
    grade: AtomicU64,
    /// The least its blocks were late by lately, in nanoseconds (`i64::MIN`: not on
    /// this machine's clock), blocks whose sound was left out for their numbers, and
    /// blocks whose sound was played beside them.
    late_least_ns: AtomicI64,
    left_out: AtomicU64,
    beside: AtomicU64,
    /// How often the way it is taken has changed: its delay begins anew each time.
    taken_anew: AtomicU64,
    /// When its last block arrived, on the machine's steady clock.
    heard_mono: AtomicI64,
    /// Since when it has been heard and taken the same way, with nothing that speaks
    /// against its numbers, on that clock.
    same_since: AtomicI64,
}

impl NetSource {
    /// Nothing has arrived from it for a while, at `mono`.
    fn away(&self, mono: i64) -> bool {
        mono - self.heard_mono.load(Ordering::Relaxed) > AWAY_NS
    }
}

struct NetRx {
    net: NetIn,
    /// For blocks that come without numbers.
    counted: Counted,
    /// Whose sound each ring holds.
    numbers: Following,
    /// How often the room it is given ([`FeedRoom`]), or the share of it that is
    /// the safety, was another than before.
    rooms_anew: u64,
    /// That share, in hundredths.
    safety_pct: u32,
}

/// A source as the desk's thread plays it.
struct Playing {
    source: Arc<NetSource>,
    end: Option<End>,
    held: Held,
    map: Vec<(usize, u16)>,
    way_turn: u64,
    /// The map before that, the end it was for where that was another, and how many samples
    /// were played since: what only the one before has fades out, what only this one has
    /// fades in ([`FADE_NS`]).
    before: Vec<(usize, u16)>,
    last: Option<End>,
    turned: usize,
    /// It is no longer on the list: how many samples of its fade out are done.
    leaving: Option<usize>,
    /// What the ends before this one had counted beyond what this one went on from.
    carried: Counts,
    /// The source's `taken_anew` and `waits_anew` as last seen.
    taken_anew: u64,
    waits_anew: u64,
    /// The first of the sources it is tied to (itself when to none), as a place in the
    /// desk's list.
    tied: usize,
    /// This block's: the delay in force for its own path, in nanoseconds (0: not
    /// played), and how it stands with those it is tied to.
    in_force: i64,
    stands: Stands,
    /// For the first of those tied to one another: the longest delay in force the others
    /// wait for, this block ([`Member::count`]).
    longest: i64,
    /// This block's: the delay it is played at. And for the first of those that are played at
    /// one delay: whether one of them leaves a longer one that turned out not to be needed
    /// ([`Held::leaves`]), and whether one did so too short a time ago.
    delay: i64,
    leaves: bool,
    rests: bool,
    /// How many samples of its first moments ([`FIRST_S`]) are still to be played, and how
    /// many were missing in them.
    first_left: i64,
    first_missing: u64,
}

/// [`Playing::turned`] of a source whose way is its first.
const SETTLED: usize = usize::MAX;

/// What was missing of a source, by the channel that was worst off.
#[derive(Clone, Copy, Default)]
struct Counts {
    missing: u64,
    concealed: u64,
    faded: u64,
}

impl Counts {
    fn of(player: &Player) -> Self {
        let mut most = Self::default();
        for m in (0..player.channels()).filter_map(|c| player.missing(c)) {
            most.missing = m.missing_samples.max(most.missing);
            most.concealed = m.concealed.max(most.concealed);
            most.faded = m.faded_out.max(most.faded);
        }
        most
    }

    fn and(self, more: Self) -> Self {
        Self {
            missing: self.missing + more.missing,
            concealed: self.concealed + more.concealed,
            faded: self.faded + more.faded,
        }
    }

    fn beyond(self, less: Self) -> Self {
        Self {
            missing: self.missing.saturating_sub(less.missing),
            concealed: self.concealed.saturating_sub(less.concealed),
            faded: self.faded.saturating_sub(less.faded),
        }
    }
}

impl Playing {
    fn new(source: Arc<NetSource>, rate: u32) -> Self {
        Self {
            end: None,
            held: Held::new(HoldSettings::default()),
            map: Vec::new(),
            way_turn: 0,
            before: Vec::new(),
            last: None,
            turned: SETTLED,
            leaving: None,
            carried: Counts::default(),
            taken_anew: source.taken_anew.load(Ordering::Acquire),
            waits_anew: source.waits_anew.load(Ordering::Acquire),
            tied: 0,
            in_force: 0,
            stands: Stands::Apart,
            longest: 0,
            delay: 0,
            leaves: false,
            rests: false,
            first_left: i64::from(FIRST_S) * i64::from(rate),
            first_missing: 0,
            source,
        }
    }

    /// Takes the way that was made for it. A new end goes on from the one there is: what
    /// both play is heard on to the sample, with its counts. On the desk's thread: lists
    /// are swapped, and no memory is taken.
    fn take(&mut self, way: &mut Way) {
        std::mem::swap(&mut self.before, &mut self.map);
        std::mem::swap(&mut self.map, &mut way.map.ready);
        self.turned = if self.end.is_some() { 0 } else { SETTLED };
        let Some(mut new) = way.made.take() else {
            return;
        };
        if let Some(old) = self.end.take() {
            new.0.go_on_from(&old.0);
            let more = Counts::of(&old.0).beyond(Counts::of(&new.0));
            self.carried = self.carried.and(more);
            self.last = Some(old);
        }
        self.end = Some(new);
    }

    /// Adds its sound of the block that begins at `first` to the desk's inputs, played
    /// `delay` ago, in nanoseconds. `fade`: a fade's length in samples.
    fn add(&mut self, first: SampleNo, delay: i64, fade: usize, planar: &mut [Vec<f32>]) {
        let Some((player, rows)) = &mut self.end else {
            return;
        };
        let at = Position::new(first, 0.0);
        player.play(at, delay, rows);
        let len = rows.first().map_or(0, Vec::len);
        let turned = self.turned;
        if turned >= fade && self.leaving.is_none() {
            for &(from, to) in &self.map {
                if let (Some(row), Some(input)) = (rows.get(from), planar.get_mut(usize::from(to)))
                {
                    for (t, x) in input.iter_mut().zip(row) {
                        *t += *x;
                    }
                }
            }
            return;
        }
        // How high the block's sample `i` is of what goes, and of all if the source does.
        let falls = |done: usize, i: usize| 1.0 - smooth(done.saturating_add(i + 1), fade);
        let stays = |i: usize| self.leaving.map_or(1.0, |done| falls(done, i));
        let mut mix = |row: Option<&Vec<f32>>, to: u16, height: &dyn Fn(usize) -> f32| {
            if let (Some(row), Some(input)) = (row, planar.get_mut(usize::from(to))) {
                for (i, (t, x)) in input.iter_mut().zip(row).enumerate() {
                    *t += *x * height(i);
                }
            }
        };
        if turned >= fade {
            for &(from, to) in &self.map {
                mix(rows.get(from), to, &stays);
            }
        } else {
            if let Some((old, its)) = &mut self.last {
                old.play(at, delay, its);
            }
            let last = self.last.as_ref();
            // Whether channel `from` of this end is channel `was` of the one before.
            let same = |from: usize, was: usize| {
                last.map_or(from == was, |(old, _)| player.shares(from, old, was))
            };
            for &(from, to) in &self.map {
                let mut before = self.before.iter();
                if before.any(|&(was, at)| at == to && same(from, was)) {
                    mix(rows.get(from), to, &stays);
                } else {
                    mix(rows.get(from), to, &|i| (1.0 - falls(turned, i)) * stays(i));
                }
            }
            let old_rows = last.map_or(&*rows, |(_, its)| its);
            for &(was, to) in &self.before {
                let mut map = self.map.iter();
                if !map.any(|&(from, at)| at == to && same(from, was)) {
                    mix(old_rows.get(was), to, &|i| falls(turned, i) * stays(i));
                }
            }
        }
        self.turned = turned.saturating_add(len);
        self.leaving = self.leaving.map(|done| done.saturating_add(len));
    }

    /// The delay it was played at in the last block, in nanoseconds (0: it was not played).
    fn played_ns(&self) -> i64 {
        self.end.as_ref().map_or(0, |(player, _)| player.delay_ns())
    }

    fn member(&self) -> Member {
        Member {
            tied: self.tied,
            in_force: self.in_force,
            stands: self.stands,
        }
    }
}

/// Whether one of the two sources feeds one input of a pair and the other the other.
fn tied(a: &[(usize, u16)], b: &[(usize, u16)], pairs: &[(u16, u16)]) -> bool {
    let feeds = |map: &[(usize, u16)], input: u16| map.iter().any(|&(_, to)| to == input);
    pairs
        .iter()
        .any(|&(x, y)| feeds(a, x) && feeds(b, y) || feeds(a, y) && feeds(b, x))
}

/// How a source stands with the sources it is tied to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stands {
    /// On its own: it is played by when its sound arrives because its clock is wrong. It
    /// has no place on the others' timeline to be lined up at, so none waits for the
    /// other.
    Apart,
    /// It waits for the others, and they do not wait for it: not yet heard for long
    /// enough to say that its time is right.
    Waits,
    /// Each waits for the other.
    Counts,
}

/// How a source stands whose numbers are taken as `grade` says ([`NetSource::grade`]),
/// and have been for `same_ns`; it counts once that is `after_ns`.
fn stands(grade: u64, same_ns: i64, after_ns: i64) -> Stands {
    match grade {
        0 | 3 => Stands::Apart,
        _ if same_ns < after_ns => Stands::Waits,
        _ => Stands::Counts,
    }
}

/// One source of the desk as those it is tied to see it.
#[derive(Clone, Copy, Debug)]
struct Member {
    /// The same for all that are tied to one another.
    tied: usize,
    /// The delay in force for its own path, in nanoseconds (0: not played).
    in_force: i64,
    stands: Stands,
}

impl Member {
    /// Its delay taken into the `longest` that those tied to it wait for.
    fn count(self, longest: &mut i64) {
        if self.stands == Stands::Counts {
            *longest = self.in_force.max(*longest);
        }
    }
}

/// The delay `one` is played at, in nanoseconds: the `longest` in force for any it waits
/// for ([`Member::count`]), and never less than its own.
///
/// What is in force is kept for each source by itself. So when one is found out, or its
/// clock is set, or it goes, the others are at once back at their own delay, and nothing
/// of its is left in theirs. Their players go there by themselves: through a quiet
/// moment or a little faster, and with one cross-fade when it is very far
/// ([`PlaySettings::most_ease_ns`]) or when a delay turned out not to be needed
/// ([`Held::leaves`]).
fn delay_of(one: Member, longest: i64) -> i64 {
    match one.stands {
        Stands::Apart => one.in_force,
        Stands::Waits | Stands::Counts => one.in_force.max(longest),
    }
}

impl NetState {
    /// Where the wait for the network is set by hand (`wait`, [`DeskCards::set_net_wait`], or
    /// a fixed [`NetState::room`]) to less than this source needs: what is waited and what it
    /// needs, in ms. That is why its sound is missing. `None`: nothing is set, or it is enough.
    pub fn wait_too_short(&self, wait: NetWait) -> Option<(f64, f64)> {
        let ns = |ms: f64| (ms * 1e6).round() as i64;
        match self.room.wait(wait) {
            NetWait::Auto => None,
            NetWait::Ceiling(_) | NetWait::Fixed(_) => {
                too_short_ms(ns(self.net_ms), ns(self.net_learned_ms))
            }
        }
    }
}

/// Whether it is this machine's clock that is off, most likely: no source that is
/// heard is believed for it, and two or more are off by the same (within
/// [`ALIKE_MS`]). One source alone cannot tell.
pub fn here_is_off(sources: &[NetState]) -> bool {
    let heard = || sources.iter().filter(|s| !s.away);
    let off: Vec<f64> = heard().filter_map(|s| s.clock_off_ms).collect();
    let least = off.iter().copied().fold(f64::INFINITY, f64::min);
    let most = off.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    off.len() >= 2 && most - least <= ALIKE_MS && !heard().any(|s| s.clock == "measured")
}

/// How far apart sources' clocks may be found and still count as off by the same, in
/// ms.
pub const ALIKE_MS: f64 = 20.0;

/// A network source's figures for the state.
#[derive(Debug, Clone, PartialEq)]
pub struct NetState {
    /// The transmitter.
    pub source: String,
    pub blocks: u64,
    /// The delay its sound is played at behind the desk's block, and the delay its path
    /// needs, in ms.
    pub delay_ms: f64,
    pub needs_ms: f64,
    /// What of that is waited for the network, and what would be if nothing were set
    /// ([`DeskCards::set_net_wait`]), in ms.
    pub net_ms: f64,
    pub net_learned_ms: f64,
    /// What of `needs_ms` is on top of what its path is known and found to need, in ms: a
    /// share of that ([`DeskCards::set_safety_pct`]), or the fixed least.
    pub safety_ms: f64,
    /// The room the program it comes from gives it.
    pub room: FeedRoom,
    /// Samples that were not there in time, but for its first two seconds
    /// ([`FIRST_S`]).
    pub missing_samples: u64,
    pub rises: u64,
    /// Rises that were moved to slowly, with no break in the sound.
    pub slow_rises: u64,
    /// The source says it is on this machine's clock, but its time is this far from
    /// it, in ms (more than 0: behind; less: ahead): it is played by when its sound
    /// arrives, as a source on a clock of its own. `None`: its time is believed.
    pub clock_off_ms: Option<f64>,
    /// With `clock_off_ms`: its time looks right again, and is watched for a while before it
    /// is believed ([`NetIn::clock_looks_right`]).
    pub clock_looks_right: bool,
    /// While it is not believed for being late, and the round trip of its connection isn't
    /// known ([`DeskCards::net_arrived`]): the lateness that was allowed for, in ms.
    /// Either its clock is wrong or its way here takes longer than that. `None`: it is its
    /// clock, or it is believed.
    pub way_or_clock_ms: Option<f64>,
    /// How far its numbers are trusted to tell the time: `measured` (on this machine's
    /// clock, taken as they are), `estimated` (another clock: by when its sound
    /// arrives), `not_believed` (see `clock_off_ms`); empty before its first block.
    pub clock: &'static str,
    /// For a source that says it is on this machine's clock: the least its blocks
    /// were late by over the last 1 to 2 seconds, in ms (less than 0: ahead). What
    /// the way here takes at least, and whatever its clock is off by: a large figure
    /// that hardly moves is a clock, not a network, and so is one that moves evenly.
    pub late_least_ms: Option<f64>,
    /// Blocks whose sound was left out for their numbers, which were far from right while
    /// the source was still believed ([`NetIn::dropped`]): this was lost.
    pub clock_left_out: u64,
    /// Blocks whose sound was played, but not where their numbers say: after a jump of them,
    /// or as they came at a time that cannot be. Nothing was lost ([`NetIn::left_out`]).
    pub clock_beside: u64,
    /// Its path began with a lateness remembered from before
    /// ([`DeskCards::set_kept`]), this much, in ms. `None`: with nothing.
    pub learned_from_kept_ms: Option<f64>,
    /// How often its network brought nothing for a while and then all of it at once, and for
    /// how long at the most, in ms: what that held up is missing, and not waited for from
    /// then on ([`DeskCards::set_dead_after`]).
    pub dead_moments: u64,
    pub longest_dead_ms: f64,
    /// Nothing has arrived from it for a while: it is silent or gone. (What isn't there
    /// meanwhile is not counted as missing once it is a pause,
    /// [`PlaySettings::pause_ns`].)
    pub away: bool,
}

/// A desk's cards on the sound engine: made once, handed to the cards' thread and to the
/// desk's clock.
#[derive(Clone)]
pub struct DeskCards(Arc<Inner>);

impl DeskCards {
    /// For a desk at `rate` Hz in blocks of `block` samples, whose input card may give
    /// up to `inputs` channels.
    pub fn new(rate: u32, block: usize, inputs: usize) -> Self {
        crate::timed::name_machine_clock();
        DeskCards(Arc::new(Inner {
            rate,
            block: block.max(1),
            inputs,
            card: Mutex::new(None),
            card_waits: AtomicBool::new(false),
            newest: Mutex::new(None),
            desks: Mutex::default(),
            desk_turn: AtomicU64::new(0),
            left: Mutex::new(None),
            out: Mutex::new(None),
            out_changed: AtomicBool::new(false),
            out_figures: Mutex::new(None),
            outs: AtomicUsize::new(0),
            missing: AtomicU64::new(0),
            unwaited: AtomicU64::new(0),
            fade: idn_sound::time::samples_up(FADE_NS, rate).max(1) as usize,
            net: Mutex::default(),
            net_turn: AtomicU64::new(0),
            room_for: AtomicUsize::new(FIRST_ROOM),
            room: Mutex::default(),
            count_gap_ns: AtomicI64::new(CountSettings::default().gap_ns),
            floor_ns: AtomicI64::new(0),
            kept: Mutex::default(),
            pairs: Mutex::new(Handed::of(&[])),
            pairs_turn: AtomicU64::new(0),
            net_wait: Mutex::default(),
            safety_pct: AtomicU32::new(Safety::USUAL_PCT),
            dead_ns: AtomicI64::new(LearnSettings::default().dead_ns),
            still: Arc::default(),
            // (It says how long a block is, not when it looks again.)
            stops: Arc::new(Still::new(StillSettings {
                least_ns: HICCUP_NS,
                ..StillSettings::default()
            })),
            tie_after_ns: AtomicI64::new(TIE_AFTER_NS),
            grave: Mutex::new(Gone::new()),
        }))
    }

    /// For a desk of `outputs` outputs: the way to its output card is then made ready for
    /// that many. (Without it, for as many as the card plays until the desk's first block
    /// has run; a card with more channels than the desk has outputs costs that block some
    /// memory.)
    pub fn with_outputs(self, outputs: usize) -> Self {
        self.0.outs.store(outputs, Ordering::Relaxed);
        self
    }

    /// With room for `sources` network sources on the desk's thread at first, not the usual
    /// number: for trying that more are taken. Before [`DeskCards::desk_side`].
    #[doc(hidden)]
    pub fn with_first_room(self, sources: usize) -> Self {
        self.0.room_for.store(sources.max(1), Ordering::Relaxed);
        self
    }

    /// Where the input card's numbered blocks go ([`crate::Capture::start_timed`]). One for
    /// each time a card is opened, asked for before: its rings are made here.
    pub fn capture_sink(&self) -> impl FnMut(&mut AudioBlock, Account, Duration) + Send + 'static {
        let mut end = self.capture_end();
        move |block, account, _age| end.block_at(block, &account, Moment::here())
    }

    /// [`DeskCards::capture_sink`] for a card on pretend time.
    #[doc(hidden)]
    pub fn capture_end(&self) -> TakingEnd {
        TakingEnd::new(self.0.clone())
    }

    /// The output card was opened (its receiving side and how many channels it plays),
    /// or closed (`None`). Makes the way to it ready: not on a sound thread.
    pub fn set_output(&self, mut out: Option<(TimedIn, usize)>) {
        let inner = &*self.0;
        inner.bury();
        if let Some((card, channels)) = &mut out {
            // (Handed on inside this program: no way that could be uneven.)
            card.set_safety(Safety::default().alone());
            let outs = match inner.outs.load(Ordering::Relaxed) {
                0 => *channels,
                outs => outs,
            };
            card.excused_by(inner.stops.clone());
            card.make_ready(inner.rate, outs.min(*channels));
        }
        *inner.out_figures.lock_ok() = out.as_ref().map(|(card, _)| card.figures());
        // (One the desk never took is freed here, with the lock let go.)
        let _unused = {
            let mut slot = inner.out.lock_ok();
            inner.out_changed.store(true, Ordering::Release);
            slot.replace(out)
        };
    }

    /// A block of `source` has arrived with its account: `channels` as they came, and
    /// `map` saying which of them goes to which input of the desk (from 0). On the
    /// source's receiving thread.
    ///
    /// With `channels` say which of the source's they are where a block holds only some
    /// ([`Channels::numbers`]): when a route is added or removed those that stay play on.
    ///
    /// `block`: its account, and the round trip of the connection it came over
    /// (`AudioIn::trip`; `None`: not known, and a fixed limit stands in for it). Sound that is
    /// always later than that by its account has a wrong clock ([`NetIn::follow_trip`]).
    ///
    /// `least_ms` is a delay the source is to have at least, from its sample's time to
    /// the desk (a site that sets its receivers' latency); more is taken when the way
    /// here needs more.
    ///
    /// True when the desk plays the source. False while it cannot yet: a source on another
    /// clock tells only the time at first, and that sound is kept until it can be placed.
    pub fn net_arrived<'a>(
        &self,
        source: &str,
        block: (&Account, Option<Trip>),
        channels: impl Into<Channels<'a>>,
        map: &[(usize, u16)],
        least_ms: Option<u32>,
    ) -> bool {
        self.net_arrived_at(source, block, channels, map, least_ms, Moment::here())
    }

    /// [`DeskCards::net_arrived`] at the moment `at`.
    #[doc(hidden)]
    pub fn net_arrived_at<'a>(
        &self,
        source: &str,
        block: (&Account, Option<Trip>),
        channels: impl Into<Channels<'a>>,
        map: &[(usize, u16)],
        least_ms: Option<u32>,
        at: Moment,
    ) -> bool {
        let numbers = Numbers::Given(block.0, block.1);
        self.came(source, numbers, channels.into(), map, least_ms, at)
    }

    /// [`DeskCards::net_arrived`] for a block that comes without an account: its samples
    /// are counted here, on a clock of the source's own, and played by those numbers from
    /// when they arrive.
    ///
    /// The [`Unnumbered::room`] of each block may be another than that of the one before: the
    /// source's delay goes there at once, as when the desk's wait is changed
    /// ([`DeskCards::set_net_wait`]). `least_ms` is no such room: the source's own blocks and
    /// the converter are in that figure.
    pub fn unnumbered_arrived<'a>(
        &self,
        source: &str,
        block: Unnumbered,
        channels: impl Into<Channels<'a>>,
        map: &[(usize, u16)],
        least_ms: Option<u32>,
    ) -> bool {
        self.unnumbered_arrived_at(source, block, channels, map, least_ms, Moment::here())
    }

    /// [`DeskCards::unnumbered_arrived`] at the moment `at`.
    #[doc(hidden)]
    pub fn unnumbered_arrived_at<'a>(
        &self,
        source: &str,
        block: Unnumbered,
        channels: impl Into<Channels<'a>>,
        map: &[(usize, u16)],
        least_ms: Option<u32>,
        at: Moment,
    ) -> bool {
        if block.rate == 0 {
            return false;
        }
        let numbers = Numbers::Counted(block);
        self.came(source, numbers, channels.into(), map, least_ms, at)
    }

    /// A block of `source` has arrived.
    fn came(
        &self,
        source: &str,
        numbers: Numbers<'_>,
        channels: Channels<'_>,
        map: &[(usize, u16)],
        least_ms: Option<u32>,
        at: Moment,
    ) -> bool {
        let Moment { mono, now, clock } = at;
        let inner = &*self.0;
        let rows = channels.rows;
        if rows.is_empty() {
            return false;
        }
        // (What the desk's thread let go of is freed here.)
        inner.bury();
        let room = match &numbers {
            Numbers::Given(..) => FeedRoom::Desk,
            Numbers::Counted(block) => block.room.within(),
        };
        let wait = room.wait(*inner.net_wait.lock_ok());
        let safety_pct = inner.safety_pct.load(Ordering::Relaxed);
        let known = {
            let list = inner.net.lock_ok();
            list.iter().find(|s| s.key == source).cloned()
        };
        let entry = match known {
            Some(entry) => entry,
            None => {
                let len = if inner.rate > 48_000 {
                    2 * NET_RING
                } else {
                    NET_RING
                };
                let writers = (0..rows.len()).map(|_| ring(len).0).collect();
                let mut net = NetIn::new(
                    inner.rate,
                    writers,
                    LearnSettings {
                        wait,
                        dead_ns: inner.dead_ns.load(Ordering::Relaxed),
                        ..LearnSettings::default()
                    },
                    FitSettings::default(),
                    TakeSettings::default(),
                );
                net.excused_by(inner.still.clone());
                let Some(end) = inner.end_for(&net, rows.len()) else {
                    return false;
                };
                // It begins with what its path was found to need before, if it is known.
                let kept = {
                    let list = inner.kept.lock_ok();
                    list.iter()
                        .find(|k| k.source == source)
                        .map(KeptDelay::start)
                };
                let kept = kept.filter(|k| net.remember(*k, now, clock));
                let entry = Arc::new(NetSource {
                    key: source.to_owned(),
                    from_kept_ns: kept.map(|k| k.late_ns),
                    rx: Mutex::new(NetRx {
                        net,
                        counted: Counted::default(),
                        numbers: Following::of(channels),
                        rooms_anew: 0,
                        safety_pct,
                    }),
                    way: Mutex::new(Way {
                        map: Handed::of(map),
                        made: Some(end),
                    }),
                    way_turn: AtomicU64::new(1),
                    live: AtomicBool::new(false),
                    own_ns: AtomicI64::new(0),
                    needs_ns: AtomicI64::new(0),
                    net_ns: AtomicI64::new(0),
                    net_learned_ns: AtomicI64::new(0),
                    waits_anew: AtomicU64::new(0),
                    safety_ns: AtomicI64::new(0),
                    room: Mutex::new(room),
                    dead: DeadTold::default(),
                    latency_set: AtomicBool::new(false),
                    blocks: AtomicU64::new(0),
                    played_ns: AtomicI64::new(0),
                    missing: AtomicU64::new(0),
                    rises: AtomicU64::new(0),
                    slow_rises: AtomicU64::new(0),
                    concealed: AtomicU64::new(0),
                    faded: AtomicU64::new(0),
                    clock_off_ns: AtomicI64::new(i64::MIN),
                    clock_looks_right: AtomicBool::new(false),
                    way_or_clock_ns: AtomicI64::new(0),
                    grade: AtomicU64::new(0),
                    late_least_ns: AtomicI64::new(i64::MIN),
                    left_out: AtomicU64::new(0),
                    beside: AtomicU64::new(0),
                    taken_anew: AtomicU64::new(0),
                    heard_mono: AtomicI64::new(0),
                    same_since: AtomicI64::new(0),
                });
                let mut list = inner.net.lock_ok();
                list.retain(|s| s.key != source);
                list.push(entry.clone());
                inner.make_room(list.len());
                inner.net_turn.fetch_add(1, Ordering::Release);
                entry
            }
        };
        entry.blocks.fetch_add(1, Ordering::Relaxed);
        let silent_ns = mono - entry.heard_mono.swap(mono, Ordering::Relaxed);
        let mut rx = entry.rx.lock_ok();
        let other = rx.numbers.follow(channels);
        if let Some(from) = &other {
            // Others than before: those that stay go on in their rings, on the same path.
            rx.net.change_channels(from);
        }
        let end = other.and_then(|_| inner.end_for(&rx.net, rows.len()));
        let _untaken = {
            let mut way = entry.way.lock_ok();
            let another = if end.is_some() {
                way.map.put(map);
                true
            } else {
                way.map.set(map)
            };
            if another {
                entry.way_turn.fetch_add(1, Ordering::Release);
            }
            // (One the desk never took is freed with the lock let go.)
            end.and_then(|end| way.made.replace(end))
        };
        rx.net.set_wait(wait, now);
        let before = std::mem::replace(&mut *entry.room.lock_ok(), room);
        let share = std::mem::replace(&mut rx.safety_pct, safety_pct);
        rx.rooms_anew += u64::from(before != room || share != safety_pct);
        let account = match numbers {
            Numbers::Given(account, trip) => {
                rx.net.follow_trip(trip, now);
                *account
            }
            Numbers::Counted(block) => {
                rx.counted.set(CountSettings {
                    gap_ns: inner.count_gap_ns.load(Ordering::Relaxed),
                    ..CountSettings::default()
                });
                let len = rows.iter().map(Vec::len).min().unwrap_or(0);
                rx.counted.account(block.stamp, block.rate, len, now)
            }
        };
        rx.net.arrived(&account, rows, now, clock);
        entry.clock_off_ns.store(
            rx.net
                .clock_off_ns()
                .map_or(i64::MIN, |ns| ns.max(i64::MIN + 1)),
            Ordering::Relaxed,
        );
        entry
            .clock_looks_right
            .store(rx.net.clock_looks_right(), Ordering::Relaxed);
        entry
            .way_or_clock_ns
            .store(rx.net.way_or_clock_ns().unwrap_or(0), Ordering::Relaxed);
        let grade = match rx.net.grade() {
            None => 0,
            Some(Grade::Measured) => 1,
            Some(Grade::Estimated) => 2,
            Some(Grade::NotBelieved { .. }) => 3,
        };
        // Taken another way, its clock set, back after a silence so long that its clock may
        // be another by now, or its numbers in question: it is judged anew. (This thread alone writes
        // these; stored before the rest, so the desk never sees the new without it.)
        let after = inner.tie_after_ns.load(Ordering::Relaxed);
        if grade != entry.grade.load(Ordering::Relaxed)
            || rx.net.taken_anew() != entry.taken_anew.load(Ordering::Relaxed)
            || silent_ns > after.max(AWAY_NS)
            || rx.net.in_question()
        {
            entry.same_since.store(mono, Ordering::Relaxed);
        }
        entry.grade.store(grade, Ordering::Release);
        entry.late_least_ns.store(
            rx.net
                .late_least_ns()
                .map_or(i64::MIN, |ns| ns.max(i64::MIN + 1)),
            Ordering::Relaxed,
        );
        let dropped = rx.net.dropped();
        entry.left_out.store(dropped, Ordering::Relaxed);
        let beside = rx.net.left_out().saturating_sub(dropped);
        entry.beside.store(beside, Ordering::Relaxed);
        let needs = rx.net.needs(now);
        let network = needs.part(Part::Network).max(room.least_ns());
        // (A latency the site set is kept as it is: no share on top makes it longer.)
        let safety = match least_ms {
            Some(ms) if ms > 0 => Safety::default().alone(),
            _ => Safety::of_pct(safety_pct),
        };
        let needs = safety.on(needs.set(Part::Network, network), wait);
        (entry.net_ns).store(needs.part(Part::Network), Ordering::Relaxed);
        (entry.safety_ns).store(needs.part(Part::Safety), Ordering::Relaxed);
        (entry.net_learned_ns).store(rx.net.own_need(now), Ordering::Relaxed);
        entry.dead.tell(rx.net.dead_moments());
        // (The latency the site set for the desk wins over its floor.)
        let least = least_ms.map_or_else(
            || inner.floor_ns.load(Ordering::Relaxed),
            |ms| i64::from(ms) * 1_000_000,
        );
        entry
            .latency_set
            .store(least_ms.is_some(), Ordering::Relaxed);
        entry.own_ns.store(needs.total_ns(), Ordering::Relaxed);
        entry
            .needs_ns
            .store(needs.total_ns().max(least), Ordering::Release);
        // (After what the path needs now: the desk begins the delay anew with that.)
        entry
            .taken_anew
            .store(rx.net.taken_anew(), Ordering::Release);
        entry
            .waits_anew
            .store(rx.net.waits_anew() + rx.rooms_anew, Ordering::Release);
        let wrote = rx.net.wrote();
        entry.live.store(wrote, Ordering::Release);
        wrote
    }

    /// What is remembered of sources' paths from before: a source that appears from here
    /// on begins with what is known of it. Not on a sound thread.
    pub fn set_kept(&self, kept: Vec<KeptDelay>) {
        let old = std::mem::replace(&mut *self.0.kept.lock_ok(), kept);
        drop(old);
    }

    /// What has been learned of the paths of the sources the desk has, at `now_s`
    /// (seconds since 1970): to be kept for another run. Only what the network was found
    /// to need: no delay the site asks for, no ceiling, and nothing of a source whose
    /// clock is not believed or of which too little was heard. Not on a sound thread.
    pub fn learned(&self, now_s: u64) -> Vec<KeptDelay> {
        self.learned_at(now_s, idn_open_protocol::ptp::mono_ns())
    }

    /// [`DeskCards::learned`] at `mono` on this machine's steady clock.
    fn learned_at(&self, now_s: u64, mono: i64) -> Vec<KeptDelay> {
        // (The list let go before a source is looked at: the desk's thread and every
        // source's take it.)
        let list = self.0.net.lock_ok().clone();
        list.iter()
            .filter_map(|s| {
                let learned = s.rx.lock_ok().net.learned()?;
                let silent_ns = mono - s.heard_mono.load(Ordering::Relaxed);
                Some(KeptDelay::new(&s.key, learned, silent_ns, now_s))
            })
            .collect()
    }

    /// `source` was connected to again: it may be another program by now, whose sound lies
    /// otherwise against its stamps. If it gives no numbers its count begins anew, unless its
    /// sound goes on without a gap ([`Counted::another_connection`]).
    pub fn net_connected(&self, source: &str) {
        let known = {
            let list = self.0.net.lock_ok();
            list.iter().find(|s| s.key == source).cloned()
        };
        if let Some(entry) = known {
            entry.rx.lock_ok().counted.another_connection();
        }
    }

    /// `source` is no longer routed to the desk.
    pub fn net_gone(&self, source: &str) {
        let inner = &*self.0;
        inner.bury();
        let mut list = inner.net.lock_ok();
        let before = list.len();
        list.retain(|s| s.key != source);
        if list.len() != before {
            inner.net_turn.fetch_add(1, Ordering::Release);
        }
    }

    /// Pairs of the desk's inputs (from 0) of which one stands in for the other when it
    /// fails. Sources that feed the two inputs of a pair are played at one delay, so the
    /// change from one to the other is no step in time. Not one whose clock is wrong,
    /// and a new one only makes the other wait once it is known to be right
    /// ([`DeskCards::set_tie_after`]).
    pub fn set_pairs(&self, pairs: &[(u16, u16)]) {
        let mut mine = self.0.pairs.lock_ok();
        if mine.set(pairs) {
            self.0.pairs_turn.fetch_add(1, Ordering::Release);
        }
    }

    /// How long a network source's sound is waited for on its way here: as long as its path
    /// has shown to need, no longer than a ceiling, or a fixed time. What takes longer (a
    /// packet sent again on a link that loses some) is missing where it would have played.
    ///
    /// Changed while a source plays, its delay goes there from its next block on: a longer
    /// one at once with a cross-fade, and so a shorter one, but no more than once in a few
    /// seconds ([`HoldSettings::leave_rest_ns`]).
    /// Not on a sound thread.
    pub fn set_net_wait(&self, wait: NetWait) {
        *self.0.net_wait.lock_ok() = wait;
    }

    /// How much a network source is given on top of what its path is known and found to need,
    /// in hundredths of that, without what the source says it added before ([`Safety::USUAL_PCT`] until set, no more than
    /// [`Safety::MOST_PCT`]; never less than 0.3 ms; 0: that alone), so a single block that is
    /// later than all before it is still in time on a long way. A wait that is set by hand
    /// ([`DeskCards::set_net_wait`], [`FeedRoom::Fixed`], a latency of the site's) is kept:
    /// with a fixed one it is 0.3 ms, and a ceiling holds for both together.
    ///
    /// Changed while a source plays, its delay goes there as when the wait is changed.
    pub fn set_safety_pct(&self, pct: u32) {
        let pct = pct.min(Safety::MOST_PCT);
        self.0.safety_pct.store(pct, Ordering::Relaxed);
    }

    /// From when on a network that brings nothing, and then all of it at once, was dead for a
    /// moment, in ms (200 until set; 0: never): what it held up is missing, and no delay is
    /// learned from it ([`LearnSettings::dead_ns`]). For sources heard for the first time from
    /// here on.
    pub fn set_dead_after(&self, ms: u32) {
        self.0
            .dead_ns
            .store(i64::from(ms) * 1_000_000, Ordering::Relaxed);
    }

    /// For how long a source must have been heard, taken the same way all along, before
    /// the sources it is tied to ([`DeskCards::set_pairs`]) are played as late as it is,
    /// in ms (2,000 until set). Until then it waits for them, and they do not for it.
    pub fn set_tie_after(&self, ms: u32) {
        self.0
            .tie_after_ns
            .store(i64::from(ms) * 1_000_000, Ordering::Relaxed);
    }

    /// How long a hole in the stamps of a source without numbers must be to be looked into,
    /// in ms (20 until set): it is counted as lost sound where its sound doesn't come after
    /// all ([`idn_sound::counted`]). Under it, stamps may jitter.
    pub fn set_count_gap(&self, ms: u32) {
        self.0
            .count_gap_ns
            .store(i64::from(ms) * 1_000_000, Ordering::Relaxed);
    }

    /// The site's floor for the desk's network sources, in ms (`None`: none): one the site
    /// set no latency for is played no sooner than that after it was taken.
    pub fn follow_floor(&self, ms: Option<u32>) {
        self.0
            .floor_ns
            .store(i64::from(ms.unwrap_or(0)) * 1_000_000, Ordering::Relaxed);
    }

    /// The most a network source needs by itself, in ms, without the site's floor. `None`
    /// while none is heard that the site set no latency for.
    pub fn need_ms(&self) -> Option<f64> {
        self.need_ms_at(idn_open_protocol::ptp::mono_ns())
    }

    fn need_ms_at(&self, mono: i64) -> Option<f64> {
        let list = self.0.net.lock_ok();
        list.iter()
            .filter(|s| !s.latency_set.load(Ordering::Relaxed) && !s.away(mono))
            .map(|s| s.own_ns.load(Ordering::Relaxed))
            .filter(|ns| *ns > 0)
            .max()
            .map(|ns| ns as f64 / 1e6)
    }

    /// How network source `source` is played and what went wrong, for the routing matrix.
    /// `None` until it has played. (Its delay is always what its path needs, the site's
    /// figure being the least of it. What it doesn't send as it pauses is not missing.)
    pub fn playout(&self, source: &str) -> Option<RoutePlayout> {
        let list = self.0.net.lock_ok();
        let s = list.iter().find(|s| s.key == source)?;
        let played_ns = s.played_ns.load(Ordering::Relaxed);
        let missing_samples = s.missing.load(Ordering::Relaxed);
        let faded_out = s.faded.load(Ordering::Relaxed);
        (played_ns > 0).then(|| RoutePlayout {
            mode: DelayMode::Auto,
            delay_ms: played_ns as f64 / 1e6,
            needs_ms: s.own_ns.load(Ordering::Relaxed) as f64 / 1e6,
            missing_samples,
            concealed: s.concealed.load(Ordering::Relaxed) + faded_out,
            concealed_ms: missing_samples as f64 * 1_000.0 / f64::from(self.0.rate),
            faded_out,
            rises: s.rises.load(Ordering::Relaxed),
            card_errors: 0,
        })
    }

    /// The network sources' figures, for the state.
    pub fn net_state(&self) -> Vec<NetState> {
        self.0.bury();
        let mono = idn_open_protocol::ptp::mono_ns();
        let list = self.0.net.lock_ok();
        list.iter()
            .map(|s| NetState {
                source: s.key.clone(),
                blocks: s.blocks.load(Ordering::Relaxed),
                delay_ms: s.played_ns.load(Ordering::Relaxed) as f64 / 1e6,
                needs_ms: s.needs_ns.load(Ordering::Relaxed) as f64 / 1e6,
                net_ms: s.net_ns.load(Ordering::Relaxed) as f64 / 1e6,
                net_learned_ms: s.net_learned_ns.load(Ordering::Relaxed) as f64 / 1e6,
                safety_ms: s.safety_ns.load(Ordering::Relaxed) as f64 / 1e6,
                room: *s.room.lock_ok(),
                missing_samples: s.missing.load(Ordering::Relaxed),
                rises: s.rises.load(Ordering::Relaxed),
                slow_rises: s.slow_rises.load(Ordering::Relaxed),
                clock_off_ms: Some(s.clock_off_ns.load(Ordering::Relaxed))
                    .filter(|ns| *ns != i64::MIN)
                    .map(|ns| ns as f64 / 1e6),
                clock_looks_right: s.clock_looks_right.load(Ordering::Relaxed),
                way_or_clock_ms: Some(s.way_or_clock_ns.load(Ordering::Relaxed))
                    .filter(|ns| *ns > 0)
                    .map(|ns| ns as f64 / 1e6),
                clock: match s.grade.load(Ordering::Relaxed) {
                    1 => Grade::Measured.name(),
                    2 => Grade::Estimated.name(),
                    3 => Grade::NotBelieved { off_ns: 0 }.name(),
                    _ => "",
                },
                late_least_ms: Some(s.late_least_ns.load(Ordering::Relaxed))
                    .filter(|ns| *ns != i64::MIN)
                    .map(|ns| ns as f64 / 1e6),
                clock_left_out: s.left_out.load(Ordering::Relaxed),
                clock_beside: s.beside.load(Ordering::Relaxed),
                learned_from_kept_ms: s.from_kept_ns.map(|ns| ns as f64 / 1e6),
                dead_moments: s.dead.now().count,
                longest_dead_ms: s.dead.now().longest_ms(),
                away: s.away(mono),
            })
            .collect()
    }

    /// The desk's side. On the desk's clock thread, which is woken from here on, before
    /// its first block: its room is made here. One at a time: a thread started after
    /// another ended goes on with what that one played.
    pub fn desk_side(&self) -> DeskSide {
        let inner = self.0.clone();
        let waits = FineWait::here();
        {
            let mut desks = inner.desks.lock_ok();
            desks.push(waits.waker());
            inner.desk_turn.fetch_add(1, Ordering::Release);
        }
        let mut left = inner.left.lock_ok().take().unwrap_or_default();
        let room = inner.room_for.load(Ordering::Relaxed);
        left.net.reserve(room.saturating_sub(left.net.len()));
        DeskSide {
            scratch: vec![0.0; inner.block],
            inner,
            base: None,
            stepped: false,
            waits,
            until: None,
            card: left.card,
            out: left.out,
            handed: None,
            net: left.net,
            net_turn: left.net_turn,
            fading: true,
            pairs: left.pairs,
            pairs_turn: left.pairs_turn,
            regroup: true,
            gone: Gone::new(),
        }
    }

    /// Holds every lock that is taken here off the sound threads while `f` runs: for trying
    /// that neither the desk's thread nor a card's callback waits for one of them.
    #[doc(hidden)]
    pub fn hold_every_lock(&self, f: impl FnOnce()) {
        let inner = &*self.0;
        let net = inner.net.lock_ok();
        let _of_sources: Vec<_> = net
            .iter()
            .map(|s| (s.rx.lock_ok(), s.way.lock_ok(), s.room.lock_ok()))
            .collect();
        let _of_cards = (
            inner.card.lock_ok(),
            inner.newest.lock_ok(),
            inner.desks.lock_ok(),
            inner.left.lock_ok(),
            inner.out.lock_ok(),
            inner.out_figures.lock_ok(),
        );
        let _others = (
            inner.pairs.lock_ok(),
            inner.grave.lock_ok(),
            inner.room.lock_ok(),
            inner.net_wait.lock_ok(),
        );
        f();
    }

    /// How fine the timed wait of the desk's clock thread is (`None`: none ran yet).
    pub fn timer(&self) -> Option<Timer> {
        self.0.desks.lock_ok().last().map(Waker::timer)
    }

    /// How long the desk waits for a block of the input card past the moment its last
    /// sample was taken, in nanoseconds: what the card's end adds and how late its blocks
    /// are found to come. 0 while the card gives nothing.
    pub fn waits_ns(&self) -> i64 {
        let card = self.0.newest.lock_ok().clone();
        card.and_then(|c| c.get())
            .map_or(0, |l| l.added_ns + l.need_ns + ALLOW_NS)
    }

    /// How the output card plays the desk's sound: the delay from a block's own time to when
    /// it is heard, played and wanted, and what went wrong. `None` while none plays.
    pub fn output(&self) -> Option<CardPlays> {
        let figures = self.0.out_figures.lock_ok().clone();
        figures.and_then(|f| f.plays())
    }

    /// Samples of the input card that were not there when their block ran, and blocks
    /// the desk ran without waiting for the card to the end.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.0.missing.load(Ordering::Relaxed),
            self.0.unwaited.load(Ordering::Relaxed),
        )
    }
}

/// One block of the desk on the timeline.
#[derive(Clone, Copy, Debug)]
pub struct Due {
    /// The number of its first sample.
    pub first: SampleNo,
    /// When it was due, on this machine's steady clock: never later than now.
    pub due_mono: i64,
    /// The numbering began again here (another clock, or its time was set).
    pub stepped: bool,
    /// How late the desk's thread was woken from the wait for it: counted from when the
    /// input card's sound for it came in or, if that is earlier, from the end of the wait
    /// (what is allowed for the card is part of the wait). Zero for a block that wasn't
    /// waited for, its time past when the desk came to it: that is the desk's own lateness.
    pub woken_late: Duration,
    clock: Clock,
    added_ns: i64,
    /// How much of that the input card adds besides the length of its own block.
    beyond_ns: i64,
    /// How many channels the input card gives (0: it gives nothing now).
    channels: usize,
}

impl Due {
    /// What the block's numbers follow, as a desk's status names it: `"site"` (the site
    /// clock), `"card"` (the sound card that leads) or `"own"` (this machine's clock).
    pub fn source(&self) -> &'static str {
        match self.clock {
            Clock::Site(_) => "site",
            c if crate::timed::leading().is_some_and(|l| l.same_as(&c)) => "card",
            _ => "own",
        }
    }

    /// The account the desk's sound of this block goes to the network with: `len` samples at
    /// `rate` that the desk's last stage holds back by `late` samples. So the sound is that of
    /// `late` samples before, and that time is part of what was added to it. `None` where this
    /// machine's clock has no name: its numbers say nothing to anybody else.
    ///
    /// Added is what is so for every block: the first sample waits for the last, and for what
    /// the input card does to its sound. Not the length of the card's own block: of a longer
    /// one the desk's later blocks wait less. So blocks that follow each other are told the
    /// same, and a sender may join them.
    pub fn account(&self, rate: u32, len: usize, late: usize) -> Option<Account> {
        if matches!(self.clock, Clock::Unlocked | Clock::Counted(_)) {
            return None;
        }
        let late = late.min(1 << 20) as i64;
        let added = length_ns(len as i64 + late, rate).saturating_add(self.beyond_ns);
        let account = Account::taken(self.first - late, rate, self.clock);
        Some(account.after(added.clamp(0, i64::from(u32::MAX)) as u32))
    }
}

/// The desk's sound as far as the output card has it.
#[derive(Clone, Copy, Debug)]
struct CardHas {
    clock: Clock,
    /// The number of the desk's next block, if none is left out.
    next: SampleNo,
    /// The number after the last sample handed on.
    to: SampleNo,
}

/// The desk's side of its cards. Lives on the desk's clock thread.
pub struct DeskSide {
    inner: Arc<Inner>,
    /// The clock the blocks are numbered by, and a block's count with its first sample.
    base: Option<(Clock, u64, SampleNo)>,
    /// The numbering began again since the last block.
    stepped: bool,
    /// The thread's timed wait.
    waits: FineWait,
    /// Until when the block looked for is waited for, on this machine's steady clock.
    /// `None`: it hasn't been waited for.
    until: Option<i64>,
    /// The input card.
    card: Option<FromCard>,
    out: Option<(TimedIn, usize)>,
    handed: Option<CardHas>,
    scratch: Vec<f32>,
    /// The network sources as last seen, and the list's count then.
    net: Vec<Playing>,
    net_turn: u64,
    /// One that is no longer on that list may still fade out.
    fading: bool,
    /// The pairs of inputs as last seen, their count then, and whether the sources
    /// must be tied anew.
    pairs: Vec<(u16, u16)>,
    pairs_turn: u64,
    regroup: bool,
    /// What is no longer played, until it can be handed back.
    gone: Gone,
}

impl DeskSide {
    /// Waits for block `k`: until the input card's samples for it are there, or their
    /// time is past. `None` once `stop` is set.
    pub fn wait(&mut self, k: u64, stop: &AtomicBool) -> Option<Due> {
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            match self.look(k, Moment::here()) {
                Ok(due) => return Some(due),
                Err(to_go) => self.waits.wait(to_go.min(LONGEST_WAIT)),
            }
        }
    }

    /// One look of [`DeskSide::wait`] at the moment `at`: block `k`, or for how long it is
    /// still to be waited for.
    #[doc(hidden)]
    pub fn look(&mut self, k: u64, at: Moment) -> Result<Due, Duration> {
        self.follow_cards();
        let (rate, bs) = (self.inner.rate, self.inner.block as i64);
        let Moment { mono, now, clock } = at;
        for still in [&self.inner.still, &self.inner.stops] {
            still.called(now, length_ns(bs, rate));
        }
        let sounding = sample_at(now, rate);
        let first = match self.base {
            Some((c, k0, n0)) if c == clock && k >= k0 => {
                let n = n0 + (k - k0) as i64 * bs;
                // Far ahead of the time (it was set back): numbered again. Behind
                // it is the desk's to make up, by leaving blocks out.
                (n - sounding <= i64::from(rate) / 4).then_some(n)
            }
            _ => None,
        };
        let first = first.unwrap_or_else(|| {
            // The block that has just ended, on a grid of whole blocks.
            let n = sounding.div_euclid(bs) * bs - bs;
            self.stepped = self.base.is_some();
            self.base = Some((clock, k, n));
            n
        });
        let end_ns = start_of(first + bs, rate);
        let latest = (self.card.as_ref())
            .and_then(|c| c.newest.get())
            .filter(|l| l.clock == clock && mono - l.at_mono < QUIET_NS);
        let added_ns = latest.map_or(0, |l| l.added_ns);
        let ready = latest.is_some_and(|l| l.end >= first + bs);
        // Until when the block is waited for, from now.
        let allow = latest.map_or(0, |l| l.added_ns + l.need_ns + ALLOW_NS);
        let to_go = (end_ns - now).clamp(-1_000_000_000, 1_000_000_000) as i64 + allow;
        if !ready && to_go > 0 {
            self.until = Some(mono + to_go);
            return Err(Duration::from_nanos(to_go as u64));
        }
        // (The card's sound wakes the desk before that time. Of several of its blocks come
        // in meanwhile only the newest is known: never more than it was.)
        let woken_late = self.until.take().map_or(0, |until| {
            let came = latest.filter(|_| ready).map_or(until, |l| l.at_mono);
            mono - until.min(came)
        });
        if !ready && latest.is_some() {
            self.inner.unwaited.fetch_add(1, Ordering::Relaxed);
        }
        // Due when its sound is expected: the end of its last sample, and what
        // the card's end adds.
        let due = mono + (to_go - allow + added_ns).min(0);
        Ok(Due {
            first,
            due_mono: due,
            stepped: std::mem::take(&mut self.stepped),
            woken_late: Duration::from_nanos(woken_late.max(0) as u64),
            clock,
            added_ns,
            beyond_ns: latest.map_or(0, |l| (l.added_ns - l.block_ns).max(0)),
            channels: latest.map_or(0, |l| l.channels),
        })
    }

    /// Adds the input card's sound of the block to `planar`, the desk's inputs: the
    /// card's first channel onto `planar[first_channel]`, and on in order.
    pub fn read(&mut self, due: &Due, planar: &mut [Vec<f32>], first_channel: usize) {
        let Some(card) = &self.card else {
            return;
        };
        let mut missing = 0;
        for (reader, to) in card
            .readers
            .iter()
            .take(due.channels)
            .zip(planar.iter_mut().skip(first_channel))
        {
            let len = to.len().min(self.scratch.len());
            let found = reader.read(due.first, &mut self.scratch[..len]);
            missing = missing.max(found.missing);
            for (t, s) in to.iter_mut().zip(&self.scratch[..len]) {
                *t += *s;
            }
        }
        if missing > 0 {
            self.inner
                .missing
                .fetch_add(missing as u64, Ordering::Relaxed);
        }
    }

    /// Adds the block's sound from the network sources to `planar`, the desk's inputs:
    /// each source's samples of that long ago that its path needs.
    pub fn read_net(&mut self, due: &Due, planar: &mut [Vec<f32>]) {
        self.follow_list();
        let inner = &*self.inner;
        let turn = inner.pairs_turn.load(Ordering::Acquire);
        if turn != self.pairs_turn
            && let Some(mut pairs) = inner.pairs.try_lock_ok()
        {
            // (Swapped, not copied: no memory is taken here.)
            std::mem::swap(&mut self.pairs, &mut pairs.ready);
            // (Counted with the lock held: this is the list's own count.)
            self.pairs_turn = inner.pairs_turn.load(Ordering::Acquire);
            self.regroup = true;
        }
        let now = start_of(due.first, inner.rate);
        let len = planar.first().map_or(0, Vec::len);
        let after = inner.tie_after_ns.load(Ordering::Relaxed);
        // What has changed of each source, and the delay in force for its own path.
        for p in &mut self.net {
            let s = &*p.source;
            p.in_force = 0;
            p.stands = Stands::Apart;
            if !s.live.load(Ordering::Acquire) {
                continue;
            }
            let waits = s.waits_anew.load(Ordering::Acquire);
            if waits != p.waits_anew {
                // The network is waited for as it is set now, or for no longer than turned out
                // to be needed: the sound goes on, and is there at once.
                p.waits_anew = waits;
                p.held.not_needed();
            }
            let anew = s.taken_anew.load(Ordering::Acquire);
            if anew != p.taken_anew {
                // Taken another way from here on (its clock is no longer believed, or
                // is again, or was set): the delay that was in force belongs to what
                // was before.
                p.taken_anew = anew;
                p.held.begin_anew();
                if let Some((player, _)) = &mut p.end {
                    player.begin_anew();
                }
            }
            // (Not before the last change is over: what goes with it still fades out.)
            if s.way_turn.load(Ordering::Acquire) != p.way_turn
                && p.turned >= inner.fade
                && p.last.is_none()
            {
                // (Another handle on it, which takes no memory: the way is locked in it.)
                let source = p.source.clone();
                if let Some(mut way) = source.way.try_lock_ok() {
                    p.take(&mut way);
                    // (Counted with the lock held: this is the way's own count.)
                    p.way_turn = source.way_turn.load(Ordering::Acquire);
                    self.regroup = true;
                }
            }
            let s = &*p.source;
            let plays = p
                .end
                .as_ref()
                .is_some_and(|(_, rows)| rows.first().is_none_or(|r| r.len() == len));
            if plays {
                // (After the looks at the two counts above: the need is no older.)
                let needs = s.needs_ns.load(Ordering::Acquire);
                if p.end.as_ref().is_some_and(|(player, _)| player.paused()) {
                    // (Nothing of it is heard: what was held is let go of.)
                    p.held.begin_anew();
                }
                p.in_force = p.held.follow(needs, now).max(1);
                let grade = s.grade.load(Ordering::Acquire);
                let same_ns = due.due_mono - s.same_since.load(Ordering::Relaxed);
                p.stands = match stands(grade, same_ns, after) {
                    // (Nobody waits for one that goes.)
                    Stands::Counts if p.leaving.is_some() => Stands::Waits,
                    stands => stands,
                };
            }
        }
        if self.regroup {
            // Sources that feed the two inputs of a pair are tied: each to the first of
            // them in the list. (Only when a source, a map or a pair changed.)
            self.regroup = false;
            for j in 0..self.net.len() {
                self.net[j].tied = j;
                for i in 0..j {
                    if tied(&self.net[i].map, &self.net[j].map, &self.pairs) {
                        let (to, from) = (self.net[i].tied, self.net[j].tied);
                        for p in &mut self.net[..=j] {
                            if p.tied == from {
                                p.tied = to;
                            }
                        }
                    }
                }
            }
        }
        // Tied sources are played at one delay, the longest in force for any of them:
        // when one stands in for the other, the sound goes on at the same place. A source
        // that is away still counts with what its path needed. (So this is a second pass:
        // it needs what the first found of all of them. The longest of each group is noted
        // at the first of it.)
        for p in &mut self.net {
            (p.longest, p.leaves, p.rests) = (0, false, false);
        }
        for i in 0..self.net.len() {
            let one = self.net[i].member();
            if let Some(first) = self.net.get_mut(one.tied) {
                one.count(&mut first.longest);
            }
        }
        for i in 0..self.net.len() {
            if self.net[i].in_force == 0 {
                continue;
            }
            let one = self.net[i].member();
            let longest = self.net.get(one.tied).map_or(0, |first| first.longest);
            let p = &mut self.net[i];
            p.delay = delay_of(one, longest);
            if one.stands == Stands::Apart {
                continue;
            }
            let leaves = p.held.is_to_leave(p.played_ns(), p.delay);
            let rests = !p.held.may_leave(now);
            if let Some(first) = self.net.get_mut(one.tied) {
                first.leaves |= leaves;
                first.rests |= rests;
            }
        }
        for i in 0..self.net.len() {
            if self.net[i].in_force == 0 {
                continue;
            }
            // (Those played at one delay leave a longer one together.)
            let one = self.net[i].member();
            let together =
                (self.net.get(one.tied)).is_some_and(|first| first.leaves && !first.rests);
            let p = &mut self.net[i];
            let at_once = if one.stands == Stands::Apart {
                p.held.leaves(p.played_ns(), p.delay, now)
            } else {
                if together {
                    p.held.left(now);
                }
                together
            };
            if at_once {
                for (player, _) in p.end.iter_mut().chain(&mut p.last) {
                    player.at_once();
                }
            }
            p.add(due.first, p.delay, inner.fade, planar);
            if p.turned >= inner.fade
                && has_room(&self.gone.ends)
                && let Some(last) = p.last.take()
            {
                self.gone.ends.push(last);
            }
            let s = &*p.source;
            let Some((player, _)) = &p.end else {
                continue;
            };
            s.played_ns.store(player.delay_ns(), Ordering::Relaxed);
            let counts = Counts::of(player).and(p.carried);
            if p.first_left > 0 {
                p.first_left -= len as i64;
                p.first_missing = counts.missing;
            }
            s.missing.store(
                counts.missing.saturating_sub(p.first_missing),
                Ordering::Relaxed,
            );
            s.concealed.store(counts.concealed, Ordering::Relaxed);
            s.faded.store(counts.faded, Ordering::Relaxed);
            s.rises.store(player.stats().rises, Ordering::Relaxed);
            s.slow_rises
                .store(player.stats().slow_rises, Ordering::Relaxed);
        }
    }

    /// Follows the list of sources when one came or went. What is new has been made ready
    /// by its receiving thread, and what is no longer on the list fades out and then goes
    /// back to be freed elsewhere: no memory is taken or given back here.
    fn follow_list(&mut self) {
        let turn = self.inner.net_turn.load(Ordering::Acquire);
        if turn == self.net_turn && !self.fading {
            return;
        }
        // (Being changed this moment, or no room for what goes back: the rest at the next
        // block.)
        let Some(list) = self.inner.net.try_lock_ok() else {
            return;
        };
        self.regroup = true;
        if list.len() > self.net.capacity()
            && let Some(mut room) = self.inner.room.try_lock_ok()
            && room.capacity() > self.net.capacity()
        {
            // (The larger list made for it, and its own left in that one's place: what is
            // moved has room there, so no memory is taken.)
            room.append(&mut self.net);
            std::mem::swap(&mut *room, &mut self.net);
        }
        let mut i = 0;
        let mut fading = false;
        while i < self.net.len() {
            let p = &mut self.net[i];
            if list.iter().any(|s| Arc::ptr_eq(s, &p.source)) {
                i += 1;
            } else if p.in_force > 0 && p.leaving.is_none_or(|done| done < self.inner.fade) {
                p.leaving = p.leaving.or(Some(0));
                fading = true;
                i += 1;
            } else if has_room(&self.gone.sources) {
                self.gone.sources.push(self.net.swap_remove(i));
            } else {
                return;
            }
        }
        // In the list's order.
        for (k, source) in list.iter().enumerate() {
            let at = self.net[k..]
                .iter()
                .position(|p| Arc::ptr_eq(&p.source, source));
            let at = match at {
                Some(at) => k + at,
                None if has_room(&self.net) => {
                    let new = Playing::new(source.clone(), self.inner.rate);
                    self.net.push(new);
                    self.net.len() - 1
                }
                None => return,
            };
            self.net.swap(k, at);
        }
        self.net_turn = turn;
        self.fading = fading;
    }

    /// Hands the block's outputs to the output card, to be played by their numbers. `late`:
    /// by how many samples the desk's last stage holds them back. When that becomes longer,
    /// what comes out of it first lies where the card has the sound already: it is not handed
    /// on again, so the numbers go on without a step. When it becomes shorter, what the
    /// stage still held is missing once.
    pub fn play(&mut self, due: &Due, out: &[Vec<f32>], late: usize) {
        self.play_at(due, out, late, Moment::here());
    }

    /// [`DeskSide::play`] at the moment `at`.
    #[doc(hidden)]
    pub fn play_at(&mut self, due: &Due, out: &[Vec<f32>], late: usize, at: Moment) {
        let inner = &*self.inner;
        inner.outs.store(out.len(), Ordering::Relaxed);
        if inner.out_changed.load(Ordering::Acquire)
            && has_room(&self.gone.outs)
            // (Being put there this moment: taken at the next block.)
            && let Some(mut changed) = inner.out.try_lock_ok()
        {
            inner.out_changed.store(false, Ordering::Relaxed);
            if let Some(new) = changed.take()
                && let Some(old) = std::mem::replace(&mut self.out, new)
            {
                self.gone.outs.push(old);
            }
        }
        let Some((card, channels)) = &mut self.out else {
            return;
        };
        if at.clock != due.clock {
            // The clock changed within this block: its numbers mean nothing on the one
            // that leads now, and the next block is numbered by that.
            return;
        }
        // (Where this machine's clock has no name of its own, one for this path: both its
        // ends are in this program, on that one clock.)
        let clock = match due.clock {
            Clock::Unlocked => Clock::Own(UNNAMED),
            named => named,
        };
        // What the desk's own last stage held back: the sound in `out` is that of `late`
        // samples before, and that time is part of what was added to it.
        let late = late.min(1 << 20) as i64;
        let added = due.added_ns + length_ns(late, self.inner.rate);
        let account = Account::taken(due.first - late, self.inner.rate, clock)
            .after(added.clamp(0, i64::from(u32::MAX)) as u32);
        let out = &out[..out.len().min(*channels)];
        let len = out.iter().map(Vec::len).min().unwrap_or(0);
        let end = account.first + len as i64;
        // (Not after blocks that were left out, or numbered anew.)
        let to = (self.handed)
            .filter(|h| h.clock == clock && h.next == due.first)
            .map_or(account.first, |h| h.to);
        self.handed = Some(CardHas {
            clock,
            next: due.first + len as i64,
            to: to.max(end),
        });
        let had = (to - account.first).clamp(0, len as i64) as usize;
        if had == 0 || out.len() > MOST_ROWS {
            card.arrived_at(&account, out, at.now, clock);
        } else if had < len {
            let mut rows: [&[f32]; MOST_ROWS] = [&[]; MOST_ROWS];
            for (row, channel) in rows.iter_mut().zip(out) {
                *row = &channel[had..];
            }
            card.arrived_at(&account.skip(had), &rows[..out.len()], at.now, clock);
        }
    }

    /// The input card opened last, once there is sound of it; and what is no longer
    /// played goes back to be freed elsewhere.
    fn follow_cards(&mut self) {
        let inner = &*self.inner;
        if inner.card_waits.load(Ordering::Acquire)
            && has_room(&self.gone.cards)
            && let Some(mut slot) = inner.card.try_lock_ok()
            && slot.as_ref().is_some_and(|c| c.newest.get().is_some())
        {
            inner.card_waits.store(false, Ordering::Relaxed);
            if let Some(new) = slot.take()
                && let Some(old) = self.card.replace(new)
            {
                self.gone.cards.push(old);
            }
        }
        if !self.gone.is_empty()
            && let Some(mut grave) = inner.grave.try_lock_ok()
        {
            grave.take_from(&mut self.gone);
        }
    }
}

impl Drop for DeskSide {
    /// The desk's thread ends (it may be started again after an error): what it plays is
    /// left for the next one, which otherwise had no card and no sources.
    fn drop(&mut self) {
        for p in &mut self.net {
            if let Some((player, _)) = &mut p.end {
                player.begin_anew();
            }
        }
        *self.inner.left.lock_ok() = Some(Left {
            card: self.card.take(),
            out: self.out.take(),
            net: std::mem::take(&mut self.net),
            net_turn: self.net_turn,
            pairs: std::mem::take(&mut self.pairs),
            pairs_turn: self.pairs_turn,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const BLOCK: usize = 64;

    /// Without an input card the desk's blocks follow one another on the timeline, each
    /// due when its last sample has sounded.
    #[test]
    fn blocks_follow_the_timeline_without_a_card() {
        let cards = DeskCards::new(RATE, BLOCK, 2);
        let mut desk = cards.desk_side();
        let stop = AtomicBool::new(false);
        let first = desk.wait(0, &stop).expect("a block");
        assert_eq!(first.first.rem_euclid(BLOCK as i64), 0, "on the grid");
        assert!(!first.stepped);
        for k in 1..20 {
            let due = desk.wait(k, &stop).expect("a block");
            assert_eq!(due.first, first.first + k as i64 * BLOCK as i64);
            let (now, _) = crate::timed::now();
            assert!(
                sample_at(now, RATE) >= due.first + BLOCK as i64,
                "not early"
            );
            assert!(due.due_mono <= idn_open_protocol::ptp::mono_ns());
        }
        stop.store(true, Ordering::Relaxed);
        assert!(desk.wait(20, &stop).is_none());
        assert_eq!(cards.counts(), (0, 0));
    }

    /// A block runs as soon as the card's samples for it are there, and reads them at
    /// their numbers onto the card's channels of the desk.
    #[test]
    fn a_block_runs_when_its_samples_have_arrived() {
        let cards = DeskCards::new(RATE, BLOCK, 2);
        let mut sink = cards.capture_sink();
        let mut desk = cards.desk_side();
        let stop = AtomicBool::new(false);
        // The card: a block's samples handed over 3 ms after the last was taken.
        let added = 3_000_000u32;
        let feeding = std::thread::spawn(move || {
            let (now, clock) = crate::timed::now();
            let begin = sample_at(now, RATE).div_euclid(BLOCK as i64) * BLOCK as i64;
            for b in 0..60i64 {
                let first = begin + b * BLOCK as i64;
                let due = start_of(first + BLOCK as i64, RATE) + i128::from(added);
                let (now, _) = crate::timed::now();
                if due > now {
                    std::thread::sleep(Duration::from_nanos((due - now) as u64));
                }
                let row: Vec<f32> = (0..BLOCK as i64).map(|i| (first + i) as f32).collect();
                let mut block = AudioBlock::new(RATE, vec![row.clone(), row]);
                let account = Account::taken(first, RATE, clock).after(added);
                sink(&mut block, account, Duration::ZERO);
            }
        });
        // (The first blocks may fall before the card's first: looked at from the 10th.)
        let mut whole = 0;
        for k in 0..40 {
            let due = desk.wait(k, &stop).expect("a block");
            let mut planar = vec![vec![0f32; BLOCK]; 3];
            desk.read(&due, &mut planar, 1);
            if k >= 10 {
                assert!(
                    planar[0].iter().all(|&v| v == 0.0),
                    "not the card's channel"
                );
                let right = (0..BLOCK).all(|i| planar[1][i] == (due.first + i as i64) as f32);
                whole += usize::from(right && planar[2] == planar[1]);
            }
        }
        feeding.join().expect("the card's thread");
        // (A test machine under load may hand a block over late: most are whole.)
        assert!(whole >= 24, "{whole} of 30 blocks whole");
    }

    /// Pretend time: `now` on the timeline and the steady clock alike.
    fn at(now: Ns) -> Moment {
        Moment {
            mono: now as i64,
            now,
            clock: Clock::Site(7),
        }
    }

    /// A thread woken after the time it asked for is told by how much; one that comes to a
    /// block after its time without having waited (the desk's own work took long) is not.
    #[test]
    fn a_late_wake_is_told_and_the_desks_own_lateness_is_not() {
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let begin = start_of(i64::from(RATE), RATE);
        assert_eq!(
            desk.look(0, at(begin)).expect("past").woken_late,
            Duration::ZERO
        );
        // Woken when it asked to be.
        let to_go = desk.look(1, at(begin)).expect_err("still to come");
        let woken = begin + to_go.as_nanos() as Ns;
        let due = desk.look(1, at(woken)).expect("its time");
        assert_eq!(due.woken_late, Duration::ZERO);
        // 3 ms after.
        let to_go = desk.look(2, at(woken)).expect_err("still to come");
        let woken = woken + to_go.as_nanos() as Ns + 3_000_000;
        let due = desk.look(2, at(woken)).expect("its time");
        assert_eq!(due.woken_late, Duration::from_millis(3));
        assert_eq!(due.due_mono, woken as i64 - 3_000_000);
        // Behind now: the next two blocks run at once, late but not woken late.
        for k in [3, 4] {
            let due = desk.look(k, at(woken)).expect("past");
            assert!(due.due_mono < woken as i64, "block {k}");
            assert_eq!(due.woken_late, Duration::ZERO, "block {k}");
        }
        assert!(desk.look(5, at(woken)).is_err(), "on time again");
    }

    /// With an input card the desk waits on purpose past a block's time: for its sound, and
    /// without it to the end of what is allowed. Only what comes after that is a late wake.
    #[test]
    fn waiting_for_the_card_is_no_late_wake() {
        const ADDED: u32 = 1_000_000;
        let cards = DeskCards::new(RATE, BLOCK, 1);
        let mut card = cards.capture_end();
        let mut desk = cards.desk_side();
        let first = |b: i64| i64::from(RATE) + b * BLOCK as i64;
        // When the sound of block `b` is expected, and the card giving it at `now`.
        let expected = |b: i64| start_of(first(b + 1), RATE) + Ns::from(ADDED);
        let mut give = |b: i64, now: Ns| {
            let account = Account::taken(first(b), RATE, Clock::Site(7)).after(ADDED);
            let block = AudioBlock::new(RATE, vec![vec![0.5; BLOCK]]);
            card.block_at(&block, &account, at(now));
        };
        give(0, expected(0));
        let due = desk.look(0, at(expected(0))).expect("its sound is there");
        assert_eq!((due.first, due.woken_late), (first(0), Duration::ZERO));
        // Its sound comes 0.2 ms late, and wakes the desk 20 µs after.
        assert!(desk.look(1, at(expected(0))).is_err());
        let came = expected(1) + 200_000;
        give(1, came);
        let due = desk.look(1, at(came + 20_000)).expect("its sound");
        assert_eq!(due.woken_late, Duration::from_micros(20));
        // No sound: waited for as long as is allowed, and run then.
        let now = came + 20_000;
        let to_go = desk.look(2, at(now)).expect_err("waited for");
        let now = now + to_go.as_nanos() as Ns;
        let due = desk.look(2, at(now)).expect("run without it");
        assert!(due.due_mono <= now as i64 - ALLOW_NS, "after its time");
        assert_eq!(due.woken_late, Duration::ZERO);
        // The same, woken 3 ms after the end of that.
        let to_go = desk.look(3, at(now)).expect_err("waited for");
        let now = now + to_go.as_nanos() as Ns + 3_000_000;
        let due = desk.look(3, at(now)).expect("run without it");
        assert_eq!(due.woken_late, Duration::from_millis(3));
        // The sound comes in time, and the thread runs 3 ms after it.
        for k in [4, 5] {
            let due = desk.look(k, at(now)).expect("past");
            assert_eq!(due.woken_late, Duration::ZERO, "block {k}");
        }
        assert!(desk.look(6, at(now)).is_err());
        let came = now + 100_000;
        give(6, came);
        let due = desk.look(6, at(came + 3_000_000)).expect("its sound");
        assert_eq!(due.woken_late, Duration::from_millis(3));
    }

    /// What the desk's blocks go to the network with: numbers that go on from block to block,
    /// and a time added that makes them as old as they are when they are due. What the last
    /// stage holds back is in both. Another clock has its own name and numbers, and one
    /// without a name gives none.
    #[test]
    fn a_block_goes_out_with_its_own_numbers() {
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let sample = length_ns(1, RATE);
        let end = |k: u64| start_of(48_000_000 + (k as i64 + 1) * BLOCK as i64, RATE);
        let mut next: Option<Account> = None;
        for k in 0..200 {
            // (From the 100th on the last stage looks ahead for a millisecond.)
            let late = if k < 100 { 0 } else { 48 };
            // A little later than it was due, now and then.
            let now = end(k) + Ns::from(k % 3) * 200_000;
            let due = desk.look(k, at(now)).expect("its time has come");
            let account = due.account(RATE, BLOCK, late).expect("a named clock");
            assert_eq!((account.clock, account.rate), (Clock::Site(7), RATE));
            assert_eq!(account.first, due.first - late as i64, "block {k}");
            // (Pretend time: the steady clock shows the timeline's time.)
            let off = account.earliest() - Ns::from(due.due_mono);
            assert!(off.abs() <= Ns::from(sample), "block {k}: {off} ns");
            if k != 100 {
                assert!(next.is_none_or(|n| n == account), "block {k}");
            }
            next = Some(account.skip(BLOCK));
        }
        let on = |clock| Moment {
            clock,
            ..at(end(200) + 3_000_000_000)
        };
        let due = desk.look(200, on(Clock::Site(8))).expect("its time");
        let account = due.account(RATE, BLOCK, 0).expect("a named clock");
        assert_eq!(account.clock, Clock::Site(8));
        assert!((account.earliest() - end(200) - 3_000_000_000).abs() < 2_000_000);
        let due = desk.look(201, on(Clock::Unlocked)).expect("its time");
        assert_eq!(due.account(RATE, BLOCK, 0), None);
    }

    /// With an input card whose blocks are longer than the desk's: what the card adds besides
    /// its block's length is in every block's added time, the same in each, and none says it
    /// was there later than it was.
    #[test]
    fn what_the_input_card_adds_goes_out_with_the_blocks() {
        const LEN: i64 = 4 * BLOCK as i64;
        const MORE_NS: i64 = 1_000_000;
        let cards = DeskCards::new(RATE, BLOCK, 1);
        let mut card = cards.capture_end();
        let mut desk = cards.desk_side();
        let (mut k, mut next) = (0, None::<Account>);
        for b in 0..50i64 {
            let first = 48_000_000 + b * LEN;
            let added = length_ns(LEN, RATE) + MORE_NS;
            let account = Account::taken(first, RATE, Clock::Site(7)).after(added as u32);
            let now = account.earliest();
            let block = AudioBlock::new(RATE, vec![vec![0.5; LEN as usize]]);
            card.block_at(&block, &account, at(now));
            while let Ok(due) = desk.look(k, at(now)) {
                let account = due.account(RATE, BLOCK, 0).expect("a named clock");
                let block_ns = length_ns(BLOCK as i64, RATE);
                assert_eq!(i64::from(account.added_ns), block_ns + MORE_NS);
                assert!(next.is_none_or(|n| n == account), "block {k}");
                // (To the rounding of the three lengths.)
                assert!(account.earliest() <= now + 3, "block {k}");
                next = Some(account.skip(BLOCK));
                k += 1;
            }
        }
        assert!(k >= 49 * 4, "{k} blocks");
    }

    /// Three seconds of a desk's blocks on another desk in pretend time, each half a
    /// millisecond on its way, with the accounts they go out with or (`numbered` false)
    /// without; the other desk on the clock `here`. Gives the source's figures and the last
    /// of its sound. Half-way the sending desk's last stage is switched on.
    fn from_a_desk(numbered: bool, here: Clock) -> (NetState, Vec<f32>) {
        let (sending, taking) = (
            DeskCards::new(RATE, BLOCK, 0),
            DeskCards::new(RATE, BLOCK, 0),
        );
        let (mut sends, mut takes) = (sending.desk_side(), taking.desk_side());
        let blocks = 3 * u64::from(RATE) / BLOCK as u64;
        let mut heard = Vec::new();
        for k in 0..blocks {
            let now = start_of(48_000_000 + (k as i64 + 1) * BLOCK as i64, RATE);
            let there = |now| Moment {
                clock: here,
                ..at(now)
            };
            let due = takes.look(k, there(now)).expect("its time has come");
            let mut planar = vec![vec![0f32; BLOCK]];
            takes.read_net(&due, &mut planar);
            heard = planar.remove(0);
            let due = sends.look(k, at(now)).expect("its time has come");
            let late = if k < blocks / 2 { 0 } else { 48 };
            let account = due.account(RATE, BLOCK, late).filter(|_| numbered);
            let (row, comes) = ([vec![0.5; BLOCK]], there(now + 500_000));
            match &account {
                Some(a) => {
                    taking.net_arrived_at("FOH (desk)", (a, None), &row, &[(0, 0)], None, comes)
                }
                None => {
                    let block = Unnumbered {
                        rate: RATE,
                        stamp: None,
                        room: FeedRoom::Desk,
                    };
                    taking.unnumbered_arrived_at("FOH (desk)", block, &row, &[(0, 0)], None, comes)
                }
            };
        }
        (taking.net_state().remove(0), heard)
    }

    /// A desk's sound at another desk of the site is played by its numbers, and sooner than
    /// sound that has none; also after the sending desk's last stage was switched on. On
    /// another clock it is placed by when it arrives, as any source of another clock.
    #[test]
    fn a_desk_s_sound_is_measured_at_another_desk() {
        let (numbered, heard) = from_a_desk(true, Clock::Site(7));
        assert_eq!(numbered.clock, "measured");
        assert_eq!((numbered.clock_off_ms, numbered.clock_left_out), (None, 0));
        assert!(heard.iter().all(|v| *v == 0.5), "{heard:?}");
        let (counted, _) = from_a_desk(false, Clock::Site(7));
        assert_eq!(counted.clock, "estimated");
        assert!(
            numbered.delay_ms + 5.0 < counted.delay_ms,
            "{} ms with numbers, {} without",
            numbered.delay_ms,
            counted.delay_ms
        );
        let (elsewhere, heard) = from_a_desk(true, Clock::Site(8));
        assert_eq!(elsewhere.clock, "estimated");
        assert!(heard.iter().all(|v| (v - 0.5).abs() < 0.01), "{heard:?}");
    }

    /// A source that arrives over the network with its numbers is played by them: each
    /// of the desk's blocks holds the source's samples of one steady delay ago, on the
    /// inputs its map names.
    #[test]
    fn a_network_source_is_played_by_its_numbers() {
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let stop = AtomicBool::new(false);
        let feeder = cards.clone();
        let feeding = std::thread::spawn(move || {
            let (now, clock) = crate::timed::now();
            let begin = sample_at(now, RATE).div_euclid(BLOCK as i64) * BLOCK as i64;
            for b in 0..120i64 {
                let first = begin + b * BLOCK as i64;
                // Handed over when its last sample has been taken.
                let due = start_of(first + BLOCK as i64, RATE);
                let (now, _) = crate::timed::now();
                if due > now {
                    std::thread::sleep(Duration::from_nanos((due - now) as u64));
                }
                // (Small figures: a sample's number modulo 4096, exact in an f32.)
                let row: Vec<f32> = (0..BLOCK as i64)
                    .map(|i| (first + i).rem_euclid(4096) as f32)
                    .collect();
                let account = Account::taken(first, RATE, clock).after(1_333_333);
                let other = vec![0.0; BLOCK];
                feeder.net_arrived(
                    "HOST (mic)",
                    (&account, None),
                    &[row, other],
                    &[(0, 2)],
                    None,
                );
            }
        });
        let mut delays = Vec::new();
        for k in 0..90 {
            let due = desk.wait(k, &stop).expect("a block");
            let mut planar = vec![vec![0f32; BLOCK]; 3];
            desk.read_net(&due, &mut planar);
            assert!(planar[0].iter().chain(&planar[1]).all(|&v| v == 0.0));
            if k >= 60 {
                let p = &planar[2];
                let in_step = p
                    .windows(2)
                    .all(|w| (w[1] - w[0]).rem_euclid(4096.0) == 1.0);
                if in_step {
                    let behind = (due.first.rem_euclid(4096) as f32 - p[0]).rem_euclid(4096.0);
                    delays.push(behind as i64);
                }
            }
        }
        feeding.join().expect("the source's thread");
        // (A test machine under load may hand a block over late: most are whole.)
        assert!(delays.len() >= 20, "{} of 30 blocks whole", delays.len());
        let (least, most) = (delays.iter().min().unwrap(), delays.iter().max().unwrap());
        // Its block, what is allowed at the start (2 ms) and the safety: 3.6 ms and what
        // the machine added, and steady.
        assert!((150..1_500).contains(least), "{least} samples behind");
        assert!(most - least <= 48, "{least} to {most} samples behind");
        let state = cards.net_state();
        assert_eq!(state.len(), 1);
        assert_eq!(state[0].source, "HOST (mic)");
        cards.net_gone("HOST (mic)");
        assert!(cards.net_state().is_empty());
    }

    /// Two sources on the two inputs of a pair are played at one delay, the longer of
    /// the two; a third one keeps its own.
    #[test]
    fn sources_of_a_pair_are_played_at_one_delay() {
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_pairs(&[(0, 1)]);
        // (Tied at once: how long that takes is tried below.)
        cards.set_tie_after(0);
        let mut desk = cards.desk_side();
        let stop = AtomicBool::new(false);
        let feeder = cards.clone();
        let feeding = std::thread::spawn(move || {
            let (now, clock) = crate::timed::now();
            let begin = sample_at(now, RATE).div_euclid(BLOCK as i64) * BLOCK as i64;
            for b in 0..60i64 {
                let first = begin + b * BLOCK as i64;
                let due = start_of(first + BLOCK as i64, RATE);
                let (now, _) = crate::timed::now();
                if due > now {
                    std::thread::sleep(Duration::from_nanos((due - now) as u64));
                }
                let account = Account::taken(first, RATE, clock).after(1_333_333);
                let row = [vec![0.5; BLOCK]];
                feeder.net_arrived("A", (&account, None), &row, &[(0, 0)], None);
                feeder.net_arrived("B", (&account, None), &row, &[(0, 1)], Some(30));
                feeder.net_arrived("C", (&account, None), &row, &[(0, 2)], None);
            }
        });
        for k in 0..45 {
            let due = desk.wait(k, &stop).expect("a block");
            let mut planar = vec![vec![0f32; BLOCK]; 3];
            desk.read_net(&due, &mut planar);
        }
        feeding.join().expect("the sources' thread");
        let state = cards.net_state();
        let delay = |name: &str| {
            let s = state.iter().find(|s| s.source == name).expect("the source");
            s.delay_ms
        };
        assert_eq!(delay("A"), delay("B"));
        assert!((30.0..30.1).contains(&delay("B")), "{} ms", delay("B"));
        assert!(delay("C") < 25.0, "{} ms", delay("C"));
    }

    /// A source that is to have a delay at least is played that late, though its way
    /// here needs far less.
    #[test]
    fn a_network_source_is_played_no_sooner_than_it_is_to_be() {
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let stop = AtomicBool::new(false);
        let feeder = cards.clone();
        let feeding = std::thread::spawn(move || {
            let (now, clock) = crate::timed::now();
            let begin = sample_at(now, RATE).div_euclid(BLOCK as i64) * BLOCK as i64;
            for b in 0..60i64 {
                let first = begin + b * BLOCK as i64;
                let due = start_of(first + BLOCK as i64, RATE);
                let (now, _) = crate::timed::now();
                if due > now {
                    std::thread::sleep(Duration::from_nanos((due - now) as u64));
                }
                let account = Account::taken(first, RATE, clock).after(1_333_333);
                feeder.net_arrived(
                    "HOST (mic)",
                    (&account, None),
                    &[vec![0.5; BLOCK]],
                    &[(0, 0)],
                    Some(40),
                );
            }
        });
        for k in 0..45 {
            let due = desk.wait(k, &stop).expect("a block");
            let mut planar = vec![vec![0f32; BLOCK]; 1];
            desk.read_net(&due, &mut planar);
        }
        feeding.join().expect("the source's thread");
        let state = cards.net_state();
        assert_eq!(state.len(), 1);
        assert!(
            (40.0..40.1).contains(&state[0].delay_ms),
            "{} ms",
            state[0].delay_ms
        );
        assert_eq!(state[0].needs_ms, 40.0);
        // For the routing matrix: played so, and what its way needs by itself.
        let p = cards.playout("HOST (mic)").expect("it plays");
        assert!((40.0..40.1).contains(&p.delay_ms), "{p:?}");
        assert!(p.needs_ms > 0.0 && p.needs_ms < 40.0, "{p:?}");
    }

    /// A source whose sound takes 30 ms on its way is waited for that long, also while the
    /// desk has not asked for a block yet; with a ceiling on the wait, no longer than the
    /// ceiling.
    #[test]
    fn a_ceiling_on_the_wait_keeps_a_late_sources_delay_under_it() {
        const MS: i64 = 1_000_000;
        let needs = |wait: NetWait| {
            let cards = DeskCards::new(RATE, BLOCK, 0);
            cards.set_net_wait(wait);
            // (But the first block: if none came within the ceiling, or too many later than
            // it, the source would be played by its arrivals. All in one second: in the first
            // two of a path the less late one counts.)
            feed(&cards, 1_000, 15, |b| if b == 0 { 0 } else { 30 * MS });
            cards.0.net.lock_ok()[0].needs_ns.load(Ordering::Relaxed) as f64 / 1e6
        };
        let (open, held) = (needs(NetWait::Auto), needs(NetWait::Ceiling(10 * MS)));
        // (The way, or the ceiling, with the source's own block of 5 ms and the safety: a
        // twentieth of the way that is learned.)
        assert!((36.0..37.0).contains(&open), "{open} ms");
        assert!((15.0..16.0).contains(&held), "{held} ms");
    }

    /// Feeds `cards` a source in pretend time from second `from_s` on: `blocks` blocks of
    /// 5 ms, block `b` arriving `late_ns(b)` after its last sample was taken, or right
    /// after the one before it. Gives the number after its last sample and when that
    /// block arrived.
    fn feed(
        cards: &DeskCards,
        from_s: i64,
        blocks: i64,
        late_ns: impl Fn(i64) -> i64,
    ) -> (SampleNo, i64) {
        const LEN: i64 = 240;
        let clock = Clock::Site(7);
        let (mut end, mut now) = (0, 0);
        for b in 0..blocks {
            let first = from_s * i64::from(RATE) + b * LEN;
            end = first + LEN;
            now = now.max(start_of(end, RATE) + i128::from(late_ns(b)));
            let account = Account::taken(first, RATE, clock).after(5_000_000);
            let at = Moment {
                now,
                clock,
                mono: now as i64,
            };
            let row = [vec![0.5; LEN as usize]];
            cards.net_arrived_at("HOST (far)", (&account, None), &row, &[(0, 0)], None, at);
        }
        (end, now as i64)
    }

    /// Nothing comes in for 60 ms, three times, and then all of it. If the whole program stood
    /// still, the desk's thread too, the source's path needs no more than before; if it was the
    /// network, that is learned.
    #[test]
    fn a_program_that_stands_still_is_no_slow_network() {
        const LEN: i64 = 240;
        for (program, learned_ms) in [(true, 1.0), (false, 60.0)] {
            let cards = DeskCards::new(RATE, BLOCK, 0);
            let mut desk = cards.desk_side();
            let (mut k, mut b) = (0u64, 0i64);
            for ms in 0..20_000i64 {
                let stands = [6_000, 10_000, 14_000]
                    .iter()
                    .any(|s| (*s..*s + 60).contains(&ms));
                let now = at(Ns::from(100_000 + ms) * 1_000_000);
                while !(stands && program) && desk.look(k, now).is_ok() {
                    k += 1;
                }
                // (Each block of 5 ms comes 1 ms after its end.)
                while !stands && (b + 1) * 5 < ms {
                    let first = 100 * i64::from(RATE) + b * LEN;
                    let account = Account::taken(first, RATE, now.clock).after(5_000_000);
                    let row = [vec![0.5; LEN as usize]];
                    let map = [(0, 0)];
                    cards.net_arrived_at("HOST (mic)", (&account, None), &row, &map, None, now);
                    b += 1;
                }
            }
            let learned = cards.net_state()[0].net_learned_ms;
            assert!((learned - learned_ms).abs() < 0.01, "{program}: {learned}");
        }
    }

    /// Nothing comes from a source for 0.7 s, twice. Where its numbers have jumped it had
    /// paused: nothing is missing, and nothing learned. Where they go on, the network had
    /// stopped: what was due is missing each time, and the state counts the dead moments. The
    /// delay is as short as before; only where that is turned off is the way taken to be so
    /// long after the second time.
    #[test]
    fn a_dead_network_is_told_from_a_pause_by_the_numbers() {
        const LEN: i64 = 240;
        for (pauses, learns) in [(true, false), (false, false), (false, true)] {
            let cards = DeskCards::new(RATE, BLOCK, 0);
            if learns {
                cards.set_dead_after(0);
            }
            let mut desk = cards.desk_side();
            let (mut k, mut b, mut first_time) = (0u64, 0i64, 0);
            for ms in 0..12_000i64 {
                let quiet = (4_000..4_700).contains(&ms) || (8_000..8_700).contains(&ms);
                let now = at(Ns::from(100_000 + ms) * 1_000_000);
                while let Ok(due) = desk.look(k, now) {
                    desk.read_net(&due, &mut [vec![0f32; BLOCK]]);
                    k += 1;
                }
                // (Each block of 5 ms comes 1 ms after its end.)
                while (pauses || !quiet) && (b + 1) * 5 < ms {
                    let first = 100 * i64::from(RATE) + b * LEN;
                    let account = Account::taken(first, RATE, now.clock).after(5_000_000);
                    let row = [vec![0.5; LEN as usize]];
                    let map = [(0, 0)];
                    if !quiet {
                        let from = (&account, None);
                        cards.net_arrived_at("HOST (mic)", from, &row, &map, None, now);
                    }
                    b += 1;
                }
                if ms == 7_900 {
                    let state = cards.net_state().remove(0);
                    assert!(state.delay_ms < 20.0, "after one time: {state:?}");
                    first_time = state.missing_samples;
                }
            }
            let state = cards.net_state().remove(0);
            if !learns {
                assert!((state.net_learned_ms - 1.0).abs() < 0.01, "{state:?}");
                assert!(state.delay_ms < 20.0, "{state:?}");
            }
            let (moments, longest_ms) = (state.dead_moments, state.longest_dead_ms);
            if pauses || learns {
                assert_eq!((moments, longest_ms), (0, 0.0));
            } else {
                assert_eq!(moments, 2);
                assert!((700.0..=710.0).contains(&longest_ms), "{longest_ms} ms");
            }
            if pauses {
                assert_eq!(state.missing_samples, 0);
            } else {
                // (Without what was still to be played as the network stopped.)
                assert!((31_000..=33_600).contains(&first_time), "{first_time}");
                let second_time = state.missing_samples - first_time;
                assert!((31_000..=33_600).contains(&second_time), "{state:?}");
            }
            if learns {
                // (And a twentieth on top.)
                assert!((725.0..756.0).contains(&state.delay_ms), "{state:?}");
                let learned = state.net_learned_ms;
                assert!((690.0..710.0).contains(&learned), "{learned} ms");
            }
        }
    }

    /// The input card's sound comes 60 ms late, three times. Where the whole program stood
    /// still, the desk waits for the card no longer than before; where the card alone did, it
    /// does.
    #[test]
    fn a_program_that_stands_still_is_no_slow_input_card() {
        const LEN: i64 = 240;
        const MS: i64 = 1_000_000;
        for program in [true, false] {
            let cards = DeskCards::new(RATE, LEN as usize, 1);
            let mut card = cards.capture_end();
            let mut desk = cards.desk_side();
            let base = 100 * i64::from(RATE);
            let (mut k, mut b, mut usual) = (0u64, 0i64, 0);
            for t in 0..20_000i64 {
                let mut stands = [6_000, 10_000, 14_000].iter().map(|s| *s..*s + 60);
                let stands = stands.any(|s| s.contains(&t));
                let now = at(start_of(base, RATE) + Ns::from(t * MS));
                while !(stands && program) && desk.look(k, now).is_ok() {
                    k += 1;
                }
                // (Each block of 5 ms comes 1 ms after its end.)
                while !stands && (b + 1) * 5 < t {
                    let account =
                        Account::taken(base + b * LEN, RATE, now.clock).after(5 * MS as u32);
                    let block = AudioBlock::new(RATE, vec![vec![0.5; LEN as usize]]);
                    card.block_at(&block, &account, now);
                    b += 1;
                }
                if t == 5_990 {
                    usual = cards.waits_ns();
                }
            }
            let more = cards.waits_ns() - usual;
            if program {
                assert!(more.abs() < MS / 10, "its own stop: {more} ns more");
            } else {
                assert!(
                    (50 * MS..65 * MS).contains(&more),
                    "the card's: {more} ns more"
                );
            }
        }
    }

    /// Whom a stop holds up in [`held_up`].
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Stops {
        /// The whole program: the desk's thread, the source's and the card's, whose buffer
        /// runs empty.
        Program,
        /// The desk's thread alone.
        Desk,
    }

    /// A desk with a network source and an output card, held up three times for `long` ms.
    /// The sound's level says when it was taken: from half a second after each time on it is
    /// heard as long after that as before the first (within 2 ms), the state says so of both
    /// halves of the way, and nothing is learned from it.
    fn held_up(who: Stops, long: i64) {
        const LEN: i64 = 240;
        const MS: i128 = 1_000_000;
        const BASE: i64 = 48_000_000;
        // (40 s of sound rise to full height.)
        const RISE: f64 = 1.0 / (40.0 * 48_000.0);
        let what = format!("{who:?}, {long} ms");
        let stands = [6_000, 10_000, 14_000];
        let cards = DeskCards::new(RATE, LEN as usize, 0);
        let (end, mut card) = crate::timed::ends(RATE, 1);
        cards.set_output(Some((end, 1)));
        let mut desk = cards.desk_side();
        let (mut k, mut b) = (0u64, 0i64);
        // When the card's next block is heard, ms.
        let mut heard = 10i64;
        let mut usual: Option<(f64, NetState, CardPlays)> = None;
        for t in 0..20_000i64 {
            let stands_still = stands.iter().any(|s| (*s..*s + long).contains(&t));
            if stands_still && who == Stops::Program {
                continue;
            }
            let now = at(start_of(BASE, RATE) + i128::from(t) * MS);
            // (A buffer of two blocks, that says it holds less once it has run empty.)
            let ran_empty = who == Stops::Program && stands.iter().any(|s| *s + long == t);
            let says: &[i64] = if ran_empty {
                card.card_fault();
                heard = t + 5;
                &[0, 5]
            } else if heard - 10 == t {
                &[10]
            } else {
                &[]
            };
            let since = stands.iter().map(|s| t - s - long).filter(|s| *s >= 0);
            let settled = since.min().map_or(t >= 5_000, |since| since >= 500);
            for held in says {
                let mut mix = vec![0f32; LEN as usize];
                card.add_at(&mut mix, 1, held * 1_000_000, now.now, now.clock);
                let taken = f64::from(mix[0]) / RISE / 48.0;
                let age = heard as f64 - taken;
                heard += 5;
                if !settled || stands_still {
                    continue;
                }
                let lane = cards.net_state().remove(0);
                let plays = cards.output().expect("the card plays");
                let (first, first_lane, first_plays) =
                    usual.get_or_insert_with(|| (age, lane.clone(), plays));
                let off = [
                    age - *first,
                    lane.delay_ms - first_lane.delay_ms,
                    plays.delay_ms - first_plays.delay_ms,
                    plays.delay_ms - plays.wanted_ms,
                ];
                assert!(
                    off.iter().all(|x| x.abs() < 2.0),
                    "{what}, at {t} ms: {off:?}"
                );
            }
            // As the desk's clock does: far behind, it leaves blocks out.
            while !stands_still && let Ok(due) = desk.look(k, now) {
                let behind = now.mono - due.due_mono;
                if behind > 50_000_000 {
                    k += (behind / 5_000_000) as u64;
                    continue;
                }
                let mut planar = vec![vec![0f32; LEN as usize]];
                desk.read_net(&due, &mut planar);
                desk.play_at(&due, &planar, 0, now);
                k += 1;
            }
            // (Each block of 5 ms comes 1 ms after its end.)
            while (b + 1) * 5 < t {
                let first = BASE + b * LEN;
                let account = Account::taken(first, RATE, now.clock).after(5_000_000);
                let level = |i: i64| ((b * LEN + i) as f64 * RISE) as f32;
                let row = [(0..LEN).map(level).collect::<Vec<f32>>()];
                cards.net_arrived_at("HOST (mic)", (&account, None), &row, &[(0, 0)], None, now);
                b += 1;
            }
        }
        let learned = cards.net_state()[0].net_learned_ms;
        assert!((learned - 1.0).abs() < 0.01, "{what}: {learned} ms");
        let plays = cards.output().expect("the card plays");
        let faults = if who == Stops::Program { 3 } else { 0 };
        assert_eq!((plays.faults, plays.stalls), (faults, 0), "{what}");
    }

    /// A desk that is held up again and again adds nothing to its delay: not in its network
    /// sources, which go on where they would be, and not at its output card. As long as it
    /// catches up its blocks, and longer.
    #[test]
    fn a_desk_that_is_held_up_adds_nothing_to_its_delay() {
        for who in [Stops::Program, Stops::Desk] {
            for long in [40, 60] {
                held_up(who, long);
            }
        }
    }

    /// The time of a desk's block that follows the sample `end` of [`feed`].
    fn due_after((end, mono): (SampleNo, i64)) -> Due {
        Due {
            first: end,
            due_mono: mono,
            stepped: false,
            woken_late: Duration::ZERO,
            clock: Clock::Site(7),
            added_ns: 0,
            beyond_ns: 0,
            channels: 0,
        }
    }

    /// With a fixed wait a source is played at that from its first block on, whatever is
    /// remembered of its path and however late its sound comes after that; what it would
    /// need is still learned, told, and kept for another time.
    #[test]
    fn a_fixed_wait_is_neither_remembered_nor_learned_away() {
        const MS: i64 = 1_000_000;
        let kept = {
            let cards = DeskCards::new(RATE, BLOCK, 0);
            let late = |b: i64| if b % 400 == 100 { 30 * MS } else { MS };
            let (_, mono) = feed(&cards, 1_000, 1_600, late);
            cards.learned_at(1_000_000, mono)
        };
        assert_eq!(kept[0].late_ns, 30 * MS);
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_kept(kept);
        cards.set_net_wait(NetWait::Fixed(12 * MS));
        let mut desk = cards.desk_side();
        // (The figure, the source's own block and the safety.)
        let whole = 12 * MS + 5 * MS + Safety::default().least_ns;
        // (One block that comes 45 ms late in the second second, and one in the fourth.)
        for (from_s, latest) in [(5_000, MS), (5_001, 45 * MS), (5_002, MS), (5_003, 45 * MS)] {
            let at = feed(&cards, from_s, 200, |b| if b == 100 { latest } else { MS });
            desk.read_net(&due_after(at), &mut [vec![0f32; BLOCK]]);
            assert_eq!(desk.net[0].in_force, whole, "at {from_s} s");
            let state = &cards.net_state()[0];
            assert_eq!(state.net_ms, 12.0);
            let learned = if from_s < 5_003 { 30.0 } else { 45.0 };
            assert!((state.net_learned_ms - learned).abs() < 1.0, "{state:?}");
        }
    }

    /// A lower ceiling set while a source plays is the delay in force from its next block
    /// on: the time a delay is held for does not count. Taken away, the learned one is.
    #[test]
    fn a_wait_set_while_a_source_plays_counts_at_once() {
        const MS: i64 = 1_000_000;
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let late = |b: i64| if b == 100 || b == 500 { 30 * MS } else { MS };
        let mut from_s = 1_000;
        // (The safety is a twentieth of the 30 ms, and the least with a wait that is set.)
        for (wait, network_ms, safety) in [
            (NetWait::Auto, 30, 1_500_000),
            (NetWait::Ceiling(10 * MS), 10, 300_000),
            (NetWait::Fixed(4 * MS), 4, 300_000),
            (NetWait::Auto, 30, 1_500_000),
        ] {
            cards.set_net_wait(wait);
            let at = feed(&cards, from_s, 800, late);
            desk.read_net(&due_after(at), &mut [vec![0f32; BLOCK]]);
            let whole = (network_ms + 5) * MS + safety;
            assert_eq!(desk.net[0].in_force, whole, "{wait:?}");
            assert_eq!(cards.net_state()[0].net_learned_ms, 30.0, "{wait:?}");
            from_s += 4;
        }
    }

    /// Another share on top, set while a source plays, is in the delay in force
    /// from its next block on, longer or shorter. A latency the site set is kept as it is.
    #[test]
    fn a_share_set_while_a_source_plays_counts_at_once() {
        const MS: i64 = 1_000_000;
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let mut from_s = 1_000;
        // (Its block of 5 ms and 35 ms on its way.)
        for (pct, safety) in [
            (5, 1_750_000),
            (0, 300_000),
            (10, 3_500_000),
            (5, 1_750_000),
        ] {
            cards.set_safety_pct(pct);
            let at = feed(&cards, from_s, 800, |_| 35 * MS);
            desk.read_net(&due_after(at), &mut [vec![0f32; BLOCK]]);
            assert_eq!(desk.net[0].in_force, 40 * MS + safety, "{pct} percent");
            let state = &cards.net_state()[0];
            assert_eq!(state.safety_ms, safety as f64 / 1e6, "{pct} percent");
            from_s += 4;
        }
        let first = from_s * i64::from(RATE);
        let account = Account::taken(first, RATE, Clock::Site(7)).after(5_000_000);
        let now = start_of(first + 240, RATE) + Ns::from(35 * MS);
        let row = [vec![0.5; 240]];
        let map = [(0, 0)];
        let source = "HOST (far)";
        cards.net_arrived_at(source, (&account, None), &row, &map, Some(41), at(now));
        let state = &cards.net_state()[0];
        assert_eq!((state.needs_ms, state.safety_ms), (41.0, 0.3), "{state:?}");
    }

    /// A source on pretend time whose blocks of 5 ms all come `way` ns after their end, but for
    /// four within a fifth of a second, which come 1 ms later than that; `share` hundredths of
    /// its way are on top. Its figures before those four, and a second after them.
    fn four_late_blocks(share: u32, way: i64) -> (NetState, NetState) {
        const BASE: i64 = 48_000_000;
        const LEN: i64 = 240;
        // (So that they end at each place there is in the desk's own blocks.)
        const LATE: [i64; 4] = [2_000, 2_011, 2_022, 2_033];
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_safety_pct(share);
        let mut desk = cards.desk_side();
        let (mut b, mut before) = (0, None);
        for k in 0..11 * i64::from(RATE) / BLOCK as i64 {
            let now = start_of(BASE + (k + 1) * BLOCK as i64, RATE);
            loop {
                let first = BASE + b * LEN;
                let late = if LATE.contains(&b) { 1_000_000 } else { 0 };
                let comes = start_of(first + LEN, RATE) + Ns::from(way + late);
                if comes > now {
                    break;
                }
                if b == LATE[0] {
                    before = cards.net_state().pop();
                }
                let account = Account::taken(first, RATE, Clock::Site(7)).after(5_000_000);
                let row = [vec![0.5f32; LEN as usize]];
                let map = [(0, 0)];
                cards.net_arrived_at("FAR (mic)", (&account, None), &row, &map, None, at(comes));
                b += 1;
            }
            let due = desk.look(k as u64, at(now)).expect("its time has come");
            desk.read_net(&due, &mut [vec![0f32; BLOCK]]);
        }
        let after = cards.net_state().pop();
        (before.expect("it played"), after.expect("it plays"))
    }

    /// Single blocks 1 ms later than the rest, on a source played 40 ms late: with the fixed
    /// 0.3 ms on top they are heard as missing samples, with a twentieth of its way nothing
    /// is missing. A source played 5 ms late is as with the fixed room in all its figures.
    #[test]
    fn single_late_blocks_on_a_long_way_are_heard_with_a_share_on_top() {
        let far = 35_000_000;
        let (before, after) = four_late_blocks(0, far);
        assert_eq!((before.missing_samples, before.safety_ms), (0, 0.3));
        assert!(after.missing_samples > 0, "{after:?}");
        let (before, after) = four_late_blocks(Safety::USUAL_PCT, far);
        assert_eq!(
            (before.net_ms, before.safety_ms),
            (35.0, 1.75),
            "{before:?}"
        );
        assert!((before.needs_ms - 41.75).abs() < 1e-6, "{before:?}");
        assert_eq!((before.missing_samples, after.missing_samples), (0, 0));
        // (Whether it is away is by the real clock, which this test doesn't run by.)
        let near = |share: u32| {
            let (_, after) = four_late_blocks(share, 0);
            NetState {
                away: false,
                ..after
            }
        };
        let (fixed, usual) = (near(0), near(Safety::USUAL_PCT));
        assert_eq!(usual.safety_ms, 0.3);
        assert_eq!(fixed, usual);
    }

    /// The delays, every 100 ms, that two sources tied to one another are played at on pretend
    /// time: block `b` of the first comes `late(b)` too late, and the network is waited for as
    /// `wait` says for each millisecond.
    fn a_pair(
        ms: i64,
        late: impl Fn(i64) -> i64,
        wait: impl Fn(i64) -> NetWait,
    ) -> Vec<(f64, f64)> {
        const BASE: i64 = 48_000_000;
        const LEN: i64 = 240;
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_pairs(&[(0, 1)]);
        cards.set_tie_after(0);
        let mut desk = cards.desk_side();
        // (Each with its next block, and when the last one came.)
        let mut sources: [(&str, i64, Ns); 2] = [("HOST (first)", 0, 0), ("HOST (other)", 0, 0)];
        let mut told = Vec::new();
        for k in 0..ms * 48 / BLOCK as i64 {
            let now = start_of(BASE + (k + 1) * BLOCK as i64, RATE);
            cards.set_net_wait(wait((k + 1) * BLOCK as i64 / 48));
            for (to, (name, b, before)) in (0u16..).zip(&mut sources) {
                loop {
                    let first = BASE + *b * LEN;
                    let more = 1_000_000 + if to == 0 { late(*b) } else { 0 };
                    let comes = (start_of(first + LEN, RATE) + Ns::from(more)).max(*before);
                    if comes > now {
                        break;
                    }
                    let account = Account::taken(first, RATE, Clock::Site(7)).after(5_000_000);
                    let row = [vec![0.5f32; LEN as usize]];
                    let map = [(0, to)];
                    cards.net_arrived_at(name, (&account, None), &row, &map, None, at(comes));
                    (*b, *before) = (*b + 1, comes);
                }
            }
            let due = desk.look(k as u64, at(now)).expect("its time has come");
            desk.read_net(&due, &mut [vec![0f32; BLOCK], vec![0f32; BLOCK]]);
            if (k + 1) * BLOCK as i64 % 4_800 == 0 {
                let state = cards.net_state();
                let of = |name: &str| {
                    let s = state.iter().find(|s| s.source == name);
                    s.expect("the source").delay_ms
                };
                told.push((of("HOST (first)"), of("HOST (other)")));
            }
        }
        told
    }

    /// A shorter wait set while two tied sources play is gone to at once, by both; one set right
    /// after that slowly, until 3 s after the last time.
    #[test]
    fn a_shorter_wait_is_gone_to_at_once_by_all_that_are_tied() {
        const MS: i64 = 1_000_000;
        let told = a_pair(
            9_000,
            |_| 0,
            |ms| match ms {
                ..4_000 => NetWait::Auto,
                4_000..5_000 | 5_200..5_400 => NetWait::Fixed(30 * MS),
                _ => NetWait::Fixed(4 * MS),
            },
        );
        // (At the end of the 10th of a second that ends then.)
        let at = |ms: usize| told[ms / 100 - 1];
        for (first, other) in &told[2..] {
            assert!((first - other).abs() < 0.1, "{first} and {other} ms");
        }
        let (longer, shorter) = (at(4_900).0, at(5_100).0);
        assert!((longer - shorter - 26.0).abs() < 0.5, "{longer}, {shorter}");
        assert!((at(5_300).0 - longer).abs() < 0.5, "{} ms", at(5_300).0);
        assert!(longer - at(7_800).0 < 4.0, "slowly: {} ms", at(7_800).0);
        // (It was on its way there through the converter: what that looks ahead is left until
        // a quiet moment, and this sound has none.)
        let left = at(8_300).0 - shorter;
        assert!((-0.1..2.0).contains(&left), "{left} ms too long");
    }

    /// One late moment in the first second of one of two tied sources: both wait for it, and in
    /// the third second both are at once where they would be without it.
    #[test]
    fn what_was_late_at_the_start_only_is_let_go_of_by_all_that_are_tied() {
        let late = |b: i64| if b == 60 { 30_000_000 } else { 0 };
        let told = a_pair(3_000, late, |_| NetWait::Auto);
        let usual = a_pair(3_000, |_| 0, |_| NetWait::Auto);
        for (first, other) in &told[9..] {
            assert!((first - other).abs() < 0.1, "{first} and {other} ms");
        }
        assert!(told[9].0 - usual[9].0 > 20.0, "{told:?}");
        for ms in [2_500, 3_000] {
            let (late, never) = (told[ms / 100 - 1].0, usual[ms / 100 - 1].0);
            assert!((late - never).abs() < 0.5, "{late}, usually {never}");
        }
    }

    /// The site's floor is the least a source is played at and no part of what the desk says
    /// it needs; a latency the site set for the desk wins over it, and such a source, or one
    /// that is away, needs nothing of the site.
    #[test]
    fn the_site_s_floor_is_kept_and_is_no_need() {
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let played_at = || cards.0.net.lock_ok()[0].needs_ns.load(Ordering::Relaxed) as f64 / 1e6;
        assert_eq!(cards.need_ms_at(0), None);
        let (_, at) = feed(&cards, 1_000, 200, |_| 1_000_000);
        let need = cards.need_ms_at(at).expect("a source is heard");
        assert!((1.0..40.0).contains(&need), "{need} ms");
        assert_eq!(played_at(), need);
        cards.follow_floor(Some(60));
        let (end, at) = feed(&cards, 1_001, 200, |_| 1_000_000);
        assert_eq!(played_at(), 60.0);
        assert!(cards.need_ms_at(at).is_some_and(|ms| ms < 40.0));
        assert_eq!(cards.need_ms_at(at + 1_000_000_000), None, "away");
        let clock = Clock::Site(7);
        let account = Account::taken(end, RATE, clock).after(5_000_000);
        let moment = Moment {
            now: Ns::from(at) + 5_000_000,
            clock,
            mono: at + 5_000_000,
        };
        let row = [vec![0.5; 240]];
        cards.net_arrived_at(
            "HOST (far)",
            (&account, None),
            &row,
            &[(0, 0)],
            Some(50),
            moment,
        );
        assert_eq!(played_at(), 50.0);
        assert_eq!(cards.need_ms_at(moment.mono), None);
    }

    /// A source heard before begins at the delay its path needed then, from its first
    /// block on; when the way here is better now that falls away with its time, and when
    /// it is worse the delay is the larger one at once.
    #[test]
    fn a_source_seen_again_begins_at_the_delay_it_needed() {
        const MS: i64 = 1_000_000;
        // The first run: 1 ms late, and 30 ms in two seconds of twenty.
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let late = |b: i64| {
            if b == 1_700 || b == 2_500 {
                30 * MS
            } else {
                MS
            }
        };
        let (_, mono) = feed(&cards, 1_000, 4_000, late);
        assert_eq!(cards.net_state()[0].learned_from_kept_ms, None);
        let kept = cards.learned_at(1_000_000, mono + 3_000 * MS);
        assert_eq!(kept.len(), 1);
        assert_eq!(
            (kept[0].source.as_str(), kept[0].late_ns),
            ("HOST (far)", 30 * MS)
        );
        assert_eq!(kept[0].heard_s, 1_000_000 - 3);
        let age = kept[0].heard_s - kept[0].seen_s;
        assert!((10..=13).contains(&age), "{age} s old");

        let needs = |cards: &DeskCards| cards.net_state()[0].needs_ms;
        // (The lateness, the source's own block and the safety, a share of the lateness.)
        let of = |late_ms: f64| late_ms + 5.0 + (0.05 * late_ms).max(0.3);
        let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
        // The desk started again, its clock at another time, and the source much later.
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_kept(kept.clone());
        let mut desk = cards.desk_side();
        let (end, mono) = feed(&cards, 5_000, 20, |_| MS);
        assert!(near(needs(&cards), of(30.0)), "{} ms", needs(&cards));
        assert_eq!(cards.net_state()[0].learned_from_kept_ms, Some(30.0));
        let due = Due {
            first: end,
            due_mono: mono,
            stepped: false,
            woken_late: Duration::ZERO,
            clock: Clock::Site(7),
            added_ns: 0,
            beyond_ns: 0,
            channels: 0,
        };
        desk.read_net(&due, &mut [vec![0f32; BLOCK]]);
        let state = &cards.net_state()[0];
        assert!(
            (state.delay_ms - of(30.0)).abs() < 0.05,
            "{}",
            state.delay_ms
        );
        assert_eq!(state.rises, 0);
        // Too little heard since: what is remembered is still the same.
        assert_eq!(cards.learned_at(1_600_000, mono)[0].late_ns, 30 * MS);
        // Its quarter of an hour is over, and the way here takes 1 ms now.
        feed(&cards, 5_000 + 895, 2_000, |_| MS);
        assert!(near(needs(&cards), of(1.0)), "{} ms", needs(&cards));

        // The same with a way that has become worse: no less than it needs, at once.
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_kept(kept.clone());
        feed(&cards, 5_000, 1, |_| 60 * MS);
        assert!(near(needs(&cards), of(60.0)), "{} ms", needs(&cards));

        // A source nothing is known of begins as always.
        let other = KeptDelay {
            source: "HOST (other)".into(),
            ..kept[0].clone()
        };
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_kept(vec![other]);
        feed(&cards, 5_000, 1, |_| MS);
        assert!(near(needs(&cards), of(2.0)), "{} ms", needs(&cards));
        assert_eq!(cards.net_state()[0].learned_from_kept_ms, None);
    }

    #[test]
    fn a_source_found_out_is_not_played_at_the_delay_of_its_wrong_clock() {
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let stop = AtomicBool::new(false);
        let feeder = cards.clone();
        // Half a second behind this machine's clock, which it says it is on.
        let behind = i64::from(RATE) / 2;
        let blocks = 4 * i64::from(RATE) / BLOCK as i64;
        let feeding = std::thread::spawn(move || {
            let (now, clock) = crate::timed::now();
            let begin = sample_at(now, RATE).div_euclid(BLOCK as i64) * BLOCK as i64;
            for b in 0..blocks {
                let first = begin + b * BLOCK as i64;
                let due = start_of(first + BLOCK as i64, RATE);
                let (now, _) = crate::timed::now();
                if due > now {
                    std::thread::sleep(Duration::from_nanos((due - now) as u64));
                }
                let account = Account::taken(first - behind, RATE, clock);
                feeder.net_arrived(
                    "HOST (off)",
                    (&account, None),
                    &[vec![0.5; BLOCK]],
                    &[(0, 0)],
                    None,
                );
            }
        });
        let mut most = 0f64;
        for k in 0..(blocks as u64 - 20) {
            let due = desk.wait(k, &stop).expect("a block");
            let mut planar = vec![vec![0f32; BLOCK]; 1];
            desk.read_net(&due, &mut planar);
            most = most.max(cards.net_state().first().map_or(0.0, |s| s.delay_ms));
        }
        feeding.join().expect("the source's thread");
        let state = &cards.net_state()[0];
        assert_eq!(state.clock, "not_believed");
        let off = state.clock_off_ms.expect("told");
        assert!((480.0..560.0).contains(&off), "{off} ms");
        // Believed at first, it was played where its numbers put it. Found out, its
        // delay is what its path needs, not what is left of that.
        assert!(most > 400.0, "{most} ms at most");
        assert!(state.delay_ms < 60.0, "{} ms", state.delay_ms);
    }

    /// The delay `one` of `all` is played at, found as the desk does.
    fn delay_among(one: Member, all: &[Member]) -> i64 {
        let mut longest = vec![0; all.len()];
        for m in all {
            m.count(&mut longest[m.tied]);
        }
        delay_of(one, longest[one.tied])
    }

    /// A source and its stand-in on pretend time: the delay each is played at, block by
    /// block, as the stand-in begins with a wrong clock that puts it 500 ms back, is
    /// found out, is put right, and at last needs more than the first.
    #[test]
    fn a_source_waits_only_for_a_stand_in_known_to_be_right() {
        const MS: i64 = 1_000_000;
        const AFTER: i64 = 2_000 * MS;
        let mut good = Held::new(HoldSettings::default());
        let mut other = Held::new(HoldSettings::default());
        let mut since = 0;
        let mut was = 0;
        for ms in 0..30_000i64 {
            let now = ms * MS;
            // (How the stand-in is taken, and what its path needs then.)
            let (grade, needs) = match ms {
                0..1_000 => (1, 500 * MS),
                1_000..12_000 => (3, 8 * MS),
                _ => (1, 30 * MS),
            };
            if grade != was {
                since = now;
                other.begin_anew();
                was = grade;
            }
            let a = Member {
                tied: 0,
                in_force: good.follow(5 * MS, i128::from(now)),
                stands: stands(1, now + 60_000 * MS, AFTER),
            };
            let b = Member {
                tied: 0,
                in_force: other.follow(needs, i128::from(now)),
                stands: stands(grade, now - since, AFTER),
            };
            // One that is tied to neither.
            let c = Member {
                tied: 2,
                in_force: 90 * MS,
                stands: Stands::Counts,
            };
            let all = [a, b, c];
            let delay = |m: Member| delay_among(m, &all) / MS;
            let wanted = match ms {
                0..1_000 => (5, 500),
                1_000..12_000 => (5, 8),
                // Right again: it is itself in its place from the first, and two
                // seconds later the first waits for it.
                12_000..14_000 => (5, 30),
                _ => (30, 30),
            };
            assert_eq!((delay(a), delay(b)), wanted, "at {ms} ms");
            assert_eq!(delay(c), 90);
        }
    }

    /// A new stand-in waits for the source it is tied to from the first. One that made
    /// the other wait and is then found out leaves nothing of its delay behind.
    #[test]
    fn a_stand_in_found_out_lets_the_other_go() {
        let member = |in_force: i64, stands: Stands| Member {
            tied: 0,
            in_force,
            stands,
        };
        let of = |one: Member, other: Member| delay_among(one, &[one, other]);
        let first = member(40, Stands::Counts);
        assert_eq!(of(member(5, Stands::Waits), first), 40);
        assert_eq!(of(first, member(90, Stands::Waits)), 40);
        assert_eq!(of(first, member(90, Stands::Counts)), 90);
        assert_eq!(of(first, member(90, Stands::Apart)), 40);
        assert_eq!(of(member(5, Stands::Apart), first), 5);
        // Nothing heard of it yet, or not believed: apart however long.
        assert_eq!(stands(0, i64::MAX, 0), Stands::Apart);
        assert_eq!(stands(3, i64::MAX, 0), Stands::Apart);
        assert_eq!(stands(1, 9, 10), Stands::Waits);
        assert_eq!(stands(2, 10, 10), Stands::Counts);
    }

    /// The same on a desk: a stand-in half a second behind this machine's clock never
    /// changes the delay of the source it is tied to.
    #[test]
    fn a_wrong_stand_in_never_delays_the_source_it_is_tied_to() {
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_pairs(&[(0, 1)]);
        let mut desk = cards.desk_side();
        let stop = AtomicBool::new(false);
        let feeder = cards.clone();
        let behind = i64::from(RATE) / 2;
        let blocks = 5 * i64::from(RATE) / 2 / BLOCK as i64;
        let feeding = std::thread::spawn(move || {
            let (now, clock) = crate::timed::now();
            let begin = sample_at(now, RATE).div_euclid(BLOCK as i64) * BLOCK as i64;
            let row = [vec![0.5; BLOCK]];
            for b in 0..blocks {
                let first = begin + b * BLOCK as i64;
                let due = start_of(first + BLOCK as i64, RATE);
                let (now, _) = crate::timed::now();
                if due > now {
                    std::thread::sleep(Duration::from_nanos((due - now) as u64));
                }
                let right = Account::taken(first, RATE, clock);
                feeder.net_arrived("HOST (good)", (&right, None), &row, &[(0, 0)], None);
                let wrong = Account::taken(first - behind, RATE, clock);
                feeder.net_arrived("HOST (off)", (&wrong, None), &row, &[(0, 1)], None);
            }
        });
        let (mut good, mut off) = (0f64, 0f64);
        for k in 0..(blocks as u64 - 20) {
            let due = desk.wait(k, &stop).expect("a block");
            let mut planar = vec![vec![0f32; BLOCK]; 2];
            desk.read_net(&due, &mut planar);
            for s in cards.net_state() {
                let most = if s.source == "HOST (good)" {
                    &mut good
                } else {
                    &mut off
                };
                *most = most.max(s.delay_ms);
            }
        }
        feeding.join().expect("the sources' thread");
        assert!(off > 400.0, "believed at first: {off} ms at most");
        assert!(good > 0.0 && good < 100.0, "{good} ms at most");
    }

    /// A stand-in whose numbers become `old_ms` older for ten seconds, on pretend time, with
    /// a round trip of `trip_ms` measured once a second. Gives, for each second, the delays the
    /// first and the stand-in are played at, and the stand-in's figures.
    fn beside_a_stand_in(old_ms: i64, trip_ms: Option<f64>) -> Vec<(f64, f64, NetState)> {
        const BASE: i64 = 48_000_000;
        const LEN: i64 = 240;
        let clock = Clock::Site(7);
        let moment = |now: Ns| Moment {
            mono: now as i64,
            now,
            clock,
        };
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_pairs(&[(0, 1)]);
        let mut desk = cards.desk_side();
        let (mut b, mut trip, mut told) = (0i64, None, Vec::new());
        let a_second = i64::from(RATE);
        for k in 0..24 * a_second / BLOCK as i64 {
            let now = start_of(BASE + (k + 1) * BLOCK as i64, RATE);
            loop {
                let first = BASE + b * LEN;
                let arrives = start_of(first + LEN, RATE) + 1_000_000;
                if arrives > now {
                    break;
                }
                let at = moment(arrives);
                let row = [vec![0.5f32; LEN as usize]];
                let right = Account::taken(first, RATE, clock).after(5_000_000);
                cards.net_arrived_at("HOST (first)", (&right, None), &row, &[(0, 0)], None, at);
                let old = if (1_600..3_600).contains(&b) {
                    old_ms
                } else {
                    0
                };
                let other = Account {
                    first: first - old * 48,
                    ..right
                };
                if b % 200 == 0 {
                    trip = trip_ms.map(|ms| Trip::measured((ms * 1e6) as i64));
                }
                let block = (&other, trip);
                cards.net_arrived_at("HOST (other)", block, &row, &[(0, 1)], None, at);
                b += 1;
            }
            let due = desk.look(k as u64, moment(now)).expect("its time has come");
            let mut planar = vec![vec![0f32; BLOCK]; 2];
            desk.read_net(&due, &mut planar);
            if (k + 1) * BLOCK as i64 / a_second > told.len() as i64 {
                let state = cards.net_state();
                let of = |name: &str| state.iter().find(|s| s.source == name).cloned();
                let (first, other) = (of("HOST (first)"), of("HOST (other)"));
                let (first, other) = (first.expect("the first"), other.expect("the other"));
                told.push((first.delay_ms, other.delay_ms, other));
            }
        }
        told
    }

    /// A stand-in whose clock is set 100 ms back never makes the first wait, neither until
    /// that is found out nor after: with a round trip that can't explain it and with none.
    #[test]
    fn a_stand_in_a_little_too_old_never_delays_the_first() {
        for trip_ms in [Some(0.3), None] {
            let told = beside_a_stand_in(100, trip_ms);
            for (i, (first, other, s)) in told.iter().enumerate().skip(1) {
                assert!(*first < 20.0, "{trip_ms:?}, second {i}: {first} ms");
                assert!(*other < 20.0, "{trip_ms:?}, second {i}: {other} ms");
                if (13..17).contains(&i) {
                    assert_eq!(s.clock, "not_believed", "{trip_ms:?}, second {i}");
                    let limit = trip_ms.is_none().then_some(50.0);
                    assert_eq!(s.way_or_clock_ms, limit, "second {i}");
                }
            }
        }
    }

    /// Where the round trip is as long as that, the numbers may be right: the first waits
    /// for the stand-in, once it has stood for a while.
    #[test]
    fn a_stand_in_with_a_long_way_is_waited_for() {
        let told = beside_a_stand_in(80, Some(160.0));
        assert!(told.iter().all(|(_, _, s)| s.clock == "measured"));
        let (first, other, _) = &told[14];
        assert!((80.0..100.0).contains(other), "{other} ms");
        assert!((first - other).abs() < 1.0, "{first} and {other} ms");
    }

    /// Six seconds of a source without numbers on a desk in pretend time: blocks of 10 ms
    /// that arrive 1 ms after their end. From its fourth second on its sound was taken
    /// `gap_ms` later (as much of it was lost), and its stamps lie `jump_ms` further ahead
    /// than that. Gives how far the desk's input lay behind the sound's own time, in
    /// samples, for the third second and for the last two, and its figures.
    fn unnumbered(stamped: bool, gap_ms: i64, jump_ms: i64) -> (Vec<i64>, NetState) {
        const LEN: i64 = 480;
        const BASE: i64 = 48_000_000;
        // (A level that rises slowly, so what is heard tells when it was taken.)
        const RISE: f64 = 1e-6;
        let clock = Clock::Site(7);
        let moment = |now: Ns| Moment {
            mono: now as i64,
            now,
            clock,
        };
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let (mut behind, mut b) = (Vec::new(), 0i64);
        for k in 0..6 * i64::from(RATE) / BLOCK as i64 {
            let now = start_of(BASE + (k + 1) * BLOCK as i64, RATE);
            loop {
                let later = if b >= 300 { gap_ms } else { 0 };
                let ahead = if b >= 300 { jump_ms } else { 0 };
                let taken = b * LEN + later * 48;
                let arrives = start_of(BASE + taken + LEN, RATE) + 1_000_000;
                if arrives > now {
                    break;
                }
                let stamp_ms = 1_700_000_000_000 + b * 10 + later + ahead;
                let block = Unnumbered {
                    rate: RATE,
                    stamp: stamped.then(|| Ns::from(stamp_ms) * 1_000_000),
                    room: FeedRoom::Desk,
                };
                let row: Vec<f32> = (0..LEN)
                    .map(|i| ((taken + i) as f64 * RISE) as f32)
                    .collect();
                let at = moment(arrives);
                cards.unnumbered_arrived_at("CAM (other)", block, &[row], &[(0, 0)], None, at);
                b += 1;
            }
            let due = desk.look(k as u64, moment(now)).expect("its time has come");
            let mut planar = vec![vec![0f32; BLOCK]];
            desk.read_net(&due, &mut planar);
            let ms = k * BLOCK as i64 * 1_000 / i64::from(RATE);
            if (2_000..2_900).contains(&ms) || ms >= 4_000 {
                let taken = (f64::from(planar[0][0]) / RISE).round() as i64;
                behind.push(due.first - BASE - taken);
            }
        }
        (behind, cards.net_state().remove(0))
    }

    /// A source without numbers is played by the engine as any other: its even blocks
    /// without a break at one steady delay, stamped or not; the sound after a hole of
    /// 50 ms at the same delay as before it; and that after its stamps jumped by 2 s too,
    /// once its new count could be placed.
    #[test]
    fn a_source_without_numbers_is_counted_and_played() {
        for (stamped, gap_ms, jump_ms, missing) in [
            (true, 0, 0, 0..=0),
            (false, 0, 0, 0..=0),
            (true, 50, 0, 2_300..=2_900),
            (true, 0, 2_000, 1_000..=9_000),
        ] {
            let what = format!("stamped {stamped}, gap {gap_ms} ms, jump {jump_ms} ms");
            let (behind, state) = unnumbered(stamped, gap_ms, jump_ms);
            let (least, most) = (behind.iter().min().unwrap(), behind.iter().max().unwrap());
            // Its block, the way here, the converter and what is allowed at first.
            assert!((880..1_384).contains(least), "{what}: {least} behind");
            assert!(most - least < 144, "{what}: {least} to {most} behind");
            assert!(
                missing.contains(&state.missing_samples),
                "{what}: {} missing",
                state.missing_samples
            );
            assert_eq!(state.clock, "estimated", "{what}");
        }
    }

    /// A sender without numbers is started again within a second, and its sound comes 25 ms
    /// later against its stamps than that of the program before. Told that it was connected
    /// to again, the desk waits no longer for it than for one that has just begun; not told,
    /// it takes all of it for late. Another source being connected to says nothing of it.
    #[test]
    fn a_sender_started_again_is_not_late_against_the_one_before() {
        let learned_ms = |connected: &str| {
            let cards = DeskCards::new(RATE, BLOCK, 0);
            let clock = Clock::Site(7);
            for (began_ms, way_ms) in [(0, 12), (2_700, 37)] {
                if began_ms > 0 {
                    cards.net_connected(connected);
                }
                for b in 0..200i64 {
                    let taken_ms = began_ms + b * 10;
                    let now = Ns::from(1_000_000 + taken_ms + way_ms) * 1_000_000;
                    let block = Unnumbered {
                        rate: RATE,
                        stamp: Some(Ns::from(1_700_000_000_000 + taken_ms) * 1_000_000),
                        room: FeedRoom::Desk,
                    };
                    let at = Moment {
                        mono: now as i64,
                        now,
                        clock,
                    };
                    let row = [vec![0.5f32; 480]];
                    cards.unnumbered_arrived_at("CAM (other)", block, &row, &[(0, 0)], None, at);
                }
            }
            cards.net_state().remove(0).net_learned_ms
        };
        let (told, not_told) = (learned_ms("CAM (other)"), learned_ms("CAM (another)"));
        assert!(told <= 10.0, "{told} ms");
        assert!(not_told > 20.0, "{not_told} ms");
    }

    /// A host's feed on a desk in pretend time, without numbers or stamps: `blocks` blocks of
    /// 10 ms of a tone. Block `b` comes 1 ms after its end and `late(b)` ms more, and is given
    /// the room `room(b)`; the desk waits for the network as `wait` says. Gives what the desk's
    /// input got, and the source's figures every 100 ms ([`figures_at`]).
    fn fed(
        blocks: i64,
        wait: NetWait,
        late: impl Fn(i64) -> i64,
        room: impl Fn(i64) -> FeedRoom,
    ) -> (Vec<f32>, Vec<NetState>) {
        const LEN: i64 = 480;
        const BASE: i64 = 48_000_000;
        const MS: Ns = 1_000_000;
        let cards = DeskCards::new(RATE, BLOCK, 0);
        cards.set_net_wait(wait);
        let mut desk = cards.desk_side();
        let (mut b, mut arrived) = (0, 0);
        let (mut heard, mut told) = (Vec::new(), Vec::new());
        for k in 0..blocks * LEN / BLOCK as i64 {
            let now = start_of(BASE + (k + 1) * BLOCK as i64, RATE);
            loop {
                let end = start_of(BASE + (b + 1) * LEN, RATE);
                let comes = (end + MS + Ns::from(late(b)) * MS).max(arrived);
                if comes > now {
                    break;
                }
                arrived = comes;
                let row: Vec<f32> = (b * LEN..(b + 1) * LEN)
                    .map(|i| {
                        let t = i as f64 / f64::from(RATE);
                        (0.25 * (std::f64::consts::TAU * 440.0 * t).sin()) as f32
                    })
                    .collect();
                let block = Unnumbered {
                    rate: RATE,
                    stamp: None,
                    room: room(b),
                };
                cards.unnumbered_arrived_at("feed", block, &[row], &[(0, 0)], Some(0), at(comes));
                b += 1;
            }
            let due = desk.look(k as u64, at(now)).expect("its time has come");
            let mut planar = vec![vec![0f32; BLOCK]];
            desk.read_net(&due, &mut planar);
            heard.extend_from_slice(&planar[0]);
            if (k + 1) * BLOCK as i64 % 4_800 == 0 {
                told.push(cards.net_state().remove(0));
            }
        }
        (heard, told)
    }

    /// The figures of [`fed`] at `ms`, a whole number of tenths of a second.
    fn figures_at(told: &[NetState], ms: usize) -> &NetState {
        &told[ms / 100 - 1]
    }

    /// Two minutes of a feed whose blocks come evenly, then one 12 ms late. What was allowed
    /// at the start is long gone by then, and a part of the block is missing; with room for
    /// 20 ms at least, nothing is.
    #[test]
    fn a_feed_given_room_loses_nothing_of_a_late_block_after_two_quiet_minutes() {
        let late = |b: i64| if b == 12_000 { 12 } else { 0 };
        let missing = |room: FeedRoom, net_ms: std::ops::RangeInclusive<f64>| {
            let (_, told) = fed(12_100, NetWait::Auto, late, |_| room);
            let (before, after) = (figures_at(&told, 120_000), figures_at(&told, 120_500));
            assert!(net_ms.contains(&before.net_ms), "{before:?}");
            assert!(before.net_learned_ms < 1.0, "{before:?}");
            assert_eq!((before.missing_samples, before.room), (0, room));
            after.missing_samples
        };
        let usual = missing(FeedRoom::Desk, 0.0..=1.0);
        assert!((250..=576).contains(&usual), "{usual} missing");
        assert_eq!(missing(FeedRoom::AtLeast(20), 20.0..=20.0), 0);
    }

    /// A feed with a fixed room has it from its first block on, and keeps it however often a
    /// block comes later: of each that is 20 ms late where 15 are given, the part beyond that
    /// is missing. What it would take is told all the same.
    #[test]
    fn a_feed_with_a_fixed_room_keeps_it_and_loses_what_is_later() {
        let late = |b: i64| if [500, 700, 900].contains(&b) { 20 } else { 0 };
        let (_, told) = fed(1_100, NetWait::Auto, late, |_| FeedRoom::Fixed(15));
        for state in &told {
            assert_eq!((state.net_ms, state.safety_ms), (15.0, 0.3), "{state:?}");
        }
        let first = figures_at(&told, 1_000);
        for ms in [5_000, 7_000, 9_000] {
            let (before, after) = (figures_at(&told, ms), figures_at(&told, ms + 200));
            // (5 ms, less the safety and up to one of the desk's blocks.)
            let lost = after.missing_samples - before.missing_samples;
            assert!((120..=260).contains(&lost), "{lost} missing at {ms} ms");
            assert!((after.delay_ms - first.delay_ms).abs() < 0.1, "{after:?}");
        }
        let last = told.last().expect("figures");
        assert!(last.net_learned_ms > 19.0, "{last:?}");
        assert_eq!(last.wait_too_short(NetWait::Auto).map(|w| w.0), Some(15.0));
    }

    /// A feed that is given no room of its own waits as the desk does, in each of its modes:
    /// as long as was learned and the mode allows, its sound and figures the same as with a
    /// room of at least nothing.
    #[test]
    fn a_feed_without_a_room_of_its_own_waits_as_the_desk_does() {
        const MS: i64 = 1_000_000;
        let late = |b: i64| if [300, 500].contains(&b) { 18 } else { 0 };
        for wait in [
            NetWait::Auto,
            NetWait::Ceiling(5 * MS),
            NetWait::Fixed(8 * MS),
        ] {
            let (heard, told) = fed(700, wait, late, |_| FeedRoom::default());
            for state in &told {
                let learned = (state.net_learned_ms * 1e6).round() as i64;
                let waited = wait.allowed(learned) as f64 / 1e6;
                assert!((state.net_ms - waited).abs() < 1e-5, "{wait:?}: {state:?}");
            }
            let learned = told.last().expect("figures").net_learned_ms;
            assert!(learned > 17.0, "{wait:?}: {learned} ms");
            let (same, figures) = fed(700, wait, late, |_| FeedRoom::AtLeast(0));
            assert!(heard == same, "{wait:?}: another sound");
            // (Whether it is away is by the real clock, which this test doesn't run by.)
            let but_room = |s: &NetState| NetState {
                room: FeedRoom::Desk,
                away: false,
                ..s.clone()
            };
            let all = |told: &[NetState]| told.iter().map(but_room).collect::<Vec<_>>();
            assert_eq!(all(&told), all(&figures), "{wait:?}");
        }
    }

    /// The room is given and taken back while the feed plays, on a desk that waits 2 ms: from
    /// its next block on the delay is that much longer, and as short as before again, each
    /// time at once and without a click. A block 12 ms late loses nothing in between, and a
    /// part of it before and after.
    #[test]
    fn a_room_given_while_a_feed_plays_counts_from_its_next_block() {
        let late = |b: i64| {
            if [400, 800, 1_200].contains(&b) {
                12
            } else {
                0
            }
        };
        let room = |b: i64| match b {
            500..1_000 => FeedRoom::AtLeast(20),
            _ => FeedRoom::Desk,
        };
        let (heard, told) = fed(1_300, NetWait::Fixed(2_000_000), late, room);
        let at = |ms: usize| figures_at(&told, ms);
        let lost = |from: usize, to: usize| at(to).missing_samples - at(from).missing_samples;
        assert!((300..=480).contains(&lost(4_000, 4_200)), "{:?}", at(4_200));
        assert_eq!(lost(4_200, 12_000), 0, "{:?}", at(12_000));
        assert!(
            (300..=480).contains(&lost(12_000, 12_200)),
            "{:?}",
            at(12_200)
        );
        for (ms, net_ms, room) in [
            (5_000, 2.0, FeedRoom::Desk),
            (5_100, 20.0, FeedRoom::AtLeast(20)),
            (10_000, 20.0, FeedRoom::AtLeast(20)),
            (10_100, 2.0, FeedRoom::Desk),
        ] {
            let state = at(ms);
            assert_eq!((state.net_ms, state.room), (net_ms, room), "at {ms} ms");
            let longer = state.delay_ms - at(5_000).delay_ms;
            assert!(
                (longer - (net_ms - 2.0)).abs() < 0.5,
                "at {ms} ms: {longer}"
            );
        }
        for change in [5_000, 10_000] {
            let around = &heard[(change - 100) * 48..(change + 300) * 48];
            let steps = around.windows(2).map(|w| (w[1] - w[0]).abs());
            let step = steps.fold(0.0, f32::max);
            assert!(step < 0.05, "a step of {step} at {change} ms");
        }
    }

    /// Sound that comes too late while a source's path is still being learned is not counted
    /// as missing, nor is any when the delay it made is let go of; the same later on is.
    #[test]
    fn what_is_missing_in_a_sources_first_moments_is_not_counted() {
        const LEN: i64 = 240;
        const BASE: i64 = 48_000_000;
        const MS: i128 = 1_000_000;
        let clock = Clock::Site(7);
        let moment = |now: Ns| Moment {
            mono: now as i64,
            now,
            clock,
        };
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let (mut b, mut arrived) = (0, 0);
        let (mut first, mut early) = (None, None);
        for k in 0..6 * i64::from(RATE) / BLOCK as i64 {
            let now = start_of(BASE + (k + 1) * BLOCK as i64, RATE);
            loop {
                // Held up for 40 ms after half a second, and for 90 ms after five.
                let late = match b {
                    100..108 => 40 * MS - i128::from(b - 100) * 5 * MS,
                    1_000..1_018 => 90 * MS - i128::from(b - 1_000) * 5 * MS,
                    _ => 0,
                };
                let first = BASE + b * LEN;
                let at = (start_of(first + LEN, RATE) + MS + late).max(arrived);
                if at > now {
                    break;
                }
                arrived = at;
                let account = Account::taken(first, RATE, clock).after(5_000_000);
                let row = [vec![0.5; LEN as usize]];
                cards.net_arrived_at(
                    "HOST (far)",
                    (&account, None),
                    &row,
                    &[(0, 0)],
                    None,
                    moment(at),
                );
                b += 1;
            }
            let due = desk.look(k as u64, moment(now)).expect("its time has come");
            desk.read_net(&due, &mut [vec![0f32; BLOCK]]);
            let second = i64::from(RATE) / BLOCK as i64;
            if k == 3 * second / 2 {
                first = Some(cards.net_state().remove(0));
            } else if k == 4 * second {
                early = Some(cards.net_state().remove(0));
            }
        }
        let first = first.expect("a second and a half has passed");
        assert!(first.delay_ms > 40.0, "it was too late: {first:?}");
        let early = early.expect("four seconds have passed");
        assert!(early.delay_ms < 20.0, "it was so once only: {early:?}");
        assert_eq!((first.missing_samples, early.missing_samples), (0, 0));
        let state = cards.net_state().remove(0);
        assert!(
            (1_500..4_500).contains(&state.missing_samples),
            "{} missing",
            state.missing_samples
        );
        assert_eq!(state.clock, "measured");
    }

    /// The desk's last stage turned on, made to look ahead 2 ms and not 1, and turned off,
    /// while a tone plays to a card: the card's sound is never begun anew, and nothing of it
    /// is missing but once, as it is turned off, what the stage still held.
    #[test]
    fn the_cards_sound_goes_on_when_the_last_stage_changes() {
        use idn_sound::last::{Last, LastSettings};
        const LEN: i64 = 128;
        const BASE: i64 = 48_000_000;
        const HZ: f64 = 100.0;
        let clock = Clock::Site(7);
        let turn = std::f64::consts::TAU * HZ / f64::from(RATE);
        let stage = |ms: i64| {
            let settings = LastSettings {
                look_ahead_ns: ms * 1_000_000,
                ..LastSettings::default()
            };
            Last::new(RATE, 1, settings)
        };
        let cards = DeskCards::new(RATE, LEN as usize, 0);
        let (end, mut card) = crate::timed::ends(RATE, 1);
        cards.set_output(Some((end, 1)));
        let mut desk = cards.desk_side();
        let mut last: Option<Last> = None;
        let second = i64::from(RATE) / LEN;
        let (mut tape, mut figures) = (Vec::new(), Vec::new());
        for k in 0..18 * second {
            if k == 3 * second {
                last = Some(stage(1));
            } else if k == 8 * second {
                let mut longer = stage(2);
                if let Some(before) = &last {
                    longer.go_on_from(before);
                }
                last = Some(longer);
            } else if k == 13 * second {
                last = None;
            }
            let now = start_of(BASE + (k + 1) * LEN, RATE) + 200_000;
            let at = Moment {
                mono: now as i64,
                now,
                clock,
            };
            let due = desk.look(k as u64, at).expect("its time has come");
            let mut row: Vec<f32> = (0..LEN)
                .map(|i| (0.25 * (turn * (due.first - BASE + i) as f64).sin()) as f32)
                .collect();
            let mut late = 0;
            if let Some(last) = &mut last {
                last.process(&mut [&mut row[..]]);
                late = last.delay();
            }
            desk.play_at(&due, &[row], late, at);
            let mut mix = vec![0f32; LEN as usize];
            card.add_at(&mut mix, 1, 5_000_000, now, clock);
            tape.extend(mix);
            if [3, 8, 13, 18].contains(&((k + 1) / second)) && (k + 1) % second == 0 {
                let (end, _) = desk.out.as_ref().expect("the card");
                figures.push((end.taken_anew(), end.missing_samples()));
            }
        }
        assert!(figures.iter().all(|f| f.0 == figures[0].0), "{figures:?}");
        let missing: Vec<u64> = figures.windows(2).map(|f| f[1].1 - f[0].1).collect();
        assert_eq!(missing[..2], [0, 0], "on, and longer: {figures:?}");
        assert!(missing[2] <= 192, "off: {figures:?}");
        // No step in the tone from before it is on until it is off: no two samples lie
        // further apart than a tone of that height has them.
        let steepest = (0.25 * turn * 1.5) as f32;
        let from = 5 * RATE as usize / 2;
        let heard = &tape[from..13 * RATE as usize];
        assert!(heard.iter().any(|x| *x > 0.2));
        for (i, w) in heard.windows(2).enumerate() {
            let step = (w[1] - w[0]).abs();
            assert!(step < steepest, "{step} at sample {}", from + i);
        }
    }

    /// The transmitter's channels in the blocks and those of them that are routed, from
    /// the source's block on that is named first. (A route is taken away here before the
    /// transmitter leaves the channel out.)
    const CHANGES: [(i64, &[u16], &[u16]); 5] = [
        (0, &[0, 1], &[0, 1]),
        (700, &[0, 1, 2], &[0, 1, 2]),
        (740, &[0, 1, 2], &[1, 2]),
        (780, &[2, 1], &[1, 2]),
        (820, &[1], &[1]),
    ];

    /// Five seconds of a source with a tone on each of its three channels, on a desk in
    /// pretend time: blocks of 5 ms, 1 ms late, and 30 ms where `late` names them. After
    /// 900 blocks it is no longer routed. Gives what each of the desk's inputs got and the
    /// source's figures before the first change and before it goes.
    fn routed(
        changes: &[(i64, &[u16], &[u16])],
        late: &[i64],
        numbered: bool,
    ) -> (Vec<Vec<f32>>, [NetState; 2]) {
        const LEN: i64 = 240;
        const BASE: i64 = 48_000_000;
        const MS: i128 = 1_000_000;
        let tone = |channel: u16, sample: i64| {
            let hz = [440.0, 700.0, 1_000.0][usize::from(channel)];
            let t = sample as f64 / f64::from(RATE);
            (0.25 * (std::f64::consts::TAU * hz * t).sin()) as f32
        };
        let clock = Clock::Site(7);
        let moment = |now: Ns| Moment {
            mono: now as i64,
            now,
            clock,
        };
        let cards = DeskCards::new(RATE, BLOCK, 0);
        let mut desk = cards.desk_side();
        let (mut b, mut arrived) = (0, 0);
        let (mut held, mut map) = (Vec::new(), Vec::new());
        let mut heard = vec![Vec::new(); 3];
        let mut states = Vec::new();
        for k in 0..5 * i64::from(RATE) / BLOCK as i64 {
            let now = start_of(BASE + (k + 1) * BLOCK as i64, RATE);
            while b < 900 {
                let first = BASE + b * LEN;
                let way = if late.contains(&b) { 30 * MS } else { MS };
                let at = (start_of(first + LEN, RATE) + way).max(arrived);
                if at > now {
                    break;
                }
                arrived = at;
                if let Some((_, holds, routed)) = changes.iter().find(|c| c.0 == b) {
                    held = holds.to_vec();
                    map = (held.iter().enumerate())
                        .filter(|(_, c)| routed.contains(*c))
                        .map(|(i, c)| (i, *c))
                        .collect();
                }
                if b == 699 {
                    states.extend(cards.net_state());
                }
                let rows: Vec<Vec<f32>> = held
                    .iter()
                    .map(|c| (0..LEN).map(|i| tone(*c, b * LEN + i)).collect())
                    .collect();
                let channels = Channels {
                    rows: &rows,
                    numbers: Some(&held),
                };
                if numbered {
                    let account = Account::taken(first, RATE, clock).after(5_000_000);
                    let block = (&account, None);
                    cards.net_arrived_at("HOST (mic)", block, channels, &map, None, moment(at));
                } else {
                    let block = Unnumbered {
                        rate: RATE,
                        stamp: None,
                        room: FeedRoom::Desk,
                    };
                    let at = moment(at);
                    cards.unnumbered_arrived_at("HOST (mic)", block, channels, &map, None, at);
                }
                b += 1;
                if b == 900 {
                    states.extend(cards.net_state());
                    cards.net_gone("HOST (mic)");
                }
            }
            let due = desk.look(k as u64, moment(now)).expect("its time has come");
            let mut planar = vec![vec![0f32; BLOCK]; 3];
            desk.read_net(&due, &mut planar);
            for (all, input) in heard.iter_mut().zip(&planar) {
                all.extend_from_slice(input);
            }
        }
        assert!(desk.net.is_empty(), "it has faded out and gone");
        let states = <[NetState; 2]>::try_from(states).expect("looked at twice");
        (heard, states)
    }

    /// Routes from a source are added and removed while one of its channels plays on: the
    /// desk gets that one sample for sample as without the changes, and its figures are the
    /// same, also where the path has taught a long delay and where the source has no
    /// numbers. The others fade in and out, and so does all of it when the source goes.
    #[test]
    fn routes_added_and_removed_are_not_heard_in_the_channel_that_stays() {
        // (Late in three seconds running: two of them lie apart, so it stays learned.)
        for (late, numbered) in [
            (&[][..], true),
            (&[100, 300, 500][..], true),
            (&[][..], false),
            (&[100, 300, 500][..], false),
        ] {
            let what = format!("late {late:?}, numbered {numbered}");
            let (heard, [before, after]) = routed(&CHANGES, late, numbered);
            let (even, usual) = routed(&CHANGES[..1], late, numbered);
            let other = heard[1].iter().zip(&even[1]).position(|(a, b)| a != b);
            assert_eq!(other, None, "{what}: the first sample that is another");
            assert_eq!([&before, &after], [&usual[0], &usual[1]], "{what}");
            assert_eq!(before.missing_samples, after.missing_samples, "{what}");
            assert_eq!(after.blocks, 900, "{what}: counted on");
            if late.is_empty() {
                assert_eq!(after.missing_samples, 0, "{what}");
            } else {
                assert!(before.delay_ms > 30.0, "{what}: {before:?}");
            }
            for (input, sound) in heard.iter().enumerate() {
                let from = 690 * 240;
                let step = (sound[from..].windows(2))
                    .map(|w| (w[1] - w[0]).abs())
                    .fold(0.0, f32::max);
                assert!(step < 0.05, "{what}: a step of {step} on input {input}");
                assert!(sound[from..].iter().any(|x| x.abs() > 0.2), "{input}");
                // (From the end of the fade on.)
                assert!(sound[905 * 240..].iter().all(|x| *x == 0.0), "{what}");
            }
        }
    }

    #[test]
    fn sources_all_off_by_the_same_point_at_this_machine() {
        let of = |clock: &'static str, off: Option<f64>, away: bool| NetState {
            source: String::new(),
            blocks: 1,
            delay_ms: 0.0,
            needs_ms: 0.0,
            net_ms: 0.0,
            net_learned_ms: 0.0,
            safety_ms: 0.0,
            room: FeedRoom::Desk,
            missing_samples: 0,
            rises: 0,
            slow_rises: 0,
            clock_off_ms: off,
            clock_looks_right: false,
            way_or_clock_ms: None,
            clock,
            late_least_ms: off,
            clock_left_out: 0,
            clock_beside: 0,
            learned_from_kept_ms: None,
            dead_moments: 0,
            longest_dead_ms: 0.0,
            away,
        };
        let off = |ms: f64| of("not_believed", Some(ms), false);
        assert!(here_is_off(&[off(-3000.0), off(-3008.0)]));
        assert!(!here_is_off(&[off(-3000.0)]), "one cannot tell");
        assert!(!here_is_off(&[off(-3000.0), off(500.0)]), "each its own");
        // One that is believed: the clock here is right, theirs are not.
        let right = of("measured", None, false);
        assert!(!here_is_off(&[off(-3000.0), off(-3001.0), right.clone()]));
        // (Unless it has gone: it says nothing of now.)
        let gone = NetState {
            away: true,
            ..right
        };
        assert!(here_is_off(&[off(-3000.0), off(-3001.0), gone]));
        // A source on a clock of its own says nothing either way.
        let own = of("estimated", None, false);
        assert!(here_is_off(&[off(-3000.0), off(-3001.0), own]));
    }
}
