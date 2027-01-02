//! The program's sound, made with `idn-sound`: what the inputs, a desk and a
//! card bring waits in rings by its sample numbers, and the program is made from them a
//! small block at a time, as the time of each block comes. No picture has a part in when
//! that is: what the pictures say (this input from here on, that level) comes as a
//! [`Plan`] with the number of the sample it holds from, and while no picture is made the
//! last plan goes on.
//!
//! A number of the program's sound (its **place**) is a moment on the timeline the frame
//! clock's pictures are due on: sound at a place belongs to the picture due then. Two
//! figures are kept apart:
//!
//! - A voice's **delay**, in whole samples: how far after it was taken a source's sound is
//!   placed. It is what the source's picture is old when it is shown, and the delays that
//!   were asked for. It never changes while the voice plays; another delay is another
//!   voice, and the two crossfade.
//! - The **wait**: how long after its place a block is made. It is what the sources' paths
//!   need beyond their delays, in one [`Delay`], and at least what the pictures' say takes
//!   to come. Where the pictures leave late, it is so long that the sound is handed on with
//!   them, and no longer: what the sound waits after it (for a stretch to be full, in the
//!   last stage) is taken off. A longer wait only makes the next block later: no sample is
//!   stretched, left out or given twice for it.
//!
//! Both count on the mixes' own timeline, which a change of the machine's clock does not
//! touch ([`super::timed_clock`]).
//!
//! Everything here takes the time as an argument and waits for nothing. [`TimedMix`] takes
//! no memory after it is made: voices, suppressors and last stages are made elsewhere,
//! handed in, and handed back when they are done with ([`TimedMix::take_gone`]).
//!
//! What a mix makes can be read by another as one of its voices ([`TimedMix::tap`]): the
//! monitor hears the program's own sound so, by its numbers.

use super::timed_clock::{FollowSettings, INNER, Moment};
use idn_common::sync::LockOk as _;
use idn_dsp::denoise::{RateDenoiser, latency};
use idn_sound::conceal::{Conceal, ConcealSettings};
use idn_sound::counted::{CountSettings, Counted, stamp_of};
use idn_sound::dead::DeadMoments;
use idn_sound::delay::{Delay, Held, HoldSettings, LearnSettings, Learned, NetWait, Part as Adds};
use idn_sound::ends::{Grade, NetIn};
use idn_sound::fit::FitSettings;
use idn_sound::last::{Last, LastStats};
use idn_sound::needs::Needs;
use idn_sound::pause::{PAUSE_NS, Pause};
use idn_sound::ring::{Reader, Writer, ring};
use idn_sound::safety::Safety;
use idn_sound::still::Still;
use idn_sound::take::TakeSettings;
use idn_sound::time::{
    Account, Clock, Ns, SampleNo, Trip, length_ns, sample_at, samples_up, start_of,
};
use idn_sound::unheard::Unheard;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The most voices one plan names.
pub(super) const MOST_VOICES: usize = 32;

/// Plans that may wait for their time. With one more the oldest is in force at once, before
/// its sample: none is lost, and no memory is taken.
const PLANS: usize = 64;

/// How much sound from before a last stage gets when it takes over from another, in
/// nanoseconds: its gain is settled then.
const WARM_NS: i64 = 10_000_000;

/// The timings and limits of the program's sound.
#[derive(Clone, Copy, Debug)]
pub(super) struct TimedSettings {
    /// Samples made at a time.
    pub(super) block: usize,
    /// How much sound is handed on to the outputs at a time, in nanoseconds: its first
    /// sample waits that long for the last. A wait for the pictures is shorter by it.
    pub(super) hand_on_ns: i64,
    /// How much of such a stretch is taken off a wait for the pictures, in hundredths:
    /// with all of it the stretch's first sample leaves with its picture and its last a
    /// stretch ahead of its own, with none the last leaves with its picture and the first a
    /// stretch behind. Half: the middle leaves with its picture.
    pub(super) ahead_pct: u32,
    /// How much sound the rings keep, in nanoseconds: the longest delay that can be asked
    /// for, a picture's age, and how far behind the sound may be made.
    pub(super) kept_ns: i64,
    /// How much of what a mix beside the program made is kept for whoever hands it on, in
    /// nanoseconds.
    pub(super) side_kept_ns: i64,
    /// What is allowed on top of what a source's path is known and found to need: a share of
    /// that ([`SourceIn::sharing`]), and at least a fixed room. A mix that hears another
    /// has that least alone on top of the other's: the share is in the other's wait.
    pub(super) safety: Safety,
    /// How long after its place a block is made at least: what a picture's plan takes to
    /// come once the picture is due.
    pub(super) decide_ns: i64,
    /// A source whose picture's age changes by no more than this while it plays keeps its
    /// place.
    pub(super) near_ns: i64,
    /// Sound that is further behind than this is given up.
    pub(super) behind_ns: i64,
    /// For a source that gives no numbers: a hole in its own stamps longer than this is
    /// sound that was lost, unless it comes after all. Under it, stamps may jitter.
    pub(super) gap_ns: i64,
    /// A source of which nothing has come for this long has paused: what isn't there is not
    /// missing then.
    pub(super) pause_ns: i64,
    /// A stretch of sound that is handed on later than this after it was due is counted.
    pub(super) send_late_ns: i64,
    pub(super) follow: FollowSettings,
    pub(super) learn: LearnSettings,
    pub(super) hold: HoldSettings,
    pub(super) conceal: ConcealSettings,
    pub(super) fit: FitSettings,
    pub(super) take: TakeSettings,
}

impl Default for TimedSettings {
    fn default() -> Self {
        Self {
            block: 64,
            hand_on_ns: 10_000_000,
            ahead_pct: 50,
            kept_ns: 4_000_000_000,
            side_kept_ns: 1_000_000_000,
            safety: Safety::default(),
            decide_ns: 5_000_000,
            near_ns: 5_000_000,
            behind_ns: 1_000_000_000,
            gap_ns: 20_000_000,
            pause_ns: PAUSE_NS,
            send_late_ns: 10_000_000,
            follow: FollowSettings::default(),
            learn: LearnSettings::default(),
            hold: HoldSettings::default(),
            conceal: ConcealSettings::default(),
            fit: FitSettings::default(),
            take: TakeSettings::default(),
        }
    }
}

/// Where a source's sound is read: its two sides by number, and what its path needs.
pub(super) struct Tap {
    readers: [Reader; 2],
    /// Sound has gone into the rings.
    live: AtomicBool,
    /// What the path up to the rings needs, part by part, the safety included, and how
    /// often the source was taken anew.
    needs: Needs,
    /// The source's own stamps less the timeline, 100 ns (`i64::MIN`: not known).
    stamp: AtomicI64,
    /// How its clock is taken, for the state.
    trusted: Mutex<Option<Trusted>>,
    pub(super) faults: Faults,
}

/// What went wrong with a source's sound in the mixes that had it heard. Counted on the sound
/// thread.
#[derive(Default)]
pub(super) struct Faults {
    /// Samples that were not there when their time came.
    pub(super) missing: AtomicU64,
    /// Gaps covered to their end, and those that reached silence.
    pub(super) concealed: AtomicU64,
    pub(super) faded_out: AtomicU64,
}

/// How far a source's numbers are trusted ([`Grade`]), for the state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Trusted {
    pub(super) grade: Grade,
    /// The least by which its blocks were late in the last seconds
    /// ([`NetIn::late_least_ns`]).
    pub(super) late_least_ns: Option<i64>,
    /// While it is not believed, and that may as well be for a way here that takes long:
    /// the lateness allowed for ([`NetIn::way_or_clock_ns`]).
    pub(super) way_or_clock_ns: Option<i64>,
    /// While it is not believed: its clock looks right again, and is watched
    /// ([`NetIn::clock_looks_right`]).
    pub(super) looks_right: bool,
    /// Blocks whose sound was left out, as their numbers were far from right
    /// ([`NetIn::dropped`]), and those whose sound was played beside their numbers.
    pub(super) left_out: u64,
    pub(super) beside: u64,
    /// What is waited for its network, and what would be if nothing were set
    /// ([`SourceIn::waiting`]), in nanoseconds.
    pub(super) net_ns: i64,
    pub(super) net_learned_ns: i64,
    /// What is waited on top of what its path needs ([`Safety`]), in nanoseconds.
    pub(super) safety_ns: i64,
    /// Its network's dead moments ([`NetIn::dead_moments`]).
    pub(super) dead: DeadMoments,
    /// Its sound arrives, and nothing of it is heard ([`Unheard`]).
    pub(super) not_heard: bool,
    /// It names a clock that isn't known here since a moment ago: placed by its count of
    /// samples from what came before.
    pub(super) carried: bool,
}

impl Tap {
    /// Of these two sides. Nothing is known of the path yet.
    fn new(readers: [Reader; 2]) -> Tap {
        Tap {
            readers,
            live: AtomicBool::new(false),
            needs: Needs::default(),
            stamp: AtomicI64::new(i64::MIN),
            trusted: Mutex::new(None),
            faults: Faults::default(),
        }
    }

    /// What the path up to the rings needs.
    pub(super) fn needs(&self) -> Delay {
        self.needs.now()
    }

    /// How its clock is taken. `None`: nothing has arrived, or it is no source of its own
    /// (another mix). Not for the sound thread.
    pub(super) fn trusted(&self) -> Option<Trusted> {
        *self.trusted.lock_ok()
    }

    /// Whether its sound is placed by when it arrives, its numbers being of another clock or
    /// rate, not believed, or none. What a source took off its numbers is not taken off its
    /// place then. False before anything arrived. Not for the sound thread.
    ///
    /// One case is told wrongly: a source that stops being believed after a jump of its
    /// clock, and whose way is known, goes on by count at its numbers' place, which has
    /// what it took off. It is not measured any more, so that is taken off once more (a
    /// desk's last stage: 1 ms early) for as long as it stays so.
    pub(super) fn by_arrival(&self) -> bool {
        self.trusted().is_some_and(|t| t.grade != Grade::Measured)
    }

    /// For a test: its left side from number `first` on, if all of it is there.
    #[cfg(test)]
    pub(super) fn left(&self, first: SampleNo, len: usize) -> Option<Vec<f32>> {
        let mut x = vec![0.0; len];
        self.readers[0].read(first, &mut x).whole().then_some(x)
    }

    /// Where a moment the source stamped `stamp` (100 ns) lies on the timeline, 100 ns.
    /// `None` before any sound told.
    pub(super) fn on_timeline(&self, stamp: i64) -> Option<i64> {
        match self.stamp.load(Ordering::Relaxed) {
            i64::MIN => None,
            off => Some(stamp.saturating_sub(off)),
        }
    }

    /// Whether the sound of a moment from number `first` on is there, whole.
    pub(super) fn has(&self, first: SampleNo) -> bool {
        let mut look = [0f32; 64];
        self.live.load(Ordering::Acquire) && self.readers[0].read(first, &mut look).whole()
    }
}

/// The receiving side of a source: what arrives goes into its rings at its numbers. On the
/// thread that receives (the first block of a source takes memory, and one that makes it be
/// taken another way).
///
/// What it is given is placed on the mixes' own timeline ([`super::timed_clock`]). A source
/// that begins to name another clock has the same sound as before: it goes on where it was, by
/// the figure of the clock it names now, or by its count of samples while that clock isn't
/// known here (this machine, or the source, is a moment ahead with the change). Where that
/// lasts, it is taken the other way beside the one it is on, and the mixes crossfade over.
pub(super) struct SourceIn {
    rate: u32,
    settings: TimedSettings,
    way: Way,
    /// How its numbers are brought to that way, and its last block. `None`: nothing came yet.
    going: Option<(Takes, Before)>,
    /// The way it is about to be taken, and since when.
    beside: Option<Box<(Way, Takes, Ns)>>,
    /// The way it was taken before, kept up until then for the crossfade.
    leaving: Option<Box<(Way, Takes, Ns)>>,
    /// Nobody has been told of the tap yet.
    fresh: bool,
    /// For a source that gives no numbers: its samples counted, on a clock of its own.
    counted: Counted,
    /// How long a source's network is waited for, as it is set now.
    wait: Arc<Mutex<NetWait>>,
    /// The share of its own way's delay that is waited on top, in hundredths, as it is set now.
    share: Arc<AtomicU32>,
    /// The round trip of the connection its blocks come over.
    trip: Option<Trip>,
    /// When the thread that makes the sound stood still: what came meanwhile was not late on
    /// its way.
    still: Arc<Still>,
}

/// A source's rings, and what fills them.
struct Way {
    net: NetIn,
    still: Arc<Still>,
    /// How long blocks wait here before they are taken up: the loop that takes them may have
    /// a picture to see to first. That is no lateness of the network's, but the mixes have to
    /// wait for it all the same.
    held: Learned,
    /// How often that turned out to have been so at the source's beginning only
    /// ([`Learned::start_over`]).
    held_anew: u64,
    /// What is allowed for the network as of the last block, and what would be if nothing
    /// were set, in nanoseconds.
    net_ns: i64,
    net_learned_ns: i64,
    /// What was allowed on top as of the last block, as it is set and in nanoseconds.
    safety: Option<Safety>,
    safety_ns: i64,
    /// Whether its sound arrives and all of it is missing in the mixes that have it heard.
    unheard: Unheard,
    tap: Arc<Tap>,
}

/// How a source's numbers are brought to those its rings are filled by.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Takes {
    /// The clock and the rate its blocks name.
    named: Clock,
    rate: u32,
    /// The clock they are numbered by from here on, and what is taken off the numbers.
    told: Clock,
    shift: i64,
    /// Since when it is placed by its count of samples only.
    carried: Option<Ns>,
}

impl Takes {
    /// `account` as it is numbered from here on.
    fn of(&self, account: &Account) -> Account {
        Account {
            first: account.first.saturating_sub(self.shift),
            clock: self.told,
            ..*account
        }
    }

    /// How sound numbered by `named` is taken with nothing from before to go on from: by the
    /// figure of that clock, or as a source on a clock of its own.
    fn anew(named: Clock, rate: u32, at: &Moment) -> Takes {
        let known = at.shifts(named, rate).next();
        Takes {
            named,
            rate,
            told: match known {
                Some(_) => INNER,
                // (Nobody else's clock is the mixes' timeline, whatever it is called.)
                None if named == INNER => Clock::Unlocked,
                None => named,
            },
            shift: known.unwrap_or(0),
            carried: None,
        }
    }
}

/// A source's last block.
#[derive(Clone, Copy, Debug)]
struct Before {
    /// The number after its last sample, as it was taken.
    next: SampleNo,
    /// How old it was when it came, in nanoseconds.
    off_ns: i64,
    came: Ns,
    length_ns: i64,
}

/// How the block `account`, come at `at`, is taken: the last one having been taken as `was`
/// says, and `before` what is known of it.
fn takes_next(
    was: &Takes,
    before: &Before,
    account: &Account,
    at: &Moment,
    follow: &FollowSettings,
) -> Takes {
    let (named, rate) = (account.clock, account.rate);
    let anew = || Takes::anew(named, rate, at);
    if rate != was.rate {
        return anew();
    }
    // Whether the numbers go on from those before, less `shift`; and whether the block is as
    // old as those before were.
    let counts_on = |shift: i64| {
        let off = account.first.saturating_sub(shift);
        off.saturating_sub(before.next).saturating_abs() <= samples_up(follow.counts_on_ns, rate)
    };
    let as_old = |shift: i64| {
        let first = account.first.saturating_sub(shift);
        let off = age_ns(&Account { first, ..*account }, at.now);
        off.saturating_sub(before.off_ns).saturating_abs() <= follow.as_old_ns
    };
    let known = |fits: &dyn Fn(i64) -> bool| at.shifts(named, rate).find(|s| fits(*s));
    let same = named == was.named;
    let mut since = at.now;
    if same && was.carried.is_none() {
        if was.told != INNER {
            // On a clock of its own, unless it has become this machine's.
            if known(&|_| true).is_none() {
                return *was;
            }
        } else if known(&|s| s == was.shift).is_some() {
            // By the clock it was on. That may have been set, and the source may be told of
            // it later than this machine: its numbers then go on by the other figure.
            let shift = if counts_on(was.shift) {
                was.shift
            } else if let Some(other) = known(&counts_on) {
                other
            } else if as_old(was.shift) {
                was.shift
            } else {
                known(&as_old).unwrap_or(was.shift)
            };
            return Takes { shift, ..*was };
        } else {
            // That clock is not this machine's for so long that it was let go.
            since -= Ns::from(follow.carry_ns);
        }
    }
    let carried = same && was.carried.is_some();
    let due_in = before.length_ns.saturating_add(follow.stood_ns);
    if !carried && at.now - before.came > Ns::from(due_in) {
        return anew();
    }
    // Another clock's numbers, for sound that goes on.
    if was.told == INNER
        && let Some(shift) = known(&as_old)
    {
        return Takes { shift, ..anew() };
    }
    if carried {
        return *was;
    }
    Takes {
        named,
        shift: account.first.saturating_sub(before.next),
        carried: Some(since),
        ..*was
    }
}

/// How old a block is at `now`, in nanoseconds: since it was there at the earliest.
fn age_ns(account: &Account, now: Ns) -> i64 {
    (now - account.earliest()).clamp(Ns::from(i64::MIN), Ns::from(i64::MAX)) as i64
}

impl Way {
    /// `still`: [`SourceIn::excused_by`].
    fn new(rate: u32, settings: &TimedSettings, still: &Arc<Still>) -> Way {
        let room = samples_up(settings.kept_ns, rate).max(64) as usize;
        let ((left, l), (right, r)) = (ring(room), ring(room));
        let held = LearnSettings {
            first_ns: 0,
            wait: NetWait::Auto,
            ..settings.learn
        };
        let mut net = NetIn::new(
            rate,
            vec![left, right],
            settings.learn,
            settings.fit,
            settings.take,
        );
        net.excused_by(still.clone());
        Way {
            net,
            still: still.clone(),
            held: Learned::new(held),
            held_anew: 0,
            net_ns: 0,
            net_learned_ns: 0,
            safety: None,
            safety_ns: 0,
            unheard: Unheard::default(),
            tap: Arc::new(Tap::new([l, r])),
        }
    }

    /// A block that came at `at`, `account` as this way numbers it: both `sides`, with the
    /// source's own `stamp` of the first sample (100 ns). For a program at `rate`.
    fn arrived(
        &mut self,
        account: &Account,
        stamp: Option<i64>,
        sides: [&[f32]; 2],
        at: &Moment,
        (rate, safety): (u32, Safety),
    ) {
        let (now, len) = (at.now, sides[0].len().min(sides[1].len()));
        let left_out = self.net.left_out();
        let late = self.net.arrived(account, &sides[..], now, INNER);
        // (Not for the time in which the mixes stood still as well.)
        let stood = self.still.within(now, now + Ns::from(at.held_ns));
        self.held.note((at.held_ns - stood).max(0), now);
        self.held_anew += u64::from(self.held.start_over());
        let missing = self.tap.faults.missing.load(Ordering::Relaxed);
        self.unheard.note(missing, rate, now);
        // (A block whose numbers were left out tells nothing of the time.)
        if let Some(stamp) = stamp
            && self.net.left_out() == left_out
        {
            // The end of the block on the timeline, as its sound is placed: by its numbers
            // where they are taken as they are, else by when it was to arrive. (A source
            // that names this machine's clock and is not believed is of the second kind:
            // its pictures would be placed by the wrong clock otherwise, its sound not.)
            let end = if self.net.grade() == Some(Grade::Measured) {
                start_of(account.first + len as i64, rate)
            } else {
                now - i128::from(late)
            };
            let stamped = stamp + length_ns(len as i64, account.rate) / 100;
            self.tap
                .stamp
                .store(stamped - (end / 100) as i64, Ordering::Relaxed);
        }
        let needs = self
            .net
            .needs(now)
            .with(Adds::Processing, self.held.need(now));
        let needs = safety.on(needs, self.net.wait());
        // (Set to another share: the mixes go to the new wait at once, as for the network's.)
        let before = self.safety.replace(safety);
        self.held_anew += u64::from(before.is_some_and(|before| before != safety));
        self.safety_ns = needs.part(Adds::Safety);
        self.net_ns = needs.part(Adds::Network);
        self.net_learned_ns = self.net.own_need(now);
        // (Another wait for the network, and one that turned out not to be needed, is as good
        // as a source taken anew here: the mixes let go of the wait it made at once, and no
        // sample is touched for it.)
        let anew = self.net.taken_anew() + self.net.waits_anew() + self.held_anew;
        self.tap.needs.tell(&needs, anew);
        self.tap.live.store(self.net.wrote(), Ordering::Release);
    }

    /// How its clock is taken, told for the state.
    fn say_trusted(&self, carried: bool) {
        // (Being read this moment: told with the next block.)
        if let Some(mut trusted) = self.tap.trusted.try_lock_ok() {
            *trusted = self.net.grade().map(|grade| Trusted {
                grade,
                late_least_ns: self.net.late_least_ns(),
                way_or_clock_ns: self.net.way_or_clock_ns(),
                looks_right: self.net.clock_looks_right(),
                left_out: self.net.dropped(),
                beside: self.net.left_out().saturating_sub(self.net.dropped()),
                net_ns: self.net_ns,
                net_learned_ns: self.net_learned_ns,
                safety_ns: self.safety_ns,
                dead: self.net.dead_moments(),
                not_heard: self.unheard.told(),
                carried,
            });
        }
    }
}

impl SourceIn {
    /// For a program at `rate`.
    pub(super) fn new(rate: u32, settings: TimedSettings) -> Self {
        let still = Arc::default();
        SourceIn {
            rate,
            settings,
            way: Way::new(rate, &settings, &still),
            still,
            going: None,
            beside: None,
            leaving: None,
            fresh: true,
            counted: Counted::new(CountSettings {
                gap_ns: settings.gap_ns,
                ..CountSettings::default()
            }),
            wait: Arc::default(),
            share: Arc::new(AtomicU32::new(settings.safety.share_pct)),
            trip: None,
        }
    }

    /// The same, its network waited for as `wait` says at each block. (Until this is said,
    /// for as long as was learned.)
    pub(super) fn waiting(mut self, wait: Arc<Mutex<NetWait>>) -> Self {
        self.wait = wait;
        self
    }

    /// The same, `share` hundredths of its own way's delay being waited on top at each block
    /// ([`Safety`]; until this is said, as the settings have it).
    pub(super) fn sharing(mut self, share: Arc<AtomicU32>) -> Self {
        self.share = share;
        self
    }

    /// The same, `still` being told of each look of the thread that makes the sound: what a
    /// block is late by because the program stood still is not learned as the network's.
    /// Before its first block.
    pub(super) fn excused_by(mut self, still: Arc<Still>) -> Self {
        self.way.net.excused_by(still.clone());
        self.way.still = still.clone();
        self.still = still;
        self
    }

    /// The round trip of the connection the blocks from here on come over (`AudioIn::trip`):
    /// said before each.
    pub(super) fn over(&mut self, trip: Option<Trip>) {
        self.trip = trip;
    }

    /// The source was connected to (again): it may be another program by now.
    pub(super) fn connected(&mut self) {
        self.counted.another_connection();
    }

    /// Where its sound is read.
    pub(super) fn tap(&self) -> Arc<Tap> {
        self.way.tap.clone()
    }

    /// A block arrived at `at`: both `sides` at `rate`, with the source's `account` where it
    /// gives one, and its own `stamp` of the first sample (100 ns). True when
    /// [`tap`](Self::tap) is another than before: at the first block, and when it is taken
    /// another way from here on. The tap before goes on for a moment then.
    pub(super) fn arrived(
        &mut self,
        account: Option<&Account>,
        rate: u32,
        stamp: Option<i64>,
        sides: [&[f32]; 2],
        at: &Moment,
    ) -> bool {
        let len = sides[0].len().min(sides[1].len());
        if len == 0 || rate == 0 {
            return false;
        }
        let account = match account {
            Some(a) if a.rate == rate => *a,
            _ => {
                let stamp = stamp.and_then(stamp_of);
                self.counted.account(stamp, rate, len, at.now)
            }
        };
        let follow = self.settings.follow;
        let takes = match &self.going {
            Some((was, before)) => takes_next(was, before, &account, at, &follow),
            None => Takes::anew(account.clock, rate, at),
        };
        self.look_beside(&takes, at);
        let safety = Safety {
            share_pct: self.share.load(Ordering::Relaxed),
            ..self.settings.safety
        };
        let how = (self.rate, safety);
        let wait = *self.wait.lock_ok();
        let taken = takes.of(&account);
        self.way.net.set_wait(wait, at.now);
        self.way.net.follow_trip(self.trip, at.now);
        self.way.arrived(&taken, stamp, sides, at, how);
        // (One placed by its arrivals anyway loses nothing by being carried.)
        let carried = takes.carried.is_some() && takes.told == INNER;
        self.way.say_trusted(carried);
        self.going = Some((
            takes,
            Before {
                next: taken.first.saturating_add(len as i64),
                off_ns: age_ns(&taken, at.now),
                came: at.now,
                length_ns: length_ns(len as i64, rate),
            },
        ));
        if let Some((way, takes, _)) = self.beside.as_deref_mut() {
            way.net.set_wait(wait, at.now);
            way.net.follow_trip(self.trip, at.now);
            way.arrived(&takes.of(&account), stamp, sides, at, how);
        }
        self.leaving.take_if(|l| {
            let (_, takes, until) = &**l;
            at.now >= *until || (takes.named, takes.rate) != (account.clock, rate)
        });
        if let Some((way, takes, _)) = self.leaving.as_deref_mut() {
            way.net.follow_trip(self.trip, at.now);
            way.arrived(&takes.of(&account), stamp, sides, at, how);
        }
        self.change_over(at);
        std::mem::take(&mut self.fresh)
    }

    /// Whether the source, its next block taken as `takes` says, is to be taken another way:
    /// begun beside the one it is on.
    fn look_beside(&mut self, takes: &Takes, at: &Moment) {
        let follow = self.settings.follow;
        let anew = Takes::anew(takes.named, takes.rate, at);
        // Carried, and for how long that may last. (By its arrivals here and there: there is
        // nothing to be gained.)
        let due = takes.carried.is_some_and(|since| {
            let most = match (anew.told == INNER, takes.told == INNER) {
                (true, _) => follow.unlike_ns,
                (false, true) => follow.carry_ns,
                (false, false) => i64::MAX,
            };
            at.now - since >= Ns::from(most)
        });
        if !due {
            self.beside = None;
        } else if self.beside.as_ref().is_none_or(|b| b.1 != anew) {
            let way = Way::new(self.rate, &self.settings, &self.still);
            self.beside = Some(Box::new((way, anew, at.now)));
        }
    }

    /// Changes over to the way that was begun beside, once that has enough sound for any voice.
    fn change_over(&mut self, at: &Moment) {
        let follow = self.settings.follow;
        let ready = |b: &mut Box<(Way, Takes, Ns)>| {
            b.0.net.wrote() && at.now - b.2 >= Ns::from(follow.beside_ns)
        };
        let Some(beside) = self.beside.take_if(ready) else {
            return;
        };
        let Some((was, before)) = &mut self.going else {
            return;
        };
        let (way, takes, _) = *beside;
        // (The count goes on in the numbers of the new way.)
        before.next = before
            .next
            .saturating_add(was.shift)
            .saturating_sub(takes.shift);
        before.off_ns = before
            .off_ns
            .saturating_add(length_ns(takes.shift - was.shift, takes.rate));
        let old = std::mem::replace(&mut self.way, way);
        let until = at.now + Ns::from(follow.leaving_ns);
        self.leaving = Some(Box::new((old, *was, until)));
        *was = takes;
        self.way.say_trusted(false);
        self.fresh = true;
    }
}

/// A level on its way to another, in even steps.
#[derive(Clone, Copy, Debug)]
struct Ramp {
    now: f32,
    to: f32,
    left: u32,
}

impl Ramp {
    fn at(level: f32) -> Self {
        Ramp {
            now: level,
            to: level,
            left: 0,
        }
    }

    /// To `level` over the next `over` samples. (On its way there already, it goes on.)
    fn go(&mut self, level: f32, over: u32) {
        if level != self.to {
            (self.to, self.left) = (level, over.max(1));
        }
    }

    /// The next sample's level.
    fn next(&mut self) -> f32 {
        if self.left > 0 {
            self.now += (self.to - self.now) / self.left as f32;
            self.left -= 1;
            if self.left == 0 {
                self.now = self.to;
            }
        }
        self.now
    }
}

/// One source in the program, at one delay.
pub(super) struct Voice {
    id: u64,
    tap: Arc<Tap>,
    /// How often its source was taken anew, as last seen.
    anew: u64,
    /// The sound at place `p` is the source's sample `p - delay`.
    delay: i64,
    sides: [Conceal; 2],
    /// Whether what isn't there was ever sent (the two sides come together).
    pause: Pause,
    level: Ramp,
    /// No longer wanted: let go once it is silent.
    going: bool,
}

impl Voice {
    /// `tap`'s sound placed `delay` samples after it was taken, silent until a plan names
    /// `id`. Ids go up. Takes memory: not on the sound thread.
    pub(super) fn new(
        id: u64,
        tap: Arc<Tap>,
        delay: i64,
        rate: u32,
        settings: &TimedSettings,
    ) -> Voice {
        let side = || Conceal::new(rate, settings.conceal);
        Voice {
            id,
            anew: tap.needs.anew(),
            tap,
            delay,
            sides: [side(), side()],
            pause: Pause::new(samples_up(settings.pause_ns, rate)),
            level: Ramp::at(0.0),
            going: false,
        }
    }
}

/// A tap's address: what a source is known by again.
fn address(tap: &Arc<Tap>) -> usize {
    Arc::as_ptr(tap) as usize
}

/// What the program's sound is from a sample on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Plan {
    /// The place it holds from. Where that has been made already: from the next sample on.
    pub(super) at: SampleNo,
    /// The clock that place is counted by.
    pub(super) clock: Clock,
    /// The voices heard, each with its level: the first `n`.
    pub(super) voices: [(u64, f32); MOST_VOICES],
    pub(super) n: usize,
    /// The newest voice there was as this was made: later ones are not meant by it.
    pub(super) newest: u64,
    /// How many samples a voice takes to its new level.
    pub(super) fade: u32,
    /// The program's level, and how many samples it takes there.
    pub(super) gain: f32,
    pub(super) gain_over: u32,
    /// Noise suppression on.
    pub(super) clean: bool,
    /// How long after they are due the pictures leave. The sound waits so long that each
    /// stretch of it is handed on with the picture of its first sample.
    pub(super) pictures_ns: i64,
}

impl Plan {
    /// Silence from `at` on.
    pub(super) fn silent(at: SampleNo, clock: Clock) -> Plan {
        Plan {
            at,
            clock,
            voices: [(0, 0.0); MOST_VOICES],
            n: 0,
            newest: 0,
            fade: 1,
            gain: 1.0,
            gain_over: 1,
            clean: false,
            pictures_ns: 0,
        }
    }

    /// One more voice at a level. False when there is no place for it.
    pub(super) fn hear(&mut self, id: u64, level: f32) -> bool {
        let Some(place) = self.voices.get_mut(self.n) else {
            return false;
        };
        *place = (id, level);
        self.n += 1;
        self.newest = self.newest.max(id);
        true
    }

    fn level_of(&self, id: u64) -> Option<f32> {
        let voices = &self.voices[..self.n];
        voices.iter().find(|v| v.0 == id).map(|v| v.1)
    }

    /// Whether it says the same, from whichever sample on.
    pub(super) fn says(&self, other: &Plan) -> bool {
        Plan {
            at: other.at,
            ..*self
        } == *other
    }
}

/// Both sides' noise suppression.
pub(super) type Nets = Box<[RateDenoiser; 2]>;

/// What is handed to a mix on the sound thread, and what it is done with handed back.
// (Held as they are: boxed, the sound thread would free the plans.)
#[allow(clippy::large_enum_variant)]
pub(super) enum Order {
    /// A voice the next plans may name.
    Voice(Voice),
    Plan(Plan),
    Nets(Nets),
    /// The last stage its sound ends in from here on; `None`: in none.
    Last(Option<Box<Last>>),
}

/// A stretch of the program's sound that was made: it is in the program's rings, at the
/// numbers its account names.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Given {
    /// Its first sample's place, and how long after it that sample was there at the
    /// earliest: the wait, and the block it was made in.
    pub(super) account: Account,
    pub(super) len: usize,
}

impl Given {
    /// `next` joined to this, when it goes on where this ends. False when it does not.
    pub(super) fn join(&mut self, next: &Given) -> bool {
        let (a, b) = (&mut self.account, &next.account);
        if b.first != a.first + self.len as i64 || b.clock != a.clock || b.rate != a.rate {
            return false;
        }
        // (The first sample waits until the last is there.)
        let waited = length_ns(self.len as i64, a.rate).clamp(0, i64::from(u32::MAX)) as u32;
        a.added_ns = a.added_ns.max(b.added_ns.saturating_add(waited));
        self.len += next.len;
        true
    }
}

/// What a step came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Step {
    /// This much more of the program's sound is there.
    Given(Given),
    /// A block was made and nothing came of it yet (suppression fills up).
    Again,
    /// Nothing to do for this long, in nanoseconds.
    Wait(i64),
}

/// How it is going, for the state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Figures {
    /// The wait in force, in nanoseconds, and the one wanted, part by part.
    pub(super) wait_ns: i64,
    pub(super) wanted: Delay,
    /// How often the wait had to rise.
    pub(super) rises: u64,
    /// Samples of the voices heard that were not there when their time came. Not what lies
    /// before a source's first sound: that was never sent.
    pub(super) missing: u64,
    /// How often the numbering began.
    pub(super) starts: u64,
    /// Samples given up as they were too far behind.
    pub(super) skipped: u64,
    /// Plans that came after the sample they were to hold from had been made.
    pub(super) late_plans: u64,
    /// What the last stage has done since it was set, and what it holds the sound back by,
    /// in samples.
    pub(super) last: LastStats,
    pub(super) last_late: usize,
}

/// The noise suppression's part.
struct Cleaning {
    nets: Option<Nets>,
    /// A plan has asked for the suppressors that are there.
    asked: bool,
    on: bool,
    /// What it holds the sound back by, in samples: 0 until it was first on, and kept from
    /// then on, so that it goes and comes back with no step in the numbers.
    late: usize,
    /// Samples the suppressors have had, up to when their sound is used, and how much of
    /// what is heard is theirs, 0 to 1.
    had: usize,
    share: f32,
}

/// The program's sound, made by number. See the module's text.
pub(super) struct TimedMix {
    rate: u32,
    settings: TimedSettings,
    clock: Option<Clock>,
    /// The place of the next sample to be mixed, and of the next to be given.
    next: SampleNo,
    out_next: SampleNo,
    voices: Vec<Voice>,
    plans: VecDeque<Plan>,
    gain: Ramp,
    /// Whether a plan has set the gain yet.
    gained: bool,
    pictures_ns: i64,
    held: Held,
    /// The source whose need the wait in force rose to (its tap's address, only to know
    /// it again), if it was a source's.
    raised_by: Option<usize>,
    /// How often the wait began anew, for whoever hears this mix as a voice.
    anew: u64,
    /// By how much the wait went back at once, in nanoseconds, until what is due by that
    /// is made: so far the sound is not behind.
    back_ns: i64,
    cleaning: Cleaning,
    /// How much later the suppressed sound is, in samples.
    net_late: usize,
    /// The mix before its gain, and the gain, each by place: what is given is read from
    /// them, held back where suppression is.
    mixed: [(Writer, Reader); 2],
    gains: (Writer, Reader),
    /// The sound at its level, as the last stage takes it, and the place after the last
    /// sample there.
    whole: [(Writer, Reader); 2],
    whole_next: SampleNo,
    /// The last stage, and the place of the next sample it is to have.
    last: Option<Box<Last>>,
    last_next: SampleNo,
    program: [Writer; 2],
    /// The program's sound as another mix hears it.
    tap: Arc<Tap>,
    block: [Vec<f32>; 2],
    theirs: [Vec<f32>; 2],
    levels: Vec<f32>,
    scratch: Vec<f32>,
    gaps: Vec<Range<usize>>,
    gone: Vec<Order>,
    figures: Figures,
}

impl TimedMix {
    /// For a program at `rate`, and where its sound is read by its numbers.
    pub(super) fn new(rate: u32, settings: TimedSettings) -> (TimedMix, [Reader; 2]) {
        let settings = TimedSettings {
            block: settings.block.clamp(16, 1024),
            ..settings
        };
        let k = settings.block;
        let net_late = latency(rate);
        let room = samples_up(settings.kept_ns, rate).max(64) as usize;
        let ((left, l), (right, r)) = (ring(room), ring(room));
        let short = || ring(2 * net_late + 8 * k);
        let mix = TimedMix {
            rate,
            settings,
            clock: None,
            next: 0,
            out_next: 0,
            voices: Vec::with_capacity(4 * MOST_VOICES),
            plans: VecDeque::with_capacity(PLANS),
            gain: Ramp::at(1.0),
            gained: false,
            pictures_ns: 0,
            held: Held::new(settings.hold),
            raised_by: None,
            anew: 0,
            back_ns: 0,
            cleaning: Cleaning {
                nets: None,
                asked: false,
                on: false,
                late: 0,
                had: 0,
                share: 0.0,
            },
            net_late,
            mixed: [short(), short()],
            gains: short(),
            whole: [short(), short()],
            whole_next: 0,
            last: None,
            last_next: 0,
            program: [left, right],
            tap: Arc::new(Tap::new([l.clone(), r.clone()])),
            block: [vec![0.0; k], vec![0.0; k]],
            theirs: [vec![0.0; k], vec![0.0; k]],
            levels: vec![0.0; k],
            scratch: vec![0.0; k],
            gaps: Vec::with_capacity(k / 2 + 2),
            gone: Vec::with_capacity(8 * MOST_VOICES),
            figures: Figures::default(),
        };
        (mix, [l, r])
    }

    /// Where another mix reads what this one makes: a voice at no delay has the same sound
    /// at the same places.
    pub(super) fn tap(&self) -> Arc<Tap> {
        self.tap.clone()
    }

    /// Something handed in.
    pub(super) fn order(&mut self, order: Order) {
        match order {
            Order::Voice(v) if self.voices.len() < self.voices.capacity() => self.voices.push(v),
            // (Out of all proportion: handed back unheard.)
            Order::Voice(v) => self.put_gone(Order::Voice(v)),
            Order::Plan(mut p) => {
                if self.clock.is_some_and(|c| c != p.clock) {
                    // Of a clock that is gone: the next is of the new one.
                    return;
                }
                if self.clock.is_some() && p.at < self.next {
                    self.figures.late_plans += 1;
                }
                if let Some(last) = self.plans.back() {
                    p.at = p.at.max(last.at);
                }
                if self.plans.len() == PLANS
                    && let Some(first) = self.plans.pop_front()
                {
                    self.apply(&first);
                }
                self.plans.push_back(p);
            }
            Order::Nets(nets) => {
                self.cleaning.late = self.net_late;
                // (Kept until a plan has said what is wanted now.)
                self.cleaning.asked = false;
                if self.cleaning.nets.is_some() {
                    // (Those before are still at work: they go on.)
                    self.put_gone(Order::Nets(nets));
                } else {
                    self.cleaning.nets = Some(nets);
                    (self.cleaning.had, self.cleaning.share) = (0, 0.0);
                }
            }
            Order::Last(last) => {
                // The next sample given is the one after the last given, whatever the two
                // stages hold back: the new one has the sound from before it over again.
                let warm = last.as_ref().map_or(0, |_| {
                    samples_up(WARM_NS, self.rate).min(self.net_late as i64)
                });
                self.last_next = self.out_next - warm;
                if let Some(old) = std::mem::replace(&mut self.last, last) {
                    self.put_gone(Order::Last(Some(old)));
                }
            }
        }
    }

    /// A voice, suppressors or a last stage no longer used, to be let go where memory may be freed.
    pub(super) fn take_gone(&mut self) -> Option<Order> {
        self.gone.pop()
    }

    /// [`take_gone`](Self::take_gone)'s back: there was no place for it.
    pub(super) fn put_gone(&mut self, order: Order) {
        self.gone.push(order);
    }

    /// How it is going.
    pub(super) fn figures(&self) -> Figures {
        Figures {
            wait_ns: self.held.ns(),
            rises: self.held.rises(),
            last: self.last.as_ref().map(|l| l.stats()).unwrap_or_default(),
            last_late: self.last_late(),
            ..self.figures
        }
    }

    /// What the last stage holds the sound back by, in samples.
    fn last_late(&self) -> usize {
        self.last.as_ref().map_or(0, |l| l.delay())
    }

    /// The next block, if its time has come at `now`, read from `clock`.
    pub(super) fn step(&mut self, now: Ns, clock: Clock) -> Step {
        let behind = i128::from(self.settings.behind_ns.max(1));
        // Another clock, or its time was set back: numbered anew from now.
        if self.clock != Some(clock) || start_of(self.next, self.rate) - now > behind {
            self.begin(now, clock);
        }
        let before = self.held.ns();
        let back = self.source_taken_anew();
        self.figures.wanted = self.wanted();
        let floor = self.floor();
        let over = self.over().map(|(v, ns)| (address(&v.tap), ns));
        let wanted = over.map_or(floor, |o| o.1.max(floor));
        let wait = self.held.follow(wanted, now);
        if back {
            self.back_ns = self.back_ns.saturating_add((before - wait).max(0));
        }
        if back || wait > before {
            self.raised_by = over.filter(|o| o.1 >= floor).map(|o| o.0);
        }
        self.say_needs(wait);
        let k = self.settings.block as i64;
        let due = |next: SampleNo| start_of(next + k, self.rate) + i128::from(wait);
        let to_go = due(self.next) - now;
        if to_go > 0 {
            self.back_ns = 0;
            return Step::Wait(to_go.min(i128::from(i64::MAX)) as i64);
        }
        if -to_go > behind + i128::from(self.back_ns) {
            let samples = samples_up((-to_go).min(i128::from(i64::MAX)) as i64, self.rate);
            let on = samples / k * k;
            self.next += on;
            self.figures.skipped += on as u64;
        }
        let first = self.next;
        let ready = due(first);
        self.mix(first);
        self.next = first + k;
        self.give(first, ready, clock)
    }

    /// The shortest wait, whatever the sources need: what the pictures' say takes to come,
    /// and so long that the sound leaves with its picture. Sound is handed on in stretches,
    /// each once its last sample is through the suppression and the last stage: that much
    /// after the wait its first sample leaves, and each later one as much less as it is
    /// later. So the suppression and the last stage come off the pictures' wait, and of the
    /// stretch the share [`TimedSettings::ahead_pct`] says.
    fn floor(&self) -> i64 {
        let s = &self.settings;
        let k = s.block as i64;
        let stretch = samples_up(s.hand_on_ns, self.rate).max(1);
        // (Whole blocks are joined.)
        let stretch = (stretch + k - 1) / k * k;
        let off = stretch * i64::from(s.ahead_pct.min(100)) / 100;
        let late = (self.cleaning.late + self.last_late()) as i64;
        let after = length_ns(off + late, self.rate);
        s.decide_ns.max(self.pictures_ns.saturating_sub(after))
    }

    /// Whether the source the wait in force is for is taken anew: another way, or its
    /// clock was set; or how long its network is waited for was set anew, or what was late at
    /// its beginning turned out not to be needed. What it needed before counts no more, so
    /// the wait begins anew.
    /// What is due by a shorter one is made at once, each sample of it: the numbers have
    /// no hole.
    fn source_taken_anew(&mut self) -> bool {
        let mut back = false;
        for v in &mut self.voices {
            let (_, changed) = v.tap.needs.look(&mut v.anew);
            back |= changed && self.raised_by == Some(address(&v.tap));
        }
        if back {
            self.held.begin_anew();
            self.anew += 1;
        }
        back
    }

    /// The numbering begins at `now`.
    fn begin(&mut self, now: Ns, clock: Clock) {
        let set_back = self.clock.replace(clock) == Some(clock);
        self.next = sample_at(now, self.rate);
        (self.out_next, self.whole_next, self.last_next) = (self.next, self.next, self.next);
        self.held = Held::new(self.settings.hold);
        (self.raised_by, self.back_ns) = (None, 0);
        self.anew += 1;
        self.plans.retain(|p| p.clock == clock);
        if set_back {
            // Numbered by the time before, which may be long in coming again: from now on.
            for p in &mut self.plans {
                p.at = p.at.min(self.next);
            }
        }
        self.figures.starts += 1;
    }

    /// To whoever hears this mix as a voice: when a sample of it is there, `wait` being in
    /// force.
    fn say_needs(&self, wait: i64) {
        let samples = |n: usize| length_ns(n as i64, self.rate);
        let needs = Delay::none()
            .with(Adds::Source, wait)
            .with(Adds::Block, samples(self.settings.block))
            .with(
                Adds::Processing,
                samples(self.cleaning.late + self.last_late()),
            )
            .with(Adds::Safety, self.settings.safety.least_ns);
        self.tap.needs.tell(&needs, self.anew);
    }

    /// The voice whose path needs the most beyond its delay, and how much that is, in
    /// nanoseconds.
    fn over(&self) -> Option<(&Voice, i64)> {
        self.voices
            .iter()
            .map(|v| {
                let needs = v.tap.needs().total_ns();
                (v, needs.saturating_sub(length_ns(v.delay, self.rate)))
            })
            .max_by_key(|v| v.1)
    }

    /// The delay of the path that asks for the longest wait, part by part, as far as this
    /// end knows it.
    fn wanted(&self) -> Delay {
        let needs = self.over().map_or(Delay::none(), |o| o.0.tap.needs());
        needs
            .with(
                Adds::Block,
                length_ns(self.settings.block as i64, self.rate),
            )
            .with(
                Adds::Processing,
                length_ns((self.cleaning.late + self.last_late()) as i64, self.rate),
            )
    }

    fn apply(&mut self, p: &Plan) {
        for v in &mut self.voices {
            match p.level_of(v.id) {
                Some(level) => {
                    v.going = false;
                    v.level.go(level, p.fade);
                }
                None if v.id <= p.newest => {
                    v.going = true;
                    v.level.go(0.0, p.fade);
                }
                None => {}
            }
        }
        if std::mem::replace(&mut self.gained, true) {
            self.gain.go(p.gain, p.gain_over);
        } else {
            self.gain = Ramp::at(p.gain);
        }
        self.pictures_ns = p.pictures_ns;
        self.cleaning.on = p.clean;
        self.cleaning.asked |= p.clean;
    }

    /// The block from place `first` on, mixed: each plan from its own sample on.
    fn mix(&mut self, first: SampleNo) {
        let k = self.settings.block;
        for side in &mut self.block {
            side.fill(0.0);
        }
        let mut from = 0;
        while from < k {
            while let Some(p) = self.plans.front().copied()
                && p.at <= first + from as i64
            {
                self.plans.pop_front();
                self.apply(&p);
            }
            let to = self
                .plans
                .front()
                .map_or(k, |p| (p.at - first).min(k as i64) as usize);
            self.add(first, from..to);
            from = to;
        }
        for (side, (writer, _)) in self.block.iter().zip(&mut self.mixed) {
            writer.write(first, side);
        }
        self.gains.0.write(first, &self.levels);
        // Voices that have faded out.
        let mut i = 0;
        while i < self.voices.len() {
            let v = &self.voices[i];
            if v.going && v.level.left == 0 {
                let v = self.voices.swap_remove(i);
                self.gone.push(Order::Voice(v));
            } else {
                i += 1;
            }
        }
    }

    /// Every voice's sound of the places `at` of the block at `first`, added to it, and the
    /// program's level there.
    fn add(&mut self, first: SampleNo, at: Range<usize>) {
        let place = first + at.start as i64;
        for v in &mut self.voices {
            let heard = v.level.now > 0.0 || v.level.to > 0.0;
            let mut level = v.level;
            let mut missing = 0;
            let before = v.sides[0].stats();
            let came = v.tap.readers[0].came();
            let sides = v.tap.readers.iter().zip(&mut v.sides);
            for ((reader, conceal), mix) in sides.zip(&mut self.block) {
                let sound = &mut self.scratch[at.clone()];
                let found = reader.read_gaps(place - v.delay, sound, &mut self.gaps);
                // (What lies before the source's first sound is not missing.)
                let due = conceal.never_due(reader, place - v.delay, sound.len());
                missing = missing.max(found.missing.saturating_sub(due));
                conceal.process_due(sound, &self.gaps, due);
                level = v.level;
                for (m, x) in mix[at.clone()].iter_mut().zip(sound.iter()) {
                    *m += *x * level.next();
                }
            }
            v.level = level;
            let missing = v.pause.note(came, place - v.delay, at.len(), missing);
            if heard {
                self.figures.missing += missing;
                let (now, faults) = (v.sides[0].stats(), &v.tap.faults);
                for (count, more) in [
                    (&faults.missing, missing),
                    (&faults.concealed, now.concealed - before.concealed),
                    (&faults.faded_out, now.faded_out - before.faded_out),
                ] {
                    if more > 0 {
                        count.fetch_add(more, Ordering::Relaxed);
                    }
                }
            }
        }
        for g in &mut self.levels[at] {
            *g = self.gain.next();
        }
    }

    /// What there is to give once the block at `first` is mixed: through the suppression, at
    /// the program's level, into the program's rings. `ready` is when the block was due.
    fn give(&mut self, first: SampleNo, ready: Ns, clock: Clock) -> Step {
        let k = self.settings.block;
        let TimedMix {
            cleaning: c,
            block,
            theirs,
            mixed,
            gains,
            levels,
            ..
        } = self;
        if let Some(nets) = &mut c.nets {
            for ((x, side), net) in theirs.iter_mut().zip(&*block).zip(nets.iter_mut()) {
                x.copy_from_slice(side);
                net.run(x);
            }
        }
        // The places given now: as far back as the suppressed sound is late.
        let place = first - c.late as i64;
        for (side, (_, reader)) in block.iter_mut().zip(&*mixed) {
            reader.read(place, side);
        }
        gains.1.read(place, levels);
        if c.nets.is_some() {
            // (Their first sound is there after their delay; as long again, and it has
            // settled.)
            let settled = 2 * self.net_late;
            let step = 100.0 / self.rate.max(1) as f32;
            for i in 0..k {
                let up = c.on && c.had >= settled;
                c.had = (c.had + 1).min(settled);
                c.share = (c.share + if up { step } else { -step }).clamp(0.0, 1.0);
                for (side, x) in block.iter_mut().zip(&*theirs) {
                    side[i] += (x[i] - side[i]) * c.share;
                }
            }
            if !c.on
                && c.asked
                && c.share <= 0.0
                && let Some(nets) = c.nets.take()
            {
                self.gone.push(Order::Nets(nets));
            }
        }
        for side in block.iter_mut() {
            for (x, g) in side.iter_mut().zip(&*levels) {
                *x *= *g;
            }
        }
        // Not what was there before (as suppression comes on, its delay fills up first).
        let had = (self.whole_next - place).max(0) as usize;
        if had < k {
            for ((writer, _), side) in self.whole.iter_mut().zip(&*block) {
                writer.write(place + had as i64, &side[had..]);
            }
            self.whole_next = place + k as i64;
        }
        self.end(ready, clock)
    }

    /// What is there for the last stage through it and into the program's rings. What comes
    /// out of it is older than what goes in: it is given at its own places.
    fn end(&mut self, ready: Ns, clock: Clock) -> Step {
        let from = self.out_next;
        let late = self.last_late() as i64;
        while self.last_next < self.whole_next {
            let left = self.whole_next - self.last_next;
            let n = left.min(self.settings.block as i64) as usize;
            for (side, (_, reader)) in self.block.iter_mut().zip(&self.whole) {
                reader.read(self.last_next, &mut side[..n]);
            }
            if let Some(last) = &mut self.last {
                let [left, right] = &mut self.block;
                last.process(&mut [&mut left[..n], &mut right[..n]]);
            }
            let place = self.last_next - late;
            self.last_next += n as i64;
            // (What was given before, and what was there before the first sample, is not.)
            let given = (self.out_next - place).max(0) as usize;
            if given < n {
                for (writer, side) in self.program.iter_mut().zip(&self.block) {
                    writer.write(place + given as i64, &side[given..n]);
                }
                self.out_next = place + n as i64;
            }
        }
        let len = (self.out_next - from) as usize;
        if len == 0 {
            return Step::Again;
        }
        self.tap.live.store(true, Ordering::Release);
        let added = (ready - start_of(from, self.rate)).clamp(0, i128::from(u32::MAX)) as u32;
        Step::Given(Given {
            account: Account::taken(from, self.rate, clock).after(added),
            len,
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::last_stage::LastStage;
    use super::super::timed_clock::Follow;
    use super::*;

    pub(in crate::engine) const RATE: u32 = 48_000;
    pub(in crate::engine) const HERE: Clock = Clock::Site(7);
    pub(in crate::engine) const SECOND: Ns = 1_000_000_000;
    /// Where the tests' time begins.
    pub(in crate::engine) const T0: Ns = 1_000 * SECOND;
    /// The number of the sample at that moment.
    pub(in crate::engine) const N0: SampleNo = 1_000 * RATE as i64;

    /// A source on the site's clock: sample `n` is `sound(n)`, in blocks that arrive `late`
    /// after their last sample was taken.
    pub(in crate::engine) struct Source {
        pub(in crate::engine) rx: SourceIn,
        next: SampleNo,
        block: i64,
        late: Ns,
        /// How long a block that came waits before it is taken up.
        waits: Ns,
        /// When the last block came, and when it was taken up: the next is no sooner.
        last: (Ns, Ns),
        sound: fn(SampleNo) -> f32,
    }

    impl Source {
        pub(in crate::engine) fn new(block: i64, late: Ns, sound: fn(SampleNo) -> f32) -> Source {
            Source {
                rx: SourceIn::new(RATE, TimedSettings::default()),
                next: N0,
                block,
                late,
                waits: 0,
                last: (0, 0),
                sound,
            }
        }

        pub(in crate::engine) fn until(&mut self, now: Ns) {
            loop {
                let arrives = start_of(self.next + self.block, RATE) + self.late;
                let arrives = arrives.max(self.last.0);
                let taken = (arrives + self.waits).max(self.last.1);
                if taken > now {
                    return;
                }
                self.last = (arrives, taken);
                let x: Vec<f32> = (self.next..self.next + self.block)
                    .map(self.sound)
                    .collect();
                let account =
                    Account::taken(self.next, RATE, HERE).after(length_ns(self.block, RATE) as u32);
                let sides = [&x[..], &x[..]];
                let mut at = Moment::plain(arrives, HERE);
                at.held_ns = (taken - arrives) as i64;
                self.rx.arrived(Some(&account), RATE, None, sides, &at);
                self.next += self.block;
            }
        }
    }

    /// The program's sound as it was given: each stretch, when, and its left side by place.
    struct Bench {
        mix: TimedMix,
        program: [Reader; 2],
        now: Ns,
        given: Vec<(Ns, Given)>,
        sound: Vec<f32>,
    }

    impl Bench {
        fn new() -> Bench {
            let (mix, program) = TimedMix::new(RATE, TimedSettings::default());
            Bench {
                mix,
                program,
                now: T0,
                given: Vec::new(),
                sound: Vec::new(),
            }
        }

        fn voice(&mut self, id: u64, source: &Source, delay: i64) {
            let settings = TimedSettings::default();
            let v = Voice::new(id, source.rx.tap(), delay, RATE, &settings);
            self.mix.order(Order::Voice(v));
        }

        /// Time goes on to `ms` after the start, half a millisecond at a time.
        fn run(&mut self, ms: i64, sources: &mut [&mut Source]) {
            while self.now < T0 + Ns::from(ms) * 1_000_000 {
                self.now += 500_000;
                for s in sources.iter_mut() {
                    s.until(self.now);
                }
                self.make(self.now, HERE);
            }
        }

        /// What is due by `now`, made and noted.
        fn make(&mut self, now: Ns, clock: Clock) {
            loop {
                match self.mix.step(now, clock) {
                    Step::Given(g) => {
                        let mut x = vec![0.0; g.len];
                        assert!(self.program[0].read(g.account.first, &mut x).whole());
                        self.sound.extend(x);
                        self.given.push((now, g));
                    }
                    Step::Again => {}
                    Step::Wait(ns) => {
                        assert!(ns > 0);
                        break;
                    }
                }
            }
        }

        /// Every stretch goes on where the one before ended. Gives the place after the last.
        fn end(&self) -> SampleNo {
            let mut next = self.given[0].1.account.first;
            for (_, g) in &self.given {
                assert_eq!(g.account.first, next, "a hole or a repeat in the numbers");
                next += g.len as i64;
            }
            next
        }

        fn at(&self, place: SampleNo) -> f32 {
            self.sound[(place - self.given[0].1.account.first) as usize]
        }
    }

    fn plan(at: SampleNo, fade: u32, voices: &[(u64, f32)]) -> Order {
        plan_by(HERE, at, fade, voices)
    }

    fn plan_by(clock: Clock, at: SampleNo, fade: u32, voices: &[(u64, f32)]) -> Order {
        let mut p = Plan {
            fade,
            ..Plan::silent(at, clock)
        };
        for &(id, level) in voices {
            assert!(p.hear(id, level));
        }
        Order::Plan(p)
    }

    /// No two samples of a tenth of a second alike, each exact in an `f32`.
    pub(in crate::engine) fn saw(n: SampleNo) -> f32 {
        n.rem_euclid(8192) as f32 / 8192.0
    }

    /// The pictures are held up for half a second: no plan comes. The program's sound goes
    /// on meanwhile, each sample the one after the last, none left out, none twice.
    #[test]
    fn sound_goes_on_while_the_pictures_are_held_up() {
        let mut a = Source::new(256, 1_000_000, saw);
        let mut b = Bench::new();
        a.until(T0 + 20_000_000);
        b.voice(1, &a, 1_600);
        for frame in 0..90 {
            let ms = frame * 100 / 3;
            // Held up from one second to one and a half.
            if !(1_000..1_500).contains(&ms) {
                let at = N0 + frame * 1_600;
                b.mix.order(plan(at, 480, &[(1, 1.0)]));
            }
            b.run(ms + 33, &mut [&mut a]);
        }
        // (From when its first sample was there, and the fade in after it.)
        let heard = N0 + 1_600 + 480;
        let end = b.end();
        assert!(end - heard > 2 * i64::from(RATE), "over two seconds of it");
        for place in heard..end {
            assert_eq!(b.at(place), saw(place - 1_600), "{}", place - N0);
        }
        // What came while they were held up was given while they were.
        let during = |(t, _): &&(Ns, Given)| (T0 + SECOND..T0 + SECOND * 3 / 2).contains(t);
        let samples: usize = b.given.iter().filter(during).map(|(_, g)| g.len).sum();
        assert!((23_800..24_200).contains(&samples), "{samples}");
    }

    /// The same sound by two ways, one 11 ms slower and in other blocks, one turned over:
    /// placed by its numbers it cancels out to the last sample.
    #[test]
    fn sources_that_arrive_unlike_line_up_to_the_sample() {
        let mut a = Source::new(128, 1_000_000, saw);
        let mut c = Source::new(480, 12_000_000, |n| -saw(n));
        let mut b = Bench::new();
        // (Both have been heard before they are taken.)
        b.run(100, &mut [&mut a, &mut c]);
        b.voice(1, &a, 0);
        b.voice(2, &c, 0);
        let at = N0 + 4_800;
        b.mix.order(plan(at, 480, &[(1, 1.0), (2, 1.0)]));
        b.run(1_000, &mut [&mut a, &mut c]);
        let end = b.end();
        assert!(end > N0 + 44_000);
        assert!((at..end).all(|p| b.at(p) == 0.0));
        // The wait is the slower one's: its block, its way here, and a twentieth of that.
        let f = b.mix.figures();
        assert_eq!(f.missing, 0);
        assert!(
            (22_600_000..22_700_000).contains(&f.wait_ns),
            "{}",
            f.wait_ns
        );
        // Alone, the slower one is there: they did cancel.
        b.mix.order(plan(end + 480, 480, &[(2, 1.0)]));
        b.run(1_200, &mut [&mut a, &mut c]);
        let p = end + 2_000;
        assert_eq!(b.at(p), -saw(p));
    }

    /// A source that sends nothing for two seconds and goes on by the time has lost nothing.
    /// After a fifth of a second it has, and all of that is counted.
    #[test]
    fn a_pause_of_a_source_is_not_missing_sound() {
        for (rest_ms, gone) in [(2_000, 0), (200, 9_600)] {
            let mut a = Source::new(480, 1_000_000, saw);
            let mut b = Bench::new();
            b.run(100, &mut [&mut a]);
            b.voice(1, &a, 0);
            b.mix.order(plan(N0 + 4_800, 480, &[(1, 1.0)]));
            b.run(1_000, &mut [&mut a]);
            assert_eq!(b.mix.figures().missing, 0);
            b.run(1_000 + rest_ms, &mut []);
            a.next += rest_ms * i64::from(RATE) / 1_000;
            b.run(2_000 + rest_ms, &mut [&mut a]);
            assert_eq!(b.mix.figures().missing, gone, "{rest_ms} ms");
            let last = b.end() - 1;
            assert_eq!(b.at(last), saw(last), "{rest_ms} ms");
        }
    }

    /// A source is heard at a delay from the program's first block on: what lies before its
    /// first sound is silence and not missing, and nothing was covered or faded out for it.
    /// What comes too late after that is missing.
    #[test]
    fn what_lies_before_a_sources_first_sound_is_not_missing() {
        let mut a = Source::new(256, 1_000_000, saw);
        let mut b = Bench::new();
        a.until(T0 + 20_000_000);
        b.voice(1, &a, 1_600);
        b.mix.order(plan(N0, 480, &[(1, 1.0)]));
        b.run(500, &mut [&mut a]);
        let begun = b.given[0].1.account.first;
        assert!(
            begun + 1_000 < N0 + 1_600,
            "played from before its first sound"
        );
        assert!((begun..N0 + 1_600).all(|p| b.at(p) == 0.0));
        let end = b.end();
        assert!((N0 + 1_600 + 480..end).all(|p| b.at(p) == saw(p - 1_600)));
        let tap = a.rx.tap();
        let counts = || {
            let f = &tap.faults;
            [&f.missing, &f.concealed, &f.faded_out].map(|n| n.load(Ordering::Relaxed))
        };
        assert_eq!((b.mix.figures().missing, counts()), (0, [0; 3]));
        // Its way here takes longer at once, by more than was waited.
        a.late = 45_000_000;
        b.run(1_000, &mut [&mut a]);
        assert!(b.mix.figures().missing > 0);
        assert_eq!(b.mix.figures().missing, counts()[0]);
    }

    /// The pictures leave some time after they are due: the sound is handed on, in the
    /// stretches the outputs get it in, when the picture of its middle sample leaves (of
    /// its first or its last where that is asked for), and no later than the plans and the
    /// stretch itself need.
    #[test]
    fn sound_is_handed_on_with_its_picture() {
        let usual = TimedSettings::default();
        assert_eq!(usual.ahead_pct, 50);
        let at_once = samples_up(usual.hand_on_ns, RATE) as usize;
        let waits = [0, 16_666_667, 33_333_333, 40_000_000];
        for (pictures_ns, ahead_pct) in waits.into_iter().flat_map(|w| [(w, 100), (w, 50), (w, 0)])
        {
            let mut a = Source::new(256, 1_000_000, saw);
            let mut b = Bench::new();
            b.mix.settings.ahead_pct = ahead_pct;
            let settings = b.mix.settings;
            a.until(T0 + 20_000_000);
            b.voice(1, &a, 1_600);
            let last = Last::new(RATE, 2, LastStage::default().settings());
            b.mix.order(Order::Last(Some(Box::new(last))));
            let Order::Plan(mut p) = plan(N0, 480, &[(1, 1.0)]) else {
                unreachable!()
            };
            p.pictures_ns = pictures_ns;
            b.mix.order(Order::Plan(p));
            b.run(1_000, &mut [&mut a]);
            b.end();
            // (Joined as they are for the outputs: when each was handed on, and from where.)
            let (mut have, mut handed) = (None::<Given>, Vec::new());
            for (now, g) in &b.given {
                match &mut have {
                    Some(h) => assert!(h.join(g)),
                    None => have = Some(*g),
                }
                if let Some(ready) = have.take_if(|h| h.len >= at_once) {
                    handed.push((*now, ready));
                }
            }
            // (Once the wait is the one the plan asks for.)
            let handed = &handed[10..];
            assert!(handed.len() > 50);
            for (now, g) in handed {
                let after = (now - start_of(g.account.first, RATE)) as i64;
                let late = b.mix.last_late() as i64;
                let own = length_ns(g.len as i64 + late, RATE);
                let off = length_ns(g.len as i64 * i64::from(ahead_pct) / 100 + late, RATE);
                // (With all of it: as its first sample's picture leaves. With half: 5.3 ms
                // after, so that its middle leaves with its own.)
                let due = (pictures_ns - off).max(settings.decide_ns) + own;
                // (Looked at each half millisecond.)
                let may = due - 10..=due + 500_010;
                assert!(
                    may.contains(&after),
                    "{pictures_ns}, {ahead_pct}: {after}, not {due}"
                );
            }
        }
    }

    /// A cut and a slow fade from one source to another begin at the very sample asked for
    /// and end where the fade's length says, and no step is larger than an even fade's.
    #[test]
    fn a_change_of_source_is_at_its_sample_and_even() {
        for fade in [480u32, 9_600] {
            let mut a = Source::new(256, 1_000_000, |_| 0.5);
            let mut c = Source::new(256, 3_000_000, |_| -0.5);
            let mut b = Bench::new();
            a.until(T0 + 20_000_000);
            c.until(T0 + 20_000_000);
            b.voice(1, &a, 960);
            b.voice(2, &c, 1_440);
            b.mix.order(plan(N0, 480, &[(1, 1.0)]));
            // (In the middle of a block.)
            let cut = N0 + 24_000 + 17;
            b.mix.order(plan(cut, fade, &[(2, 1.0)]));
            b.run(1_000, &mut [&mut a, &mut c]);
            assert_eq!(b.at(cut - 1), 0.5);
            assert!(b.at(cut) < 0.5);
            let end = cut + i64::from(fade);
            assert!(b.at(end - 2) > -0.5);
            for p in end..end + 1_000 {
                assert!((b.at(p) + 0.5).abs() < 1e-6, "{}", b.at(p));
            }
            let most = 1.0 / fade as f32 + 1e-5;
            for p in cut - 100..end + 100 {
                let step = (b.at(p) - b.at(p - 1)).abs();
                assert!(step <= most, "{step} at {}", p - cut);
            }
            // The first is let go of once it is silent.
            assert!(matches!(b.mix.take_gone(), Some(Order::Voice(v)) if v.id == 1));
            assert!(b.mix.take_gone().is_none());
        }
    }

    /// Plans wait for their own samples. One too many puts the oldest in force and takes no
    /// memory; time set back leaves none waiting for a moment that is far off again.
    #[test]
    fn plans_wait_for_their_samples_within_bounds() {
        let mut b = Bench::new();
        let room = b.mix.plans.capacity();
        for i in 1..=PLANS as i64 + 2 {
            b.mix.order(plan(N0 + 48_000 + i, 480, &[]));
        }
        assert_eq!(b.mix.plans.len(), PLANS);
        b.run(100, &mut []);
        assert_eq!(b.mix.plans.len(), PLANS, "none before its sample");
        assert!(
            b.mix
                .plans
                .iter()
                .map(|p| p.at)
                .eq((3..67).map(|i| N0 + 48_000 + i))
        );
        assert_eq!(b.mix.plans.capacity(), room);
        b.now -= 5 * SECOND;
        b.mix.step(b.now, HERE);
        let next = b.mix.next;
        assert!(b.mix.plans.iter().all(|p| p.at <= next));
    }

    /// What is handed on names the place of its first sample, which is the source's number
    /// and the voice's delay, and what was added to it: the wait and the block. It is there
    /// at that moment and not before.
    #[test]
    fn numbers_and_account_say_what_was_done() {
        let mut a = Source::new(256, 1_000_000, saw);
        let mut b = Bench::new();
        a.until(T0 + 20_000_000);
        let delay = 1_000;
        b.voice(1, &a, delay);
        b.mix.order(plan(N0, 480, &[(1, 1.0)]));
        b.run(500, &mut [&mut a]);
        b.end();
        let wait = b.mix.figures().wait_ns;
        assert_eq!(wait, TimedSettings::default().decide_ns);
        for (now, g) in b.given.iter().skip(60) {
            let account = g.account;
            assert_eq!((account.rate, account.clock), (RATE, HERE));
            assert_eq!(b.at(account.first), saw(account.first - delay));
            let added = i64::from(account.added_ns);
            assert!((added - wait - length_ns(64, RATE)).abs() <= 2, "{added}");
            // (Looked at each half millisecond.)
            let after = now - account.earliest();
            assert!((0..=500_000).contains(&after), "{after}");
        }
        // Joined, the first sample has waited for the last.
        let mut joined = b.given[60].1;
        assert!(joined.join(&b.given[61].1));
        assert_eq!(joined.len, 128);
        assert_eq!(joined.account.first, b.given[60].1.account.first);
        let added = i64::from(joined.account.added_ns);
        assert!((added - wait - length_ns(128, RATE)).abs() <= 2, "{added}");
        assert!(!joined.join(&b.given[63].1), "it does not go on there");
    }

    /// A path that gets slower makes the next block later, and that is all: the numbers go
    /// on, and every sample is played.
    #[test]
    fn a_longer_wait_leaves_nothing_out() {
        let mut a = Source::new(256, 1_000_000, saw);
        let mut b = Bench::new();
        a.until(T0 + 20_000_000);
        b.voice(1, &a, 0);
        b.mix.order(plan(N0, 480, &[(1, 1.0)]));
        b.run(500, &mut [&mut a]);
        let before = b.mix.figures().wait_ns;
        let from = b.end();
        // The need is known before the sound comes later.
        let slower = a.rx.way.tap.needs().set(Adds::Network, 30_000_000);
        a.rx.way.tap.needs.tell(&slower, a.rx.way.tap.needs.anew());
        assert!(matches!(b.mix.step(b.now, HERE), Step::Wait(_)));
        assert!(b.mix.figures().wait_ns > before + 20_000_000);
        a.late = 25_000_000;
        b.run(1_500, &mut [&mut a]);
        let end = b.end();
        assert!(end - from > 40_000);
        assert!((from..end).all(|p| b.at(p) == saw(p)));
        let f = b.mix.figures();
        assert_eq!((f.rises, f.missing), (1, 0));
    }

    /// Blocks of 5 ms from `from` to `to` (ms after the start) of a source with pictures,
    /// stamped by the clock its numbers are of, which is `behind_ms` too old. Each arrives
    /// 1 ms after its end.
    fn stamped(rx: &mut SourceIn, (from, to): (i64, i64), behind_ms: i64) {
        for k in from / 5..to / 5 {
            let first = N0 + k * 240 - behind_ms * 48;
            let account = Account::taken(first, RATE, HERE).after(5_000_000);
            let stamp = (start_of(first, RATE) / 100) as i64;
            let now = T0 + Ns::from((k + 1) * 5 + 1) * 1_000_000;
            let x = [0.25f32; 240];
            let at = Moment::plain(now, HERE);
            rx.arrived(Some(&account), RATE, Some(stamp), [&x, &x], &at);
        }
    }

    /// Blocks of 5 ms from `from` to `to` (ms after the start) of a source whose clock is
    /// right. Each arrives 41 ms after its end, but for some that catch up, twice a second:
    /// there is sound that comes in time.
    fn mostly_late(rx: &mut SourceIn, (from, to): (i64, i64)) {
        for k in from / 5..to / 5 {
            let caught_up = ((k + 98) % 100 - 90).max(0) * 5;
            let late = (40 - caught_up).max(0) + 1;
            let account = Account::taken(N0 + k * 240, RATE, HERE).after(5_000_000);
            let now = T0 + Ns::from((k + 1) * 5 + late) * 1_000_000;
            let x = [0.25f32; 240];
            let at = Moment::plain(now, HERE);
            rx.arrived(Some(&account), RATE, None, [&x, &x], &at);
        }
    }

    /// How old a picture is, in ms, that is stamped `behind_ms` too old and shown the
    /// moment it was really taken: what its sound's place makes of it.
    fn age_ms(rx: &SourceIn, behind_ms: i64) -> i64 {
        let taken = (T0 / 100) as i64 + 100_000_000;
        let at = rx.tap().on_timeline(taken - behind_ms * 10_000);
        (taken - at.expect("told")) / 10_000
    }

    /// A source with pictures whose clock is 500 ms too old. Once it is no longer believed
    /// its sound is placed by when it arrives, and its pictures' stamps with it: the two are
    /// together, and neither is 500 ms old. When its clock is right again too.
    #[test]
    fn pictures_and_sound_of_a_wrong_clock_are_placed_alike() {
        let mut rx = SourceIn::new(RATE, TimedSettings::default());
        stamped(&mut rx, (0, 500), 500);
        assert_eq!(age_ms(&rx, 500), 500, "believed so far");
        stamped(&mut rx, (500, 5_000), 500);
        let told = rx.tap().trusted().expect("told");
        assert!(matches!(told.grade, Grade::NotBelieved { .. }), "{told:?}");
        // (By arrival: the 1 ms of the way is not known.)
        assert!(age_ms(&rx, 500).abs() <= 2, "{} ms", age_ms(&rx, 500));
        // The sound is where that says: its newest sample is about now.
        let newest = rx.tap().readers[0].newest().expect("sound");
        let now = N0 + 5_000 * 48;
        assert!((newest - now).abs() < 480, "{}", newest - now);
        stamped(&mut rx, (5_000, 8_000), 0);
        assert!(age_ms(&rx, 0).abs() <= 2, "{} ms", age_ms(&rx, 0));
        let needs = rx.tap().needs().total_ns();
        assert!(needs < 15_000_000, "{needs} ns");
    }

    /// A block that is left out for its numbers moves no picture.
    #[test]
    fn a_block_that_is_left_out_changes_no_stamp() {
        let mut rx = SourceIn::new(RATE, TimedSettings::default());
        stamped(&mut rx, (0, 1_000), 0);
        let before = rx.tap().stamp.load(Ordering::Relaxed);
        // One block numbered 3 s too old, its stamp right.
        let account = Account::taken(N0 - 3 * i64::from(RATE), RATE, HERE);
        let stamp = Some(((T0 + SECOND) / 100) as i64);
        let x = [0.25f32; 240];
        let now = T0 + SECOND + 6_000_000;
        let at = Moment::plain(now, HERE);
        rx.arrived(Some(&account), RATE, stamp, [&x, &x], &at);
        let told = rx.tap().trusted().expect("told");
        assert_eq!(told.left_out + told.beside, 1);
        assert_eq!(rx.tap().stamp.load(Ordering::Relaxed), before);
    }

    /// One wait for the whole programme: a source whose clock is 300 ms too old raises it,
    /// and when that clock is set the wait goes back at once. The other source's sound goes
    /// on through both, every sample of it, and so do the numbers.
    #[test]
    fn the_wait_a_wrong_clock_made_goes_back_without_a_hole() {
        let mut a = Source::new(256, 1_000_000, saw);
        let mut c = Source::new(240, 1_000_000, |_| 0.0);
        let mut b = Bench::new();
        // (`c`'s own numbers are behind: its sample `n` is taken 300 ms after its moment.)
        c.next -= 14_400;
        c.late += 300_000_000;
        b.run(100, &mut [&mut a, &mut c]);
        b.voice(1, &a, 0);
        b.voice(2, &c, 0);
        b.mix.order(plan(N0 + 4_800, 480, &[(1, 1.0), (2, 1.0)]));
        b.run(3_500, &mut [&mut a, &mut c]);
        let long = b.mix.figures().wait_ns;
        assert!(long > 300_000_000, "{long} ns");
        // Set right.
        c.next += 14_400;
        c.late -= 300_000_000;
        b.run(4_300, &mut [&mut a, &mut c]);
        let usual = b.mix.figures().wait_ns;
        assert!(usual < 15_000_000, "{usual} ns");
        b.run(6_500, &mut [&mut a, &mut c]);
        assert!(b.mix.figures().wait_ns < 15_000_000);
        assert_eq!(b.mix.figures().skipped, 0);
        let end = b.end();
        assert!(end > N0 + 6_450 * 48, "up to now");
        for place in N0 + 4_800 + 480..end {
            assert_eq!(b.at(place), saw(place), "{}", place - N0);
        }
        // Whoever hears this mix as a voice begins its own wait anew too.
        assert_eq!(b.mix.tap().needs.anew(), 2, "the start, and once");
    }

    /// A source that did not raise the wait and is taken anew changes nothing in it.
    #[test]
    fn another_source_taken_anew_leaves_the_wait() {
        let mut a = Source::new(256, 40_000_000, saw);
        let mut c = Source::new(240, 1_000_000, |_| 0.0);
        let mut b = Bench::new();
        b.run(200, &mut [&mut a, &mut c]);
        b.voice(1, &a, 0);
        b.voice(2, &c, 0);
        b.mix.order(plan(N0 + 9_600, 480, &[(1, 1.0), (2, 1.0)]));
        b.run(3_000, &mut [&mut a, &mut c]);
        let held = b.mix.figures().wait_ns;
        let needs = c.rx.way.tap.needs();
        c.rx.way
            .tap
            .needs
            .tell(&needs, c.rx.way.tap.needs.anew() + 1);
        b.mix.step(b.now, HERE);
        assert!((b.mix.figures().wait_ns - held).abs() < 1_000_000);
        assert_eq!(b.mix.tap().needs.anew(), 1);
    }

    /// With a ceiling a slow source makes the programme wait no longer than it says, from
    /// the next block on; what was learned is kept meanwhile.
    #[test]
    fn a_ceiling_bounds_what_a_source_may_ask_for() {
        let wait: Arc<Mutex<NetWait>> = Arc::default();
        let mut rx = SourceIn::new(RATE, TimedSettings::default()).waiting(wait.clone());
        let network = |rx: &SourceIn| rx.tap().needs().part(Adds::Network);
        mostly_late(&mut rx, (0, 6_000));
        assert!(network(&rx) >= 39_000_000, "{}", network(&rx));
        *wait.lock_ok() = NetWait::Ceiling(20_000_000);
        mostly_late(&mut rx, (6_000, 6_100));
        assert_eq!(network(&rx), 20_000_000);
        *wait.lock_ok() = NetWait::Auto;
        mostly_late(&mut rx, (6_100, 6_200));
        assert!(network(&rx) >= 39_000_000, "what was learned is kept");
    }

    /// A fixed wait is that from a source's first block on, however late the next ones come,
    /// and what it would take is told beside it.
    #[test]
    fn a_fixed_wait_is_that_from_the_first_block() {
        let wait = Arc::new(Mutex::new(NetWait::Fixed(5_000_000)));
        let mut rx = SourceIn::new(RATE, TimedSettings::default()).waiting(wait);
        for (from, to) in [(0, 5), (5, 3_000), (3_000, 6_000)] {
            mostly_late(&mut rx, (from, to));
            assert_eq!(rx.tap().needs().part(Adds::Network), 5_000_000, "{to}");
        }
        let told = rx.tap().trusted().expect("told");
        assert_eq!(told.net_ns, 5_000_000);
        assert!(told.net_learned_ns >= 39_000_000, "{told:?}");
    }

    /// A source on a long way whose blocks come evenly, but for one that is 1.5 ms later than
    /// the rest: with a share of the delay on top it is heard whole, and the wait never moved
    /// for it. With the fixed least alone it came too late.
    #[test]
    fn a_single_block_later_than_the_rest_is_heard_on_a_long_way() {
        let run = |share: u32| {
            let mut a = Source::new(256, 34_000_000, saw);
            a.rx = SourceIn::new(RATE, TimedSettings::default())
                .sharing(Arc::new(AtomicU32::new(share)));
            let mut b = Bench::new();
            b.run(100, &mut [&mut a]);
            b.voice(1, &a, 0);
            b.mix.order(plan(N0 + 9_600, 480, &[(1, 1.0)]));
            b.run(10_000, &mut [&mut a]);
            let before = b.mix.figures();
            assert_eq!(before.missing, 0);
            // (One block comes in 5.3 ms.)
            a.late += 1_500_000;
            b.run(10_005, &mut [&mut a]);
            a.late -= 1_500_000;
            b.run(11_000, &mut [&mut a]);
            let after = b.mix.figures();
            assert_eq!(after.rises, before.rises, "one alone is not learned");
            let safety_ns = a.rx.tap().trusted().expect("told").safety_ns;
            (after.missing, after.wait_ns, safety_ns)
        };
        let (missing, wait, safety) = run(0);
        assert!(missing > 0);
        assert_eq!(safety, 300_000);
        let (whole, longer, share) = run(5);
        assert_eq!(whole, 0);
        // (A twentieth of 34 ms, and the wait is longer by no more than that.)
        assert!((1_690_000..1_710_000).contains(&share), "{share} ns");
        assert_eq!(longer - wait, share - safety);
    }

    /// Another share set while the programme plays is waited from the next block on, longer
    /// or shorter, without a hole. A fixed wait has none of it.
    #[test]
    fn a_share_set_while_it_plays_counts_at_once() {
        let share = Arc::new(AtomicU32::new(0));
        let wait: Arc<Mutex<NetWait>> = Arc::default();
        let mut a = Source::new(256, 34_000_000, saw);
        a.rx = SourceIn::new(RATE, TimedSettings::default())
            .waiting(wait.clone())
            .sharing(share.clone());
        let mut b = Bench::new();
        b.run(100, &mut [&mut a]);
        b.voice(1, &a, 0);
        b.mix.order(plan(N0 + 9_600, 480, &[(1, 1.0)]));
        b.run(4_000, &mut [&mut a]);
        let usual = b.mix.figures().wait_ns;
        for (pct, ms) in [(10, 4_200), (0, 4_400)] {
            share.store(pct, Ordering::Relaxed);
            b.run(ms, &mut [&mut a]);
            // (A tenth of 34 ms, less the least.)
            let more = b.mix.figures().wait_ns - usual;
            let want = if pct == 0 { 0 } else { 3_100_000 };
            assert!((more - want).abs() < 10_000, "{pct}: {more} ns longer");
        }
        share.store(10, Ordering::Relaxed);
        *wait.lock_ok() = NetWait::Fixed(34_000_000);
        b.run(4_600, &mut [&mut a]);
        assert!((b.mix.figures().wait_ns - usual).abs() < 10_000);
        let f = b.mix.figures();
        assert_eq!((f.missing, f.skipped), (0, 0));
        let end = b.end();
        assert!(end > N0 + 4_500 * 48, "up to now");
        for place in N0 + 9_600 + 480..end {
            assert_eq!(b.at(place), saw(place), "{}", place - N0);
        }
    }

    /// Set lower while the programme plays, the wait goes there at once: no sample is left
    /// out, repeated or missing for it, and the time a wait is held for does not count.
    #[test]
    fn a_shorter_wait_set_while_it_plays_leaves_no_hole() {
        let mut a = Source::new(256, 1_000_000, saw);
        let wait = Arc::new(Mutex::new(NetWait::Fixed(60_000_000)));
        a.rx = SourceIn::new(RATE, TimedSettings::default()).waiting(wait.clone());
        let mut b = Bench::new();
        b.run(100, &mut [&mut a]);
        b.voice(1, &a, 0);
        b.mix.order(plan(N0 + 4_800, 480, &[(1, 1.0)]));
        b.run(2_000, &mut [&mut a]);
        assert!(b.mix.figures().wait_ns >= 60_000_000);
        *wait.lock_ok() = NetWait::Fixed(4_000_000);
        b.run(2_200, &mut [&mut a]);
        let f = b.mix.figures();
        assert!(f.wait_ns < 20_000_000, "{} ns", f.wait_ns);
        assert_eq!((f.missing, f.skipped), (0, 0));
        let end = b.end();
        assert!(end > N0 + 2_150 * 48, "up to now");
        for place in N0 + 4_800 + 480..end {
            assert_eq!(b.at(place), saw(place), "{}", place - N0);
        }
    }

    /// A source's sound is 40 ms late once in its first second, on the network or for waiting
    /// here to be taken up. As soon as that is known to have been the only time the mix waits
    /// for it no longer, at once: no sample is left out, repeated or missing for it.
    #[test]
    fn what_was_late_at_the_start_only_is_not_waited_for() {
        for here in [false, true] {
            let mut a = Source::new(256, 1_000_000, saw);
            let mut b = Bench::new();
            b.run(100, &mut [&mut a]);
            b.voice(1, &a, 0);
            b.mix.order(plan(N0 + 4_800, 480, &[(1, 1.0)]));
            b.run(300, &mut [&mut a]);
            let later = if here { &mut a.waits } else { &mut a.late };
            *later += 40_000_000;
            b.run(350, &mut [&mut a]);
            let later = if here { &mut a.waits } else { &mut a.late };
            *later -= 40_000_000;
            b.run(1_900, &mut [&mut a]);
            let before = b.mix.figures();
            assert!(before.wait_ns > 40_000_000, "{} ns", before.wait_ns);
            b.run(2_100, &mut [&mut a]);
            let f = b.mix.figures();
            assert!(f.wait_ns < 15_000_000, "{} ns, here: {here}", f.wait_ns);
            assert_eq!((f.missing, f.skipped), (before.missing, 0));
            // (Whoever hears this mix as a voice is told.)
            assert_eq!(b.mix.tap().needs.anew(), 2, "the start, and once");
            let end = b.end();
            assert!(end > N0 + 2_050 * 48, "up to now");
            for place in N0 + 48_000..end {
                assert_eq!(b.at(place), saw(place), "{}", place - N0);
            }
        }
    }

    /// Noise suppression coming on holds the sound back by what it takes and leaves no hole
    /// and no repeat in the numbers; before it is heard, the sound is as without it.
    #[test]
    fn suppression_comes_on_without_a_break() {
        let mut a = Source::new(256, 1_000_000, saw);
        let mut b = Bench::new();
        a.until(T0 + 20_000_000);
        b.voice(1, &a, 960);
        b.mix.order(plan(N0, 480, &[(1, 1.0)]));
        b.run(300, &mut [&mut a]);
        let from = b.end();
        let nets = Box::new([RateDenoiser::new(RATE), RateDenoiser::new(RATE)]);
        b.mix.order(Order::Nets(nets));
        let mut p = Plan {
            clean: true,
            ..Plan::silent(from, HERE)
        };
        p.hear(1, 1.0);
        b.mix.order(Order::Plan(p));
        b.run(600, &mut [&mut a]);
        b.end();
        // (Once settled its sound comes in; until then the sound as it was.)
        for place in from - 100..from + latency(RATE) as i64 {
            assert_eq!(b.at(place), saw(place - 960));
        }
        let last = b.given.last().unwrap().1.account;
        let held = length_ns(latency(RATE) as i64, RATE);
        assert!(i64::from(last.added_ns) >= held);
        // Off again: the suppressors are handed back, the numbers go on.
        let end = b.end();
        b.mix.order(plan(end, 480, &[(1, 1.0)]));
        b.run(900, &mut [&mut a]);
        let end = b.end();
        assert_eq!(b.at(end - 1), saw(end - 1 - 960));
        assert!(matches!(b.mix.take_gone(), Some(Order::Nets(_))));
    }

    /// The clock a machine is on: [`HERE`] until `at` ms after the start, then `two`, whose
    /// time is `ahead` ms more, and from `back` ms after the start [`HERE`] as before.
    #[derive(Clone, Copy)]
    struct Changes {
        two: Clock,
        at: i64,
        ahead: i64,
        back: i64,
    }

    /// At no time in ms that a test comes to.
    const NEVER: i64 = i64::MAX / 1_000_000;

    impl Changes {
        /// Which clock it is `ns` after the start, and how much more its time is, in ms.
        fn by(&self, ns: Ns) -> (Clock, i64) {
            let from = |ms: i64| ns >= Ns::from(ms) * 1_000_000;
            if !from(self.at) || from(self.back) {
                (HERE, 0)
            } else {
                (self.two, self.ahead)
            }
        }
    }

    /// A source whose own clock changes: the sound of each moment is the same as if it had
    /// not, its numbers are the clock's.
    struct Changing {
        source: Source,
        clock: Changes,
        /// How often it was told that its tap is another.
        taps: usize,
    }

    impl Changing {
        fn new(source: Source, clock: Changes) -> Changing {
            Changing {
                source,
                clock,
                taps: 0,
            }
        }

        /// What has arrived by `now` on this machine, whose clock `f` follows.
        fn until(&mut self, now: Ns, f: &Follow) {
            let s = &mut self.source;
            loop {
                let end = start_of(s.next + s.block, RATE);
                let arrives = end + s.late;
                if arrives > now {
                    return;
                }
                let x: Vec<f32> = (s.next..s.next + s.block).map(s.sound).collect();
                let (clock, ahead) = self.clock.by(end - T0);
                let account = Account::taken(s.next + ahead * 48, RATE, clock)
                    .after(length_ns(s.block, RATE) as u32);
                let at = f.shown().at((arrives - T0) as i64);
                let sides = [&x[..], &x[..]];
                if s.rx.arrived(Some(&account), RATE, None, sides, &at) {
                    self.taps += 1;
                }
                s.next += s.block;
            }
        }
    }

    /// Time goes on from `from` to `to` ms after the start, half a millisecond at a time, on a
    /// machine whose clock is `here`. `each` is run every 20 ms, before the sound is made.
    fn run_on(
        b: &mut Bench,
        f: &mut Follow,
        (from, to, here): (i64, i64, Changes),
        sources: &mut [Changing],
        mut each: impl FnMut(&mut Bench, i64, &mut [Changing]),
    ) {
        for half in 2 * from + 1..=2 * to {
            let since = Ns::from(half) * 500_000;
            let (clock, ahead) = here.by(since);
            let read = T0 + since + Ns::from(ahead) * 1_000_000;
            let inner = f.read((since as i64, read, clock));
            assert_eq!(inner, T0 + since, "the mixes' time goes on evenly");
            for s in sources.iter_mut() {
                s.until(T0 + since, f);
            }
            if half % 40 == 0 {
                each(b, half / 2, sources);
            }
            b.make(inner, INNER);
        }
    }

    /// A program of two sources, and this machine's clock becomes another whose time is the
    /// same, 3 ms or 2 s more, or it is set by that. One source is on the new time before this
    /// machine or soon after it, the other half a second later. Every sample of both is heard
    /// at its place, as if nothing had been, and what leaves has one step in its numbers; none
    /// where this machine's clock was off by a little and came back, the sources after it.
    #[test]
    fn a_change_of_the_clock_is_not_heard() {
        let other = Clock::Site(8);
        for (two, ahead, first, lasts) in [
            (other, 0, 900, NEVER),
            (other, 3, 900, NEVER),
            (other, 2_000, 900, NEVER),
            (other, -2_000, 1_100, NEVER),
            (HERE, 3, 1_100, NEVER),
            (HERE, 2_000, 1_100, NEVER),
            (HERE, 3, 1_100, 1_000),
        ] {
            let case = format!("{two:?}, {ahead} ms, for {lasts} ms");
            let at = |at: i64| Changes {
                two,
                at,
                ahead,
                back: at.saturating_add(lasts),
            };
            let mut f = Follow::new(RATE, &TimedSettings::default(), (0, T0, HERE));
            let mut b = Bench::new();
            let mut sources = [
                Changing::new(Source::new(256, 1_000_000, saw), at(first)),
                Changing::new(Source::new(480, 12_000_000, |n| saw(n) * 0.25), at(1_500)),
            ];
            run_on(
                &mut b,
                &mut f,
                (0, 100, at(1_000)),
                &mut sources,
                |_, _, _| {},
            );
            b.voice(1, &sources[0].source, 960);
            b.voice(2, &sources[1].source, 1_920);
            b.mix
                .order(plan_by(INNER, N0 + 4_800, 480, &[(1, 1.0), (2, 1.0)]));
            run_on(
                &mut b,
                &mut f,
                (100, 5_000, at(1_000)),
                &mut sources,
                |_, _, _| {},
            );
            let end = b.end();
            assert!(end > N0 + 4_900 * 48, "{case}: up to now");
            for place in N0 + 4_800 + 480..end {
                let want = saw(place - 960) + saw(place - 1_920) * 0.25;
                assert_eq!(b.at(place), want, "{case}: {} samples in", place - N0);
            }
            let figures = b.mix.figures();
            assert_eq!((figures.missing, figures.starts), (0, 1), "{case}");
            assert!(
                sources.iter().all(|s| s.taps == 1),
                "{case}: no source anew"
            );
            // The numbers outside: all of one clock, then all of the other.
            let m = f.shown().at(5_000_000_000);
            let mut steps = 0;
            let mut last = (HERE, 0);
            for (_, g) in &b.given {
                let out = m.outer(g.account);
                let now = (out.clock, out.first - g.account.first);
                steps += usize::from(now != last);
                last = now;
            }
            let then = if lasts == NEVER {
                (1, (two, ahead * 48))
            } else {
                (0, (HERE, 0))
            };
            assert_eq!((steps, last), then, "{case}");
        }
    }

    /// A source goes over to a clock this machine never follows, and another stays on the one
    /// this machine has left: each goes on by what is known of it, and is then crossfaded over
    /// to being placed by its arrivals. Its sound has no hole at any time.
    #[test]
    fn a_source_on_another_clock_for_good_is_taken_over_without_a_hole() {
        let mut settings = TimedSettings::default();
        settings.follow.carry_ns = 1_000_000_000;
        settings.follow.beside_ns = 500_000_000;
        let change = |two, at| Changes {
            two,
            at,
            ahead: 0,
            back: NEVER,
        };
        let far = Changes {
            two: Clock::Site(9),
            at: 1_000,
            ahead: 700,
            back: NEVER,
        };
        for (theirs, here) in [
            (far, change(HERE, NEVER)),
            (change(HERE, NEVER), change(Clock::Site(8), 1_000)),
        ] {
            let mut f = Follow::new(RATE, &settings, (0, T0, HERE));
            let mut b = Bench::new();
            let mut source = Source::new(256, 1_000_000, |_| 0.5);
            source.rx = SourceIn::new(RATE, settings);
            let mut sources = [Changing::new(source, theirs)];
            let mut heard = 0;
            run_on(
                &mut b,
                &mut f,
                (0, 6_000, here),
                &mut sources,
                |b, ms, sources| {
                    // The frame clock: a tap that is another is another voice.
                    if ms >= 100 && sources[0].taps > heard {
                        heard = sources[0].taps;
                        let id = heard as u64;
                        b.voice(id, &sources[0].source, 2_880);
                        b.mix.order(plan_by(INNER, N0 + ms * 48, 480, &[(id, 1.0)]));
                    }
                },
            );
            assert_eq!(heard, 2, "changed over once");
            let told = sources[0].source.rx.tap().trusted().expect("told");
            assert_eq!((told.grade, told.carried), (Grade::Estimated, false));
            let end = b.end();
            assert!(end > N0 + 5_900 * 48);
            for place in N0 + 4_800 + 480..end {
                let x = b.at(place);
                assert!((x - 0.5).abs() < 0.01, "{x}, {} samples in", place - N0);
            }
            assert_eq!(b.mix.figures().missing, 0);
        }
    }

    /// Sound that waited before it was taken up is as old as when it came, for its clock; the
    /// mixes wait for it all the same.
    #[test]
    fn a_wait_before_the_sound_is_taken_is_not_the_networks() {
        let mut rx = SourceIn::new(RATE, TimedSettings::default());
        let x = [0.25f32; 240];
        for k in 0..2_000i64 {
            let account = Account::taken(N0 + k * 240, RATE, HERE).after(5_000_000);
            let now = T0 + Ns::from((k + 1) * 5 + 1) * 1_000_000;
            // (Each fourth block waited 30 ms for a picture.)
            let mut at = Moment::plain(now, HERE);
            at.held_ns = i64::from(k % 4 == 0) * 30_000_000;
            rx.arrived(Some(&account), RATE, None, [&x, &x], &at);
        }
        let needs = rx.tap().needs();
        assert_eq!(needs.part(Adds::Network), 1_000_000);
        assert_eq!(needs.part(Adds::Processing), 30_000_000);
        let told = rx.tap().trusted().expect("told");
        assert_eq!(told.late_least_ns, Some(1_000_000));
    }

    /// What the path needs for its network, and for the wait before its blocks are taken up,
    /// after 20 s in which three times for 60 ms nothing came and then all of it: blocks of
    /// 5 ms, each 1 ms on its way. `program`: the thread that makes the sound stood still as
    /// well. `here`: the blocks had come by then, and only waited to be taken up.
    fn needs_after(program: bool, here: bool) -> (i64, i64) {
        let ms = |ms: i64| Ns::from(ms) * 1_000_000;
        let still = Arc::new(Still::default());
        let mut rx = SourceIn::new(RATE, TimedSettings::default()).excused_by(still.clone());
        let (x, mut k) = ([0.25f32; 240], 0i64);
        for t in 0..20_000i64 {
            let mut stands = [6_000, 10_000, 14_000].iter().map(|s| *s..*s + 60);
            let stands = stands.any(|s| s.contains(&t));
            if !(stands && program) {
                still.called(T0 + ms(t), 0);
            }
            while !stands && (k + 1) * 5 < t {
                let account = Account::taken(N0 + k * 240, RATE, HERE).after(5_000_000);
                let came = if here { (k + 1) * 5 + 1 } else { t };
                let mut at = Moment::plain(T0 + ms(came), HERE);
                at.held_ns = (t - came) * 1_000_000;
                rx.arrived(Some(&account), RATE, None, [&x, &x], &at);
                k += 1;
            }
        }
        let needs = rx.tap().needs();
        (needs.part(Adds::Network), needs.part(Adds::Processing))
    }

    /// A program that stood still is no slow network, and no input that is slow to take its
    /// sound up. A network that did, or an input, is learned as ever.
    #[test]
    fn a_program_that_stands_still_makes_no_mix_wait() {
        const MS: i64 = 1_000_000;
        assert_eq!(needs_after(true, false), (MS, 0));
        assert_eq!(needs_after(true, true), (MS, 0));
        assert_eq!(needs_after(false, false), (60 * MS, 0));
        assert_eq!(needs_after(false, true), (MS, 59 * MS));
    }
}
