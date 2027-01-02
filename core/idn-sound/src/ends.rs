//! The three ends of a path, each put together from the engine's parts.
//!
//! - [`CardIn`]: a card that takes sound. Each block it hands over leaves with its
//!   numbers on the site's timeline and its account.
//! - [`NetIn`]: sound that arrives from another machine. Sound numbered by the clock
//!   this machine is on goes into the rings at its numbers. Sound numbered by another
//!   clock is fitted to this one as a card is. Either way the lateness of arrivals is
//!   learned. A source that names this machine's clock but whose numbers cannot be
//!   right is not believed ([`TrustSettings`]): it is fitted by its arrivals too. They
//!   can't be right when they are far off, when they slide, however little, and when
//!   its sound always comes later than the way here can take. When its clock is set, its
//!   sound goes on where it was until the new numbers have shown what they are worth, and
//!   what was learned with the old time is forgotten.
//! - [`CardOut`]: a card that plays. It adds up the delay of the whole path and plays
//!   each sample that long after it was taken.
//!
//! Time is an argument everywhere, together with the clock it is read from.

use crate::aside::{Aside, Creep, Jump, unexplained};
use crate::behind::{Behind, Share};
use crate::convert::Position;
use crate::dead::DeadMoments;
use crate::delay::{Delay, Held, HoldSettings, LearnSettings, Learned, NetWait, Part, Remembered};
use crate::fit::{Fit, FitSettings};
use crate::missed::Missed;
use crate::play::{Edge, PlaySettings, Player};
use crate::ring::{Reader, Writer, ring};
use crate::slide::{ByCount, Numbers, Point, Seen, Slid, Slide, Telling};
use crate::still::Still;
use crate::take::{TakeSettings, Taker, moved};
use crate::time::{Account, Clock, Ns, SampleNo, Trip, length_ns, sample_at, samples_up, start_of};
use crate::way::{Limit, Trips};
use std::sync::Arc;

mod sound_judge;
pub use sound_judge::{Judged, SoundJudge};

/// How many of a card's first frames only tell the time: a twentieth of a second.
fn warm_up(card_rate: u32) -> i64 {
    i64::from(card_rate / 20)
}

/// A card that takes sound.
pub struct CardIn {
    fit: Fit,
    taker: Taker,
    card_rate: u32,
    rate: u32,
    clock: Option<Clock>,
    /// The card's count of the next frame.
    frames: i64,
    /// Whether the fit has let go of the card's first second.
    begun: bool,
    /// Frames that only tell the time again, after the card lost some.
    settle: i64,
    taken: Vec<Vec<f32>>,
}

impl CardIn {
    /// For a card of `channels` channels and nominally `card_rate` frames a second, on a
    /// site of `rate`. `edge` says whether the card itself runs on the site clock.
    ///
    /// `None` if there is no channel or the rates are too far apart to convert.
    pub fn new(
        edge: Edge,
        card_rate: u32,
        rate: u32,
        channels: usize,
        fit: FitSettings,
        take: TakeSettings,
    ) -> Option<Self> {
        let taker = Taker::new(edge, card_rate, rate, channels, take)?;
        let room = take.most_block.clamp(16, 1 << 20) * rate.div_ceil(card_rate.max(1)) as usize;
        Some(Self {
            fit: Fit::new(card_rate, fit),
            taker,
            card_rate,
            rate,
            clock: None,
            frames: 0,
            begun: false,
            settle: 0,
            taken: (0..channels)
                .map(|_| Vec::with_capacity(2 * room + 64))
                .collect(),
        })
    }

    /// One block from the card: `input[c]` are channel `c`'s frames, all of one length.
    /// `taken_at` is the moment its last frame was at the card, as well as is known (the
    /// time of the call, less the card's input delay), read from `clock`.
    ///
    /// Gives the sound that is ready, one row of samples for each channel, with its
    /// account. `None` when nothing is ready yet.
    pub fn block<C: AsRef<[f32]>>(
        &mut self,
        input: &[C],
        taken_at: Ns,
        clock: Clock,
    ) -> Option<(Account, &[Vec<f32>])> {
        if self.clock != Some(clock) {
            // Another clock: its times say nothing about the old one's.
            self.clock = Some(clock);
            self.fit.reset();
            self.taker.begin_again();
        }
        let len = input.iter().map(|c| c.as_ref().len()).min().unwrap_or(0);
        if !self.begun && self.frames >= i64::from(self.card_rate) {
            // A card's first second is not like the rest: the fit lets go of it.
            self.begun = true;
            self.fit.forget();
        }
        self.fit.note(self.frames + len as i64, taken_at);
        for channel in &mut self.taken {
            channel.clear();
        }
        if self.frames < warm_up(self.card_rate) || self.settle > 0 {
            // The first calls only tell the time: one of them alone may have come late,
            // and sound numbered by it would have to be moved afterwards.
            self.frames += len as i64;
            self.settle = (self.settle - len as i64).max(0);
            return None;
        }
        let mut first: Option<SampleNo> = None;
        let taken = &mut self.taken;
        self.taker
            .take(self.frames, input, &self.fit, &mut |number, c, samples| {
                first.get_or_insert(number);
                if let Some(channel) = taken.get_mut(c) {
                    channel.extend_from_slice(samples);
                }
            });
        self.frames += len as i64;
        let first = first?;
        // The sound waited for its block to fill and for the converter.
        let added = self.taker.look_ahead_ns() + length_ns(len as i64, self.card_rate);
        let account = Account::taken(first, self.rate, clock)
            .after(added.clamp(0, i64::from(u32::MAX)) as u32);
        Some((account, &self.taken))
    }

    /// The card said it lost frames (it was not served in time). Its count now stands
    /// behind the time by what was lost: left as it is, all its sound from here on
    /// would be numbered that much too early and arrive that much late everywhere. The
    /// fit begins anew, the next calls only tell the time, as a card's first do, and the
    /// numbering begins again from them.
    pub fn card_fault(&mut self) {
        self.fit.reset();
        self.taker.begin_again();
        self.settle = warm_up(self.card_rate);
    }

    /// How much slower than its nominal rate the card runs, in parts in a million.
    pub fn drift_ppm(&self) -> f64 {
        self.fit.ppm()
    }

    /// How often the card's clock had to be fitted again.
    pub fn restarts(&self) -> u64 {
        self.fit.restarts()
    }

    /// How often the numbering began: once at the start, and again after each break.
    pub fn starts(&self) -> u64 {
        self.taker.stats().starts
    }
}

/// When a source that names this machine's clock is no longer believed.
///
/// Its numbers say when its sound was taken. Sound cannot arrive before it was taken,
/// and no path worth playing takes longer than a ring holds. A source whose numbers say
/// otherwise has a clock that is wrong (not yet set, set by hand, or following another
/// leader than it says). Believed, it would be played far too late or not at all. So it
/// is played as a source on a clock of its own, by when its sound arrives, until its
/// numbers have been right again for a while.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrustSettings {
    /// How far ahead of now a block's time may lie, in nanoseconds: what two machines
    /// on one clock may differ by, and no more. The network never brings sound early.
    pub early_most_ns: i64,
    /// How long after its time a block may arrive, in nanoseconds: a slow path's
    /// worst. It must lie inside the rings. (A block up to twice this late, or three
    /// quarters of a ring if that is less, is still taken by its number.)
    pub late_most_ns: i64,
    /// For how long blocks must have been too early, and for how long too late,
    /// before the source is no longer believed, in nanoseconds: a clock that is being
    /// set is off for a moment, and a stalled sender is late for one. Blocks between
    /// that are right take back half their time, so a source that is wrong for more
    /// than a third of the time gets there too.
    ///
    /// Where the network is waited for no longer than is set, the last `late_for_ns` of a
    /// source's sound are also what `lost_most_percent` is a share of.
    pub early_for_ns: i64,
    pub late_for_ns: i64,
    /// How much of a source's sound may come later by its numbers than is waited for at the
    /// most ([`NetIn::set_wait`]) and be lost for that, in per cent (100: all of it). Only
    /// what would be in time by its arrivals counts. If it is more the source is no longer
    /// believed, and played by them: its way here takes too long for that wait, or its clock
    /// is a little old. It is believed again only while less than half as much would be lost.
    pub lost_most_percent: i64,
    /// For how long its numbers must have been right before it is believed again, in
    /// nanoseconds. Right is then well inside the limits (three quarters of them), and
    /// a block that is not takes back four times its time: a source that comes near a
    /// limit now and then is taken one way and stays there.
    pub right_for_ns: i64,
    /// For how long that must be where the least its sound is late lies in the last quarter
    /// below the limit, or below what is waited for at the most, in nanoseconds: a way that
    /// takes that long is no wrong clock, but one busy moment is enough there to be doubted
    /// again.
    pub right_near_for_ns: i64,
    /// The smallest step of a source's numbers against its own arrivals that counts as
    /// its clock being set, in nanoseconds (0: none does), and for how long the new
    /// offset must have lasted. Until then its sound goes on where it was. What was learned
    /// before such a step is forgotten.
    pub step_least_ns: i64,
    pub step_for_ns: i64,
    /// From how much on numbers that go back count as the source's clock being moved, in
    /// nanoseconds, in one step or in all within `step_for_ns` (0: only from `step_least_ns`
    /// on). Nothing else moves them back but a stage that holds the sound back for longer and
    /// says so in [`Account::added_ns`], and that much is taken off first. So it is known at
    /// once: the sound goes on where it was. Its numbers are taken again once they have stood
    /// still for `slide_for_ns` and `step_for_ns` together. (Not of a source whose numbers
    /// jump about both ways all the time.)
    ///
    /// Where a source is placed by its arrivals it also tells a jump ahead from lost sound:
    /// if a block comes sooner by more than this than any did before, within `step_for_ns` of
    /// a jump that was taken for lost sound, it was the clock.
    pub back_least_ns: i64,
    /// How far ahead of now all of a source's blocks may lie for as long as
    /// `slide_for_ns`, in nanoseconds (0: up to `early_most_ns`): what two machines that
    /// follow one clock differ by. One block may be off by more for a moment; a source
    /// none of whose sound comes later than that is on a clock that is ahead.
    pub ahead_most_ns: i64,
    /// From what pace on, in nanoseconds a second, a source's numbers slide against this
    /// machine's clock (0: this is not looked for): evenly, all the time, by more than
    /// `slide_least_ns` in all and for `slide_for_ns` at least. A machine that follows the
    /// clock does not slide at all; a crystal left to itself does by 10,000 to 100,000 (10
    /// to 100 parts in a million). Such a source is no longer believed, long before it is
    /// far off: by its numbers its sound would be played later and later, or too late.
    pub slide_ns_per_s: i64,
    pub slide_least_ns: i64,
    pub slide_for_ns: i64,
    /// How late all of a source's blocks may be for as long as `least_late_for_ns`, in
    /// nanoseconds: `over_trip_ns` more than the connection's round trip (and than a
    /// block's length), since sound can't take longer one way than there and back. The
    /// round trip is told by whoever has the connection ([`NetIn::follow_trip`]). Where it
    /// isn't, `least_late_most_ns` stands in for it (0: nothing does, and such a source is
    /// believed up to `late_most_ns`). A path that takes longer than that is then played by
    /// its arrivals: its sound is whole, and only lies that much later against others.
    /// Once a source is not believed, three quarters of the limit count.
    ///
    /// `least_late_for_ns` should be longer than the round trip takes to be measured again:
    /// a path that gets busy brings later sound at once.
    pub least_late_most_ns: i64,
    pub over_trip_ns: i64,
    pub least_late_for_ns: i64,
    /// For how long in all sound must have arrived after its place, by more than
    /// `behind_by_ns`, before it is waited for longer at once, in nanoseconds (0: never;
    /// what was learned alone counts). Sound that comes in time takes back half of its own.
    /// `behind_by_ns` must be less than the safety that is added to the need.
    ///
    /// Where some of it came later than that by more than `behind_room_ns`,
    /// `behind_far_for_ns` counts: a network does that, and one late second moves nothing
    /// ([`Learned`]).
    pub behind_for_ns: i64,
    pub behind_far_for_ns: i64,
    pub behind_by_ns: i64,
    /// How much longer than it takes to arrive then, in nanoseconds: twice as much each
    /// time that follows another, up to eight times. And for how long that holds after the
    /// last such time.
    pub behind_room_ns: i64,
    pub behind_keep_ns: i64,
    /// For how long a source is still taken by its numbers while the clock they name and this
    /// machine's have different names, in nanoseconds (0: not at all). Only one that was taken
    /// by them until then, and whose sound goes on at the same time. When the site has another
    /// leader the machines hear of it seconds apart, and both names mean the same time until
    /// the last of them has. All limits here count meanwhile. After that the source is placed
    /// by its arrivals, from where its sound is, and when the names agree again by its numbers,
    /// from there too: what was learned of its way is kept both times.
    pub carry_ns: i64,
}

impl Default for TrustSettings {
    fn default() -> Self {
        Self {
            early_most_ns: 50_000_000,
            late_most_ns: 400_000_000,
            early_for_ns: 250_000_000,
            late_for_ns: 1_000_000_000,
            lost_most_percent: 10,
            right_for_ns: 10_000_000_000,
            right_near_for_ns: 60_000_000_000,
            step_least_ns: 20_000_000,
            step_for_ns: 500_000_000,
            back_least_ns: 1_000_000,
            ahead_most_ns: 2_000_000,
            slide_ns_per_s: 10_000,
            slide_least_ns: 1_000_000,
            slide_for_ns: 3_000_000_000,
            least_late_most_ns: 50_000_000,
            over_trip_ns: 5_000_000,
            least_late_for_ns: 4_000_000_000,
            behind_for_ns: 150_000_000,
            behind_far_for_ns: 1_250_000_000,
            behind_by_ns: 250_000,
            behind_room_ns: 5_000_000,
            behind_keep_ns: 5_000_000_000,
            carry_ns: 30_000_000_000,
        }
    }
}

impl TrustSettings {
    /// Whether a source whose blocks are `least_ns` late at least may be on this machine's
    /// clock; `most_ns`: how late the way here can make them (0: not known).
    fn may_be_right(&self, least_ns: i64, most_ns: i64) -> bool {
        let early = match self.ahead_most_ns {
            ahead if ahead > 0 => ahead.min(self.early_most_ns),
            _ => self.early_most_ns,
        };
        let late = match most_ns {
            most if most > 0 => most.min(self.late_most_ns),
            _ => self.late_most_ns,
        };
        least_ns >= -early.max(0) && least_ns <= late.max(0)
    }
}

/// How far a source's numbers are trusted to tell the time: worked out here from what
/// arrives, not taken from what the source says of itself. Whatever needs to know how
/// good a source's time is (a delay, a line-up, a recording) reads this and does not
/// judge for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grade {
    /// Its numbers are on this machine's clock and agree with it: taken as they are,
    /// to the sample. (Also for a while after one of the two got another name and nothing
    /// else changed: [`TrustSettings::carry_ns`].)
    Measured,
    /// Its numbers are of another clock (or another rate): its time is worked out
    /// from when its sound arrives. Right but for what the way here takes at least.
    Estimated,
    /// It names this machine's clock, but its numbers cannot be right: they are
    /// `off_ns` old when they arrive (less than 0: ahead). Worked out from when its
    /// sound arrives, as [`Grade::Estimated`].
    NotBelieved { off_ns: i64 },
}

impl Grade {
    /// A word for the state.
    pub fn name(self) -> &'static str {
        match self {
            Grade::Measured => "measured",
            Grade::Estimated => "estimated",
            Grade::NotBelieved { .. } => "not_believed",
        }
    }
}

/// Whether a source that names this machine's clock is believed.
#[derive(Clone, Copy, Debug, Default)]
struct Trust {
    /// Not believed: played by its arrivals.
    doubted: bool,
    /// For how long its blocks have spoken against the way it is taken now (wrong
    /// while believed, right while doubted), less what the blocks between took back,
    /// in nanoseconds.
    against_ns: i64,
    /// How much time its blocks count for.
    share: Share,
    /// How far its last block's time was from now, in nanoseconds: more than 0, too
    /// old; less, ahead.
    off_ns: i64,
    /// The least of that in this stretch of [`LEAST_OVER`] and in the one before, and
    /// when this one began.
    least: [Option<i64>; 2],
    least_since: Option<Ns>,
    /// Whether its time stands still against this machine's, and the slide for which it
    /// is not believed, if that is why.
    slide: Slide,
    slid: Option<Slid>,
    /// Not believed though its numbers were inside the limits: they slid, or lay ahead, or
    /// were older than the way here explains, or than is waited for.
    within: bool,
    /// What is lost of its sound for a wait that is set; whether it is not believed for that
    /// alone; and for how long hardly any would have been, and the least it was late has been
    /// under its limit, in nanoseconds.
    missed: Missed,
    lost: bool,
    fits_ns: i64,
}

/// What a block says of its source's clock.
#[derive(Clone, Copy, Debug)]
struct Told {
    /// How old it was as it arrived, for how much of that it lay here while the program stood
    /// still, how long it is and when that was.
    off_ns: i64,
    here_ns: i64,
    length_ns: i64,
    now: Ns,
    /// Older than that, in nanoseconds, it is always left out.
    most_ns: i64,
    /// How late all blocks may be.
    limit: Limit,
    /// How late one may come and still be heard, where whoever plays the source waits no
    /// longer than that whatever happens.
    waited_ns: Option<i64>,
    /// Whether its sound is placed by its numbers now.
    used: bool,
    /// Its numbers, where it has any.
    block: Option<Numbers>,
}

/// The stretch over which the least of a source's lateness is kept, in nanoseconds
/// (told for one to two of them).
const LEAST_OVER: Ns = 1_000_000_000;

impl Trust {
    fn note_least(&mut self, off_ns: i64, now: Ns) {
        if self
            .least_since
            .is_none_or(|since| now - since >= LEAST_OVER)
        {
            self.least_since = Some(now);
            self.least = [None, self.least[0]];
        }
        self.least[0] = Some(self.least[0].map_or(off_ns, |least| least.min(off_ns)));
    }

    /// The least lateness of the last 1 to 2 seconds. `None`: nothing has arrived.
    fn least_ns(&self) -> Option<i64> {
        self.least.iter().flatten().min().copied()
    }

    /// Looks at a block of a source that names this machine's clock, and says whether its
    /// numbers are taken as they are (`Some(true)`), the source is played by its arrivals
    /// (`Some(false)`), or this block is left out (`None`: its numbers are far from right,
    /// and it is not yet known whether that lasts). And whether that has just changed.
    ///
    /// A block a little over a limit is still taken by its numbers: it speaks against
    /// the source, but a source that lies at a limit loses no sound over it.
    fn judge(&mut self, s: &TrustSettings, told: Told) -> (Option<bool>, bool) {
        let Told {
            off_ns: off,
            here_ns,
            length_ns,
            now,
            most_ns,
            limit,
            waited_ns,
            used,
            block,
        } = told;
        let (early, late) = (s.early_most_ns.max(0), s.late_most_ns.max(0));
        let share = self.share.of(length_ns, now);
        self.off_ns = off;
        self.note_least(off, now);
        self.slide.note(s, off, now, block);
        match waited_ns {
            Some(most) => self.missed.note(s, (off, here_ns), share, most),
            None => self.missed = Missed::default(),
        }
        // (With what is waited for, too: later than that nothing is heard.)
        let bound = limit.waited(waited_ns);
        let under = bound.most_ns <= 0 || self.least_ns().is_some_and(|ns| ns <= bound.most_ns);
        self.fits_ns = if under && self.missed.hardly(s) {
            self.fits_ns.saturating_add(share)
        } else {
            0
        };
        if !self.doubted {
            // Inside the limits perhaps, but it does not stay where it is.
            let ended = self.slide.ended();
            let slid = ended.then(|| self.slide.found(s)).flatten();
            // (And not just put right.)
            let later = || off > limit.most_ns && self.slide.later(s, limit.most_ns);
            let wrong = ended && (slid.is_some() || self.slide.ahead(s) || later());
            // (Nor by numbers by which too little is heard.)
            if wrong || self.missed.too_much(s, used) {
                self.turn(true);
                self.slid = slid;
                self.within = true;
                self.lost = !wrong;
                return (Some(false), true);
            }
        }
        // Whether this block speaks against the way the source is taken now.
        let against = if self.doubted {
            off >= -(early / 4 * 3) && off <= late / 4 * 3
        } else {
            off < -early || off > late
        };
        if !against {
            let back = if self.doubted {
                share.saturating_mul(4)
            } else {
                share / 2
            };
            self.against_ns = (self.against_ns - back).max(0);
            return (Some(!self.doubted), false);
        }
        self.against_ns = self.against_ns.saturating_add(share);
        let needed = match (self.doubted, off < 0) {
            (true, _) => s.right_for_ns,
            (false, true) => s.early_for_ns,
            (false, false) => s.late_for_ns,
        };
        if self.against_ns >= needed.max(0) {
            // (Near the limit it takes longer.)
            let back_ns = if self.fits_ns >= s.right_near_for_ns {
                bound.most_ns
            } else {
                bound.back_ns
            };
            let heard = waited_ns.is_none() || self.fits_ns >= s.right_for_ns;
            let steady = || heard && self.slide.ended() && self.slide.steady(s, self.slid, back_ns);
            if self.doubted && !steady() {
                // Inside the limits for long enough, but not known to stay there.
                self.against_ns = needed.max(0);
                return (Some(false), false);
            }
            if self.doubted {
                self.slide.stood(s, self.slid, now);
            }
            // Taken the other way from here on, and begun anew.
            self.turn(!self.doubted);
            return (Some(!self.doubted), true);
        }
        let how = if self.doubted {
            // Right again, but not yet for long enough: still by its arrivals.
            Some(false)
        } else if off < -early.saturating_mul(2)
            || off > late.saturating_mul(2).min(most_ns).max(late)
        {
            None
        } else {
            Some(true)
        };
        (how, false)
    }

    /// The source is taken the other way from here on: all that speaks for or against it
    /// begins anew.
    fn turn(&mut self, doubted: bool) {
        self.doubted = doubted;
        self.against_ns = 0;
        self.slid = None;
        (self.within, self.lost) = (false, false);
        (self.missed, self.fits_ns) = (Missed::default(), 0);
    }

    /// Whether a source that isn't placed by its numbers yet, for a wait of `waited_ns` at the
    /// most, may be from the last block on.
    fn may_begin(&self, s: &TrustSettings, waited_ns: Option<i64>) -> bool {
        waited_ns.is_none_or(|most| self.off_ns <= most && self.missed.may_begin(s))
    }

    /// While the source is not believed, and that may as well be for a way here that takes
    /// long as for a wrong clock: the lateness that was allowed for, in nanoseconds. `trip`:
    /// whether the round trip is known, and `limit` with it. `None`: it is the clock, or it is
    /// believed.
    fn way_or_clock_ns(
        &self,
        s: &TrustSettings,
        limit: Limit,
        trip: bool,
        waited_ns: Option<i64>,
    ) -> Option<i64> {
        let least = self.least_ns().filter(|_| self.doubted)?;
        let bound = limit.waited(waited_ns);
        let from = if self.lost {
            // (Jitter on a way that is a little shorter does it too.)
            0
        } else if self.slid.is_some() {
            bound.most_ns
        } else {
            // It is not believed there yet, right or not ([`TrustSettings::right_near_for_ns`]).
            bound.back_ns
        };
        // (No way takes longer than there and back.)
        let to = if trip { limit.most_ns } else { s.late_most_ns };
        (bound.most_ns > 0 && (from..=to).contains(&least)).then_some(bound.most_ns)
    }

    /// The source's clock was set: how it lay before says nothing of how it lies now.
    fn set_anew(&mut self) {
        (self.missed, self.lost, self.fits_ns) = (Missed::default(), false, 0);
        self.least = [None; 2];
        self.least_since = None;
        self.slide = Slide::default();
        if self.slid.take().is_some() || self.within {
            // (Inside the limits all along, maybe: right only from here on.)
            self.within = false;
            self.against_ns = 0;
        }
    }
}

/// The same check for what comes without sound, a source's pictures: whether stamps that
/// name this machine's clock are believed, by the limits sound is held to. (Not by whether
/// they slide, lie a little ahead or are later than the way here explains: a picture is no
/// sample, and a few milliseconds of a clock are not seen.)
#[derive(Clone, Copy, Debug)]
pub struct Judge {
    settings: TrustSettings,
    trust: Trust,
}

impl Default for Judge {
    fn default() -> Self {
        Self::new(TrustSettings::default())
    }
}

impl Judge {
    /// Believes the source until its stamps say otherwise.
    pub fn new(settings: TrustSettings) -> Self {
        Self {
            settings: TrustSettings {
                ahead_most_ns: 0,
                slide_ns_per_s: 0,
                ..settings
            },
            trust: Trust::default(),
        }
    }

    /// Something stamped `off_ns` before it came at `now` (less than 0: ahead). It counts
    /// for `length_ns`, or for the time since the last if that is less. Whether the source
    /// is believed.
    pub fn note(&mut self, off_ns: i64, length_ns: i64, now: Ns) -> bool {
        let told = Told {
            off_ns,
            here_ns: 0,
            length_ns,
            now,
            most_ns: i64::MAX,
            limit: Limit::default(),
            waited_ns: None,
            used: true,
            block: None,
        };
        self.trust.judge(&self.settings, told);
        !self.trust.doubted
    }
}

/// How many stretches in a row must show the new offset before it is a step.
const STEP_NEW: usize = 5;
/// How many stretches before those the new offset is held against: so many that one
/// with late sound in it hides no step, so few that a slow drift never adds up to one.
const STEP_BACK: usize = 6;
/// How many stretches are kept.
const STEP_KEPT: usize = 32;

/// What the blocks of one stretch of time said.
#[derive(Clone, Copy, Debug, Default)]
struct Stretch {
    /// The least of how old the blocks were when they arrived, in nanoseconds.
    off_ns: i64,
    /// How far the numbers had moved against a plain count of the samples, on average,
    /// in nanoseconds.
    moved_ns: i64,
}

/// Finds the moment a source's clock was set.
///
/// A clock that is set shows twice: the source's numbers jump although its blocks go on
/// arriving as before, and from then on its blocks are older or newer by that jump. The
/// network does only one of the two at a time:
///
/// - a slower or faster way, or a sender that stood still and then sends all it has:
///   the blocks are older for a while or for good, but the numbers go on without a jump;
/// - a pause of the sender, or lost blocks: the numbers jump, but time has passed as
///   well, and the blocks are as old as before.
///
/// Only sound thrown away out of a queue that had built up looks the same: the numbers
/// jump ahead and the blocks get newer. There they were older than usual just before.
///
/// [`NetIn`] has one of these; whoever places sound by its source's own times without it
/// uses one too, so that a step is the same everywhere.
#[derive(Clone, Debug, Default)]
pub struct Steps {
    /// The number the next block has if nothing jumps.
    next: Option<SampleNo>,
    /// All jumps so far added up, in samples. (Jitter of the numbers adds up to nothing.)
    moved: i64,
    /// The running stretch: its start, the least age, the jumps' sum over its blocks and
    /// how many they are.
    since: Option<Ns>,
    off_ns: i64,
    sum: i128,
    blocks: i64,
    /// The stretches before, the newest last, and how many there are.
    past: [Stretch; STEP_KEPT],
    kept: usize,
}

impl Steps {
    /// Notes a block of `len` samples that was `off_ns` old when it arrived at `now`.
    /// Says whether the source's clock is found to have been set, once for each time
    /// ([`TrustSettings::step_least_ns`]).
    pub fn note(
        &mut self,
        account: &Account,
        len: i64,
        off_ns: i64,
        now: Ns,
        settings: &TrustSettings,
    ) -> bool {
        if self.since.is_some_and(|since| now < since) {
            // This machine's own time was set back: nothing before compares.
            *self = Self::default();
        }
        if let Some(next) = self.next {
            self.moved = self
                .moved
                .saturating_add(account.first.saturating_sub(next));
        }
        self.next = Some(account.first.saturating_add(len));
        let stretch = i128::from(settings.step_for_ns.max(5_000_000) / STEP_NEW as i64);
        let since = *self.since.get_or_insert(now);
        let mut found = false;
        if self.blocks > 0 && now - since >= stretch {
            self.past.copy_within(1.., 0);
            self.past[STEP_KEPT - 1] = Stretch {
                off_ns: self.off_ns,
                moved_ns: length_ns((self.sum / i128::from(self.blocks)) as i64, account.rate),
            };
            self.kept = (self.kept + 1).min(STEP_KEPT);
            self.since = Some(now);
            (self.sum, self.blocks) = (0, 0);
            found = self.stepped(settings.step_least_ns);
            if found {
                self.kept = 0;
            }
        }
        self.off_ns = if self.blocks == 0 {
            off_ns
        } else {
            self.off_ns.min(off_ns)
        };
        self.sum += i128::from(self.moved);
        self.blocks += 1;
        found
    }

    /// Whether the last [`STEP_NEW`] stretches lie a step of `least_ns` or more away
    /// from one before them.
    fn stepped(&self, least_ns: i64) -> bool {
        if least_ns <= 0 || self.kept <= STEP_NEW {
            return false;
        }
        let past = &self.past[STEP_KEPT - self.kept..];
        let (before, new) = past.split_at(self.kept - STEP_NEW);
        let off = new.iter().map(|s| s.off_ns).min().unwrap_or(0);
        let low = new.iter().map(|s| s.moved_ns).min().unwrap_or(0);
        let high = new.iter().map(|s| s.moved_ns).max().unwrap_or(0);
        before
            .iter()
            .enumerate()
            .rev()
            .take(STEP_BACK)
            .any(|(i, old)| {
                // By how much the numbers have moved ahead since (less than 0: back).
                let by = if low > old.moved_ns {
                    low.saturating_sub(old.moved_ns)
                } else {
                    high.min(old.moved_ns).saturating_sub(old.moved_ns)
                };
                let size = by.saturating_abs();
                // It stays where it went. (A drift goes on: over the new stretches it
                // moves nearly as far as since the old one.)
                let stays = high.saturating_sub(low) <= size / 4;
                // The blocks got newer by as much as the numbers moved ahead.
                let newer = old.off_ns.saturating_sub(off);
                let alike = newer.saturating_sub(by).saturating_abs() <= size / 2;
                // Ahead: not out of a queue that had built up.
                let usual = before[..=i].iter().map(|s| s.off_ns).min().unwrap_or(0);
                let queued = by > 0 && old.off_ns.saturating_sub(usual) > size / 2;
                size >= least_ns && stays && alike && !queued
            })
    }
}

/// How a source on another clock is taken: its clock's fit and what numbers its sound.
struct Foreign {
    fit: Fit,
    taker: Taker,
    /// Its first sound, until the fit can place it.
    waiting: Option<Waiting>,
    /// Its place by the count of its samples: its sound goes on though its numbers don't.
    count: ByCount,
    /// When its numbers last jumped and that was not taken for time that passed.
    moved_at: Option<Ns>,
    /// What the way here was found to take at least before its clock went wrong, in
    /// nanoseconds: its sound is placed that much before it arrives, so what is said of
    /// its delay is still true.
    way_ns: i64,
    /// Its fit follows a clock that slides ([`FitSettings::of_slide`]).
    slides: bool,
    /// Its numbers placed its sound until its clock had had another name than this machine's
    /// for [`TrustSettings::carry_ns`]: nothing was wrong with them.
    carried: bool,
}

/// How long a hole is left between a source's sound taken one way and its sound taken
/// another, in nanoseconds: the two do not go on from one another, and whoever plays
/// across the place covers a hole without a step.
const SEAM_NS: i64 = 2_000_000;

/// By how much the least lateness of a source's stretches may differ and still tell of one
/// way and one clock, in nanoseconds: less than a clock that is set is off by.
const ALIKE_NS: i64 = 10_000_000;

/// How late a stretch's least late block was where its sound was placed, in nanoseconds.
fn late_there(p: &Point, rate: u32) -> i64 {
    p.off_ns.saturating_add(length_ns(p.by, rate))
}

/// The same for the one that was the latest.
fn latest_there(p: &Point, rate: u32) -> i64 {
    p.most_ns.saturating_add(length_ns(p.most_by, rate))
}

/// The newest of some stretches, as far back as they all tell of one way and one clock.
fn alike(points: &[Point], rate: u32) -> &[Point] {
    let newest = points.last().map_or(0, |p| late_there(p, rate));
    let off = |p: &Point| late_there(p, rate).saturating_sub(newest);
    let fits = |p: &&Point| off(p).saturating_abs() <= ALIKE_NS;
    let count = points.iter().rev().take_while(fits).count();
    &points[points.len() - count..]
}

/// Lets go of the sound in the rings from a little before `at` on: what comes there does
/// not go on from it.
fn leave_a_hole(writers: &mut [Writer], at: Ns, rate: u32) {
    let from = sample_at(at - Ns::from(SEAM_NS), rate);
    for writer in writers {
        writer.forget_from(from);
    }
}

/// Sound that waits to be placed.
struct Waiting {
    rows: Vec<Vec<f32>>,
    /// The stretches in it whose numbers go on without a jump: first number and length.
    runs: Vec<(SampleNo, usize)>,
    frames: i64,
}

impl Waiting {
    /// With room for `room` frames of `channels` channels.
    fn new(channels: usize, room: usize) -> Self {
        Self {
            rows: (0..channels).map(|_| Vec::with_capacity(room)).collect(),
            runs: Vec::new(),
            frames: 0,
        }
    }

    /// [`NetIn::change_channels`]: a channel that is new was silent until now.
    fn change_channels(&mut self, from: &[Option<usize>]) {
        let frames = self.frames.max(0) as usize;
        let before = std::mem::take(&mut self.rows);
        self.rows = moved(before, from, || vec![0.0; frames]);
    }

    fn keep<C: AsRef<[f32]>>(&mut self, first: SampleNo, channels: &[C], len: usize) {
        for (c, row) in self.rows.iter_mut().enumerate() {
            match channels.get(c) {
                Some(channel) => row.extend_from_slice(&channel.as_ref()[..len]),
                None => row.resize(row.len() + len, 0.0),
            }
        }
        match self.runs.last_mut() {
            Some((from, run)) if from.saturating_add(*run as i64) == first => *run += len,
            _ => self.runs.push((first, len)),
        }
        self.frames += len as i64;
    }
}

/// Sound that arrives from another machine.
pub struct NetIn {
    rate: u32,
    writers: Vec<Writer>,
    learned: Learned,
    /// How it is learned; [`LearnSettings::of_counted`] for a source without numbers.
    learn_settings: LearnSettings,
    /// For the fit of a source on another clock: with a network between.
    fit_settings: FitSettings,
    take_settings: TakeSettings,
    /// The clock and rate of the source's numbers, as last seen.
    source: Option<(Clock, u32)>,
    /// The clock the time is read from here, as last seen.
    here: Option<Clock>,
    /// Since when the source is taken by its numbers though the two have different names
    /// ([`TrustSettings::carry_ns`]).
    carried: Option<Ns>,
    /// For a source on another clock.
    foreign: Option<Foreign>,
    /// Whether any sound has gone into the rings.
    wrote: bool,
    known: Delay,
    trust_settings: TrustSettings,
    trust: Trust,
    steps: Steps,
    /// The number the next block has if nothing jumps, and what had been added to the last
    /// one on its way ([`Account::added_ns`]).
    next: Option<(SampleNo, u32)>,
    /// The source's numbers, where they jumped and it is not yet known what they are worth.
    aside: Option<Aside>,
    /// The small jumps of the source's numbers.
    creep: Creep,
    /// The round trips of its connection, the last one handed along with its blocks, and
    /// how late those may be for that.
    trips: Trips,
    trip: Option<Trip>,
    limit: Limit,
    /// Whether its sound keeps arriving after its place.
    behind: Behind,
    /// How the last block's numbers were taken.
    grade: Option<Grade>,
    /// Blocks whose numbers were left out, and those of them whose sound was too.
    left_out: u64,
    dropped: u64,
    /// How often the way the source is taken has changed, its clock was set, or its
    /// numbers became those of another clock or rate.
    taken_anew: u64,
    /// How often [`NetIn::set_wait`] changed something.
    waits_anew: u64,
    /// Whether the source's sound comes in time by its numbers as they are now: before that is
    /// known it is not placed by them ([`NetIn::missed_from_ns`]).
    in_time: bool,
    /// When the last block arrived.
    arrived_at: Option<Ns>,
    /// The clock and the time a block came at that cannot be on the timeline of the ones
    /// before it, until the next one tells whether time goes on from there.
    odd: Option<(Clock, Ns)>,
    /// Three quarters of a ring, in nanoseconds: sound older than that has no place.
    ring_ns: i64,
    /// When the side that plays stood still ([`NetIn::excused_by`]).
    still: Vec<Arc<Still>>,
    /// How long the next block lay in this program ([`NetIn::lay_here`]).
    lay_ns: i64,
}

/// For how much of `late`, a block's lateness in nanoseconds as it is looked at at `now`, it
/// lay here because the program stood still.
fn lay_here(still: &[Arc<Still>], late: i64, now: Ns) -> i64 {
    if late <= 0 {
        return 0;
    }
    // (Those that stood still did at the same time, mostly: the longest counts.)
    let stood = still
        .iter()
        .map(|still| still.within(now - Ns::from(late), now));
    stood.max().unwrap_or(0)
}

/// The rest of it: what it was late on its way.
fn on_its_way(still: &[Arc<Still>], late: i64, now: Ns) -> i64 {
    match lay_here(still, late, now) {
        0 => late,
        here => (late - here).max(0),
    }
}

impl NetIn {
    /// Writes into `writers`, one ring for each channel, whose samples are numbered on
    /// this machine's timeline at `rate` a second.
    ///
    /// `fit` is how a source on another clock is fitted. Its blocks come over a network,
    /// so its figures for that count ([`FitSettings::network`]).
    pub fn new(
        rate: u32,
        writers: Vec<Writer>,
        learn: LearnSettings,
        fit: FitSettings,
        take: TakeSettings,
    ) -> Self {
        let ring = writers.first().map_or(0, Writer::len) as i64;
        let ring_ns = length_ns(ring / 4 * 3, rate);
        // (What the rings don't hold can't be waited for.)
        let learn = match ring_ns {
            0 => learn,
            held => LearnSettings {
                most_ns: learn.most_ns.min(held),
                ..learn
            },
        };
        Self {
            rate,
            writers,
            learned: Learned::new(learn),
            learn_settings: learn,
            fit_settings: fit.over_network(),
            take_settings: take,
            source: None,
            here: None,
            carried: None,
            foreign: None,
            wrote: false,
            known: Delay::none(),
            trust_settings: TrustSettings::default(),
            trust: Trust::default(),
            steps: Steps::default(),
            next: None,
            aside: None,
            creep: Creep::default(),
            trips: Trips::default(),
            trip: None,
            limit: Limit::default(),
            behind: Behind::default(),
            grade: None,
            left_out: 0,
            dropped: 0,
            taken_anew: 0,
            waits_anew: 0,
            in_time: false,
            arrived_at: None,
            odd: None,
            ring_ns,
            still: Vec::new(),
            lay_ns: 0,
        }
    }

    /// `still` is told of each call of the card that plays this sound. What a block is late
    /// by because this program stood still is then not learned as the network's
    /// ([`crate::still`]), and speaks against no numbers where the wait is set
    /// ([`TrustSettings::lost_most_percent`]). Where another thread hands the sound on before
    /// the card plays it, one of its own may be given too. Takes memory.
    pub fn excused_by(&mut self, still: Arc<Still>) {
        self.still.push(still);
    }

    /// The next block had come `ns` nanoseconds before it is given to [`NetIn::arrived`], and
    /// lay in this program since. By so much it is late through this program, not through the
    /// network ([`Learned::came_from`]).
    pub fn lay_here(&mut self, ns: i64) {
        self.lay_ns = ns.max(0);
    }

    /// Asks only the blocks that came from `from` on how long the network is to be waited for,
    /// where less would do for them ([`Learned::only_since`]).
    pub fn only_since(&mut self, from: Ns) {
        self.learned.only_since(from);
    }

    /// Begins the path with what it was found to need another time
    /// ([`Learned::remember`]). Before the source's first block, at `now` read from
    /// `here`. It is let go of like all that was learned when the path is taken anew.
    /// `false`: it is not taken (too old, longer than the rings hold, or the source is
    /// heard already).
    pub fn remember(&mut self, what: Remembered, now: Ns, here: Clock) -> bool {
        if self.source.is_some() || what.late_ns > self.ring_ns {
            return false;
        }
        self.here = Some(here);
        self.learned.remember(what, now)
    }

    /// What there is to remember of the path for another time ([`Learned::learned`]).
    /// `None` too while the source is not believed for its clock, or while its blocks
    /// speak against it or keep coming after their place: how late they seem then says
    /// nothing of the network, or not yet.
    pub fn learned(&self) -> Option<Remembered> {
        let raised = |now| self.behind.raised(&self.trust_settings, now) > 0;
        if self.trust.doubted
            || self.trust.against_ns > 0
            || self.in_question()
            || self.arrived_at.is_some_and(raised)
        {
            return None;
        }
        self.learned.learned()
    }

    /// How far the source's numbers are trusted to tell the time, as of its last
    /// block. `None`: nothing has arrived.
    pub fn grade(&self) -> Option<Grade> {
        self.grade
    }

    /// When a source that names this machine's clock is no longer believed.
    pub fn set_trust(&mut self, settings: TrustSettings) {
        self.trust_settings = settings;
    }

    /// The round trip of the connection the source's sound comes over, measured at `now`,
    /// in nanoseconds: sound that is always later than that has old numbers
    /// ([`TrustSettings::over_trip_ns`]). Call it once for each measurement, not again with
    /// the last one: a path that has become busy is known by the next. `None`: not known
    /// from here on, as with another connection.
    pub fn round_trip(&mut self, trip_ns: Option<i64>, now: Ns) {
        self.trips.note(trip_ns, now);
    }

    /// [`NetIn::round_trip`] as it comes along with every block: before the block itself, at
    /// `now`. What was counted already is not again, and with `None` (another connection, or
    /// nothing measured yet) what was before is forgotten.
    pub fn follow_trip(&mut self, trip: Option<Trip>, now: Ns) {
        if trip != self.trip {
            self.trip = trip;
            self.trips.note(trip.map(|trip| trip.ns()), now);
        }
    }

    /// Whether the source is still believed though it may turn out that it can't be: its
    /// numbers have jumped, or all its sound comes later than the way here takes. Whoever
    /// lines others up with it should not wait for it until that is known.
    pub fn in_question(&self) -> bool {
        let late = || {
            let most_ns = self.most_late_ns();
            most_ns > 0 && self.late_least_ns().is_some_and(|least| least > most_ns)
        };
        !self.trust.doubted && self.trust.least_since.is_some() && (self.aside.is_some() || late())
    }

    /// While the source is not believed, and that may as well be for a way here that takes
    /// long as for a wrong clock: the lateness that was allowed for, in nanoseconds
    /// ([`TrustSettings::least_late_most_ns`], or how long is waited at the most if that is
    /// less: [`NetIn::set_wait`]). Its sound may be less late than that: near it a source is
    /// believed again only after a while ([`TrustSettings::right_near_for_ns`]), and jitter
    /// alone makes sound miss a wait. `None`: it is the clock, or it is believed.
    pub fn way_or_clock_ns(&self) -> Option<i64> {
        let trip = self.trips.most().is_some();
        self.trust
            .way_or_clock_ns(&self.trust_settings, self.limit, trip, self.waited_ns())
    }

    /// The longest the network is ever waited for, in nanoseconds, where that is set
    /// ([`NetIn::set_wait`]) and the source is placed by its numbers at all (one at another
    /// rate is not). `None`: as long as it takes.
    fn waited_ns(&self) -> Option<i64> {
        let by_numbers = self.source.is_some_and(|(_, rate)| rate == self.rate);
        (self.learned.settings().wait.most_ns()).filter(|_| by_numbers)
    }

    /// From what lateness on a block is not in time however long is waited, in nanoseconds:
    /// it is not heard by its numbers, whatever is wrong (its clock, or a way that takes too
    /// long for that wait). A source is placed by its numbers from its first block on if that
    /// is in time, else once hardly any was not for [`TrustSettings::late_for_ns`]; and no
    /// longer when more than [`TrustSettings::lost_most_percent`] of that time are lost.
    /// `None`: it is waited for as long as it takes.
    fn missed_from_ns(&self) -> Option<i64> {
        let more = self.trust_settings.behind_by_ns.max(0);
        self.waited_ns().map(|ns| ns.saturating_add(more).max(1))
    }

    /// How late all of the source's blocks may be: as its way here explains, and as is
    /// waited for. 0: any.
    fn most_late_ns(&self) -> i64 {
        self.limit.waited(self.missed_from_ns()).most_ns
    }

    /// How far the time of a source that names this machine's clock is from that
    /// clock, in nanoseconds, while it is not believed for it: more than 0, its
    /// numbers are that old when they arrive; less, they lie ahead. `None`: believed,
    /// or on another clock anyway.
    pub fn clock_off_ns(&self) -> Option<i64> {
        match self.grade {
            Some(Grade::NotBelieved { off_ns }) => Some(off_ns),
            _ => None,
        }
    }

    /// Whether a source that is not believed looks right again: its numbers are inside what
    /// is believed now, and are watched for a while ([`TrustSettings::right_for_ns`]) before
    /// they are. Until then it is played by its arrivals as before.
    pub fn clock_looks_right(&self) -> bool {
        self.clock_off_ns().is_some()
            && self.trust.against_ns > 0
            && self.trust.slid.is_none()
            && (self.late_least_ns()).is_some_and(|least| self.may_be_right(least))
    }

    /// The least by which the blocks of a source that names this machine's clock
    /// were late over the last 1 to 2 seconds, in nanoseconds (less than 0: ahead):
    /// what the way here takes at least, and whatever the source's clock is off by. A
    /// large figure that hardly moves is a clock, not a network, and so is one that moves
    /// evenly. `None`: on another clock, or nothing has arrived.
    pub fn late_least_ns(&self) -> Option<i64> {
        self.trust.least_ns()
    }

    /// What the way here takes at least, in nanoseconds, of a source of `rate` that is placed
    /// by its numbers: as [`NetIn::late_least_ns`], but of all that is known of it, some half a
    /// minute. The network may be slow just now.
    fn quickest_ns(&self, rate: u32) -> Option<i64> {
        let points = self.trust.slide.stretches().iter();
        points
            .map(|p| late_there(p, rate))
            .chain(self.late_least_ns())
            .min()
    }

    /// How many blocks came whose numbers were left out while their source was still
    /// believed: far from right (more than twice a limit of [`TrustSettings`], or older
    /// than the rings hold), or after a jump, until it is known what they are worth. After
    /// a jump the sound is heard all the same, where it goes on from the block before; what
    /// is stamped by the source's clock must not be placed by such a block.
    ///
    /// Also the blocks that came at a time that cannot be (this machine's clock for one
    /// moment another), whose sound goes on all the same, and those later than any way takes
    /// ([`LearnSettings::most_ns`]): nothing is learned from either.
    ///
    /// Of most of these the sound is played, only beside their numbers. Those whose sound was
    /// left out as well are [`NetIn::dropped`].
    pub fn left_out(&self) -> u64 {
        self.left_out
    }

    /// How many of the blocks [`NetIn::left_out`] counts had their sound left out too: no
    /// place was known for it. Only that is lost; the others' was played beside their numbers.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// How often the network brought nothing for a while and then all of it at once, and the
    /// longest time it did ([`LearnSettings::dead_ns`]): what that held up is late and
    /// missing, and not learned. What was lost meanwhile and never came is only missing.
    pub fn dead_moments(&self) -> DeadMoments {
        self.learned.dead_moments()
    }

    /// How often the way the source is taken has changed (by its numbers, or by its
    /// arrivals), its clock was found to have been set ([`TrustSettings::step_least_ns`])
    /// or to slide at another pace than before while it is not believed, or its blocks
    /// name another clock or rate than before and don't go on where they were, or the time here
    /// goes on somewhere else (the site's clock is heard for the first time, or it is set
    /// ahead). Its sound begins anew each time, and what was learned of its path too: whoever
    /// plays it begins its delay anew ([`CardOut::delay_anew`], or [`Held::begin_anew`] and
    /// [`Player::begin_anew`]).
    /// [`Needs`](crate::needs::Needs) tells it to another thread.
    pub fn taken_anew(&self) -> u64 {
        self.taken_anew
    }

    /// Begins the source anew: what was learned and fitted before says nothing of what
    /// comes.
    fn take_anew(&mut self) {
        self.taken_anew += 1;
        self.learned.forget();
        self.behind = Behind::default();
        self.foreign = None;
        self.aside = None;
    }

    /// Whether `now`, read from `here`, can't be on the timeline the blocks came by until
    /// now: another clock that shows another time, or the same one gone ahead by more than
    /// any pause, or back by more than the rings hold. (Back is not looked at for a source on
    /// this machine's clock: its numbers tell.)
    fn elsewhere(&self, now: Ns, here: Clock) -> bool {
        let Some(at) = self.arrived_at else {
            return false;
        };
        let gone = now - at;
        if self.here != Some(here) {
            return gone.abs() > ANOTHER_TIME_NS;
        }
        let by_it = (self.source).is_some_and(|(clock, _)| clock.same_as(&here));
        gone > LONGEST_PAUSE_NS || (!by_it && gone < -self.held_ns())
    }

    /// What the rings hold, for telling times apart: a second at least.
    fn held_ns(&self) -> Ns {
        Ns::from(self.ring_ns).max(1_000_000_000)
    }

    /// The source's clock, this machine's, or both have another name from the block `account`
    /// of `len` samples on: whether its sound goes on as if they had not. `came`: when the
    /// block came, and `turned` when the one before did, where this machine's clock is another
    /// (`None`: it is the same).
    ///
    /// A source placed by its arrivals goes on where its numbers do. One that is placed by its
    /// numbers does if it is as old as it was by the time here.
    fn goes_on(&self, account: &Account, len: i64, came: Ns, turned: Option<Ns>) -> bool {
        let Some((clock, rate)) = self.source else {
            return false;
        };
        // (A count made here says nothing of another's.)
        if rate != account.rate || clock.is_counted() || account.clock.is_counted() {
            return false;
        }
        let counts_on = |next: SampleNo| {
            let jump = account.first.saturating_sub(next).saturating_abs();
            jump <= samples_up(SAME_TIME_NS, rate).max(len)
        };
        if let Some(foreign) = &self.foreign {
            return counts_on(foreign.count.next());
        }
        let carries = self.trust_settings.carry_ns > 0 && !self.trust.doubted;
        if !carries || self.grade != Some(Grade::Measured) {
            return false;
        }
        let (Some((next, added_ns)), Some(usual_ns)) = (self.next, self.late_least_ns()) else {
            return false;
        };
        let Some(turned) = turned else {
            return counts_on(next);
        };
        // (One of the two alone may have come late.)
        let before = turned - start_of(next, rate) - Ns::from(added_ns);
        let old = before.min(came - account.earliest());
        (old - Ns::from(usual_ns)).abs() <= Ns::from(SAME_TIME_NS)
    }

    /// Lets go of what was found out about the numbers of a source that named this machine's
    /// clock.
    fn judge_anew(&mut self) {
        self.trust = Trust::default();
        self.steps = Steps::default();
        self.behind = Behind::default();
        (self.next, self.aside) = (None, None);
        self.in_time = false;
    }

    /// The time a block came at and the clock that is read from, as the block is to be taken:
    /// `now` and `here`, where they go on from the ones before.
    ///
    /// Where they don't (another clock, however near its time is, or a time that can't be),
    /// one block says nothing: it is taken as if it had come its own length after the one
    /// before, by the clock of then. If the next one goes on from it, this machine is on
    /// another clock from there on, and the source is placed anew by it
    /// ([`NetIn::by_another_clock`]).
    ///
    /// `None`: the block is left out. Its own numbers are by the other clock too, and have
    /// no place on the timeline of now.
    fn moment_of(
        &mut self,
        account: &Account,
        len: i64,
        now: Ns,
        here: Clock,
    ) -> Option<(Ns, Clock)> {
        let (Some(before), Some(at)) = (self.here, self.arrived_at) else {
            return Some((now, here));
        };
        let far = self.elsewhere(now, here);
        // The source goes by the other clock from this very block on: it says so itself.
        let with_it = before != here
            && account.clock.same_as(&here)
            && self.source.is_some_and(|(clock, _)| !clock.same_as(&here));
        if !far && (before == here || with_it) {
            self.odd = None;
            return Some((now, here));
        }
        let held = self.held_ns();
        let odd = (self.odd).filter(|(on, at)| *on == here && (now - at).abs() <= held);
        let Some((_, first)) = odd else {
            self.odd = Some((here, now));
            self.left_out += 1;
            return (!with_it).then(|| (at + Ns::from(length_ns(len, account.rate)), before));
        };
        self.odd = None;
        self.by_another_clock(first, now, here, far);
        Some((now, here))
    }

    /// This machine is on another clock (`here`) since the block before, which came at
    /// `first`. How late a block is can only be told by a line on the same timeline.
    ///
    /// Where the other clock shows nearly the same time (not `far`), a source placed by its
    /// arrivals gets its line anew from those two blocks: its sound goes on, moved by no more
    /// than the two clocks are apart. Else all that lies on the timeline before is let go of,
    /// the line and the sound in the rings.
    fn by_another_clock(&mut self, first: Ns, now: Ns, here: Clock, far: bool) {
        if !far {
            if let Some(foreign) = &mut self.foreign {
                let (end, at) = (foreign.count.end(), first - Ns::from(foreign.way_ns));
                let was = foreign.fit.time_of(end as f64);
                foreign.fit.begin_again(end, at);
                if was.is_some_and(|was| (at - was).abs() > Ns::from(SEAM_NS)) {
                    leave_a_hole(&mut self.writers, at, self.rate);
                }
            }
            return;
        }
        // (The way here is the same, and so is what it was found to need. But not where the
        // source's own numbers tell how late it is by one of the two clocks only.)
        let on_either = |clock: Clock| {
            clock.same_as(&here) || self.here.is_some_and(|before| clock.same_as(&before))
        };
        let kept = (self.source)
            .filter(|(clock, _)| !on_either(*clock))
            .and_then(|_| self.learned());
        self.take_anew();
        if let Some(kept) = kept {
            self.learned.remember(kept, now);
        }
        self.trust = Trust::default();
        self.steps = Steps::default();
        self.next = None;
        self.carried = None;
        self.wrote = false;
        for writer in &mut self.writers {
            writer.begin_again();
        }
        self.here = Some(here);
    }

    /// `now`, or when the last block came where `now` can't be on its timeline: what was
    /// learned must not grow old by a time that never was.
    fn believable(&self, now: Ns) -> Ns {
        let here = self.here.unwrap_or_default();
        match self.arrived_at {
            Some(at) if self.odd.is_some() || self.elsewhere(now, here) => at,
            _ => now,
        }
    }

    /// By how many samples numbers must jump at least to be a clock that was set.
    fn least_jump(&self, rate: u32) -> i64 {
        match self.trust_settings.step_least_ns {
            least if least > 0 => samples_up(least, rate).max(1),
            _ => i64::MAX,
        }
    }

    /// Looks for a jump of the numbers of a source that is believed: from there on they
    /// are put aside. And whether the ones put aside have shown to be right: its clock was
    /// set, and it is taken anew by them. The block is `len` samples long and `off` old as
    /// it arrives.
    fn look_for_a_jump(&mut self, account: &Account, len: i64, off: i64, now: Ns) {
        let next = (account.first.saturating_add(len), account.added_ns);
        let was = self.next.replace(next);
        if self.trust.doubted || !self.in_time || account.rate != self.rate {
            // (Placed by the count of its samples in any case.)
            return;
        }
        let by = was.map_or(0, |(next, added_ns)| {
            let s = &self.trust_settings;
            let least_ns = match s.back_least_ns {
                least if least > 0 => least,
                _ => s.step_least_ns,
            };
            let more = i64::from(account.added_ns) - i64::from(added_ns);
            unexplained(
                account.first.saturating_sub(next),
                more,
                least_ns,
                account.rate,
            )
        });
        if by.saturating_abs() >= self.least_jump(account.rate)
            && let Some(usual_ns) = self.late_least_ns()
        {
            let had = self.aside;
            let place = account.first.saturating_sub(had.map_or(0, |a| a.by));
            if by < 0 && self.fills_a_hole(place, len) {
                // One block that comes after those that follow it.
                self.next = was;
                return;
            }
            // (Sound thrown away out of a queue: as late as it was before that filled.)
            let queued = had.is_none()
                && by > 0
                && (self.trust.slide.least_ns()).is_some_and(|least| off >= least);
            if !queued {
                let jump = Jump {
                    by,
                    rate: account.rate,
                    off_ns: off,
                    usual_ns,
                };
                self.aside = Aside::after(had, jump, self.trust_settings.step_least_ns, now);
            }
            if had.is_some() && self.aside.is_none() {
                self.steps = Steps::default();
            }
        } else if by != 0 && self.is_out_of_turn(account, len, by, off, now) {
            self.next = was;
            return;
        }
        let s = &self.trust_settings;
        let for_ns = if self.aside.is_some_and(|aside| aside.crept()) {
            // (Until it would have shown that they slide.)
            s.step_for_ns.saturating_add(s.slide_for_ns)
        } else {
            s.step_for_ns
        };
        let Some(aside) = &mut self.aside else {
            return;
        };
        let least = aside.note(off, now, for_ns);
        let aside = *aside;
        if let Some(least) = least.filter(|least| self.may_be_right(*least)) {
            self.take_anew();
            // (As late as before against the least, which is another now.)
            let other = least.saturating_sub(aside.usual_ns);
            for p in alike(self.trust.slide.stretches(), account.rate) {
                let most = latest_there(p, account.rate).saturating_add(other);
                self.learned.note(most, p.most_at);
            }
            self.steps = Steps::default();
            self.trust.set_anew();
            if aside.by < 0 {
                leave_a_hole(&mut self.writers, account.taken_at(), self.rate);
            }
        }
    }

    /// Looks at a jump of the numbers by `by` samples that is smaller than one that counts
    /// either way: numbers that go back are put aside all the same
    /// ([`TrustSettings::back_least_ns`]), and followed while they are. `true`: it is no jump,
    /// but one block that comes after those that follow it, or a second time.
    fn is_out_of_turn(&mut self, account: &Account, len: i64, by: i64, off: i64, now: Ns) -> bool {
        let rate = account.rate;
        let ahead = self.aside.map_or(0, |aside| aside.by);
        let usual = self.aside.map(|aside| aside.usual_ns);
        let Some(usual_ns) = usual.or_else(|| self.late_least_ns()) else {
            return false;
        };
        // How late the block is, more or less than usual, with its numbers taken to lie so
        // many samples ahead of where its sound goes on.
        let late = |ahead: i64| {
            off.saturating_add(length_ns(ahead, rate))
                .saturating_sub(usual_ns)
        };
        if by < 0 && by.saturating_neg() >= (len / 2).max(1) {
            let too_soon = late(ahead.saturating_add(by)) < -(length_ns(len, rate) / 2);
            let place = account.first.saturating_sub(ahead);
            if too_soon || (by.saturating_neg() >= len && self.fills_a_hole(place, len)) {
                return true;
            }
        }
        self.creep.note(by, len);
        // (Sound thrown away out of a queue is only as late as before that filled.)
        let sooner =
            (self.trust.slide.least_ns()).is_none_or(|least| off < least) && self.may_be_right(off);
        match &mut self.aside {
            Some(aside) if aside.crept() => {
                // (Ahead, and no sooner than usual: time that passed, or sound that was lost.)
                let passed =
                    by >= self.creep.least.max(1) && late(ahead) >= -(length_ns(by, rate) / 2);
                if !passed {
                    aside.follow(by, self.creep.least, now);
                    if aside.by >= 0 {
                        // Back where they were, or further.
                        self.aside = None;
                    }
                }
            }
            None if by < 0 && self.creep.creeps() => {
                // (From where the last block ended: what the steps before it left out is over.)
                self.aside = Some(Aside::creeping(by, usual_ns, now));
            }
            None if by >= self.creep.least.max(1)
                && self.creep.calm()
                && sooner
                && late(0) < -(length_ns(by, rate) / 2) =>
            {
                self.all_sooner_by(length_ns(by, rate), now);
            }
            _ => {}
        }
        false
    }

    /// The clock of a source that is placed by its numbers was set ahead by `by_ns`, less than
    /// jumps count from ([`TrustSettings::step_least_ns`]), and it still is where time and
    /// network allow: all its sound comes that much sooner by its numbers, and what was
    /// learned with the numbers before is that much less. Without this what a step back had
    /// added would be waited for long after the clock was right again.
    fn all_sooner_by(&mut self, by_ns: i64, now: Ns) {
        let before = self.learned.own_need(now);
        self.learned.all_later_by(by_ns.saturating_neg());
        self.behind = Behind::default();
        let less = before - self.learned.own_need(now);
        // (The pictures that are stamped by that clock learned the same.)
        self.taken_anew += u64::from(less > self.learned.settings().start_off_ns.max(0));
    }

    /// Whether a source whose blocks are `least` late at least may be on this machine's
    /// clock, and is heard by it.
    fn may_be_right(&self, least: i64) -> bool {
        self.trust_settings.may_be_right(least, self.most_late_ns())
    }

    /// Whether the rings have nothing yet where a block of `len` samples would go: half of
    /// it at least, at a place they still hold.
    fn fills_a_hole(&self, first: SampleNo, len: i64) -> bool {
        // (Of the channel that is there the longest: one that is new has holes only.)
        let readers = self.writers.iter().map(Writer::reader);
        let Some(reader) = readers.min_by_key(|r| r.first().unwrap_or(i64::MAX)) else {
            return false;
        };
        let held = |newest: SampleNo| {
            first > newest.saturating_sub(samples_up(self.ring_ns, self.rate))
                && reader.first().is_some_and(|begin| first >= begin)
        };
        if !reader.newest().is_some_and(held) {
            return false;
        }
        let mut holes = Vec::new();
        reader.missing(first, len.max(0) as usize, &mut holes);
        holes.iter().map(|hole| hole.end - hole.start).sum::<i64>() >= (len / 2).max(1)
    }

    /// Whether the numbers of a block of `len` samples, `off` old as it arrives, are taken
    /// as they are (`Some(true)`), the source is played by its arrivals (`Some(false)`), or
    /// this block is left out (`None`): [`Trust::judge`].
    fn believes(&mut self, account: &Account, len: i64, off: i64, now: Ns) -> Option<bool> {
        let aside = self.aside;
        let missed_from_ns = self.missed_from_ns();
        let told = Told {
            off_ns: off,
            here_ns: lay_here(&self.still, off, now),
            length_ns: length_ns(len, account.rate),
            now,
            most_ns: self.ring_ns,
            limit: self.limit,
            waited_ns: missed_from_ns,
            used: self.in_time,
            block: Some(Numbers {
                first: account.first,
                len,
                by: aside.map_or(0, |aside| aside.by),
            }),
        };
        let (mut how, changed) = self.trust.judge(&self.trust_settings, told);
        let by_count = account.rate != self.rate;
        // (Its numbers have placed nothing so far.)
        let unused = by_count || (self.trust.doubted && !self.in_time);
        self.in_time |= changed && !self.trust.doubted;
        if changed && unused && self.foreign.is_some() && self.trust.slid.is_none() {
            // Placed by the count of its samples before and after: nothing changes for it.
            self.steps = Steps::default();
        } else if changed {
            // (A step that led here is dealt with by that too.)
            self.steps = Steps::default();
            self.take_anew();
            if !self.trust.doubted {
                // (How late it came by these numbers has been seen for a while.)
                for p in alike(self.trust.slide.stretches(), account.rate) {
                    let most = latest_there(p, account.rate);
                    self.learned.note(most, p.most_at);
                }
                leave_a_hole(&mut self.writers, account.taken_at(), self.rate);
            } else if self.trust.slid.is_none() {
                self.go_on_by_count(account, len, aside, false);
            } else if let Some(seen) = self.trust.slide.seen(account.rate) {
                self.go_on_by_arrivals(account, &seen, aside);
            }
        } else if self.trust.doubted
            && self.trust.slide.ended()
            && self.foreign.as_ref().is_some_and(|f| !f.slides)
            && let Some(slid) = self.trust.slide.found(&self.trust_settings)
            && slid.per_s > self.fit_settings.most_ppm * 1e3
            && let Some(seen) = self.trust.slide.seen(account.rate)
        {
            // Not believed for being far off, and it slides as well: faster than the fit
            // of a clock that runs would follow.
            self.take_anew();
            self.go_on_by_arrivals(account, &seen, None);
        }
        if !self.in_time && !self.trust.doubted {
            if self.trust.may_begin(&self.trust_settings, missed_from_ns) {
                self.in_time = true;
                if !by_count && self.foreign.is_some() {
                    // It comes in time by its numbers now: placed by them from here on. How
                    // the blocks before lay says nothing of them, unless it is only the name
                    // of its clock that was another for a while.
                    self.steps = Steps::default();
                    self.trust.set_anew();
                    if let Some(by_ns) = self.later_by_its_numbers(account, len) {
                        self.learned.all_later_by(by_ns);
                        self.foreign = None;
                    } else {
                        self.take_anew();
                    }
                    leave_a_hole(&mut self.writers, account.taken_at(), self.rate);
                }
            } else {
                how = Some(false);
            }
        }
        let aside = self.aside.is_some();
        self.left_out += u64::from(how.is_none() || aside);
        match how {
            // Its numbers don't place its sound anyway.
            None if aside => Some(true),
            None if by_count => Some(false),
            how => how,
        }
    }

    /// How much later the block `account` of `len` samples comes by its numbers than by the
    /// line of its arrivals, in nanoseconds. Of a source whose clock had another name for so
    /// long that it was placed by that line, and has this machine's again: its sound goes on by
    /// its numbers as it had gone on by the line, and what was learned of its way is still
    /// true. `None`: it went another way, or the two have come apart meanwhile.
    fn later_by_its_numbers(&self, account: &Account, len: i64) -> Option<i64> {
        let foreign = self.foreign.as_ref().filter(|foreign| foreign.carried)?;
        let end = account.first.saturating_add(len);
        let end = end.saturating_sub(foreign.count.ahead);
        let by = foreign.fit.time_of(end as f64)? - account.earliest();
        (by.abs() <= Ns::from(SAME_TIME_NS)).then_some(by as i64)
    }

    /// A source that is no longer believed, whose numbers slid but whose sound came evenly:
    /// its time is known from that (`seen`), so none of it has to wait, and what its way here
    /// needs is known too. `aside`: its numbers, if they had been put aside.
    fn go_on_by_arrivals(&mut self, account: &Account, seen: &Seen, aside: Option<Aside>) {
        let way_ns = match aside {
            Some(aside) => self.way_of(aside),
            None => self.trust.slid.map_or(0, |slid| slid.before_ns),
        };
        let moved = |by: i64| if seen.by_count { by } else { 0 };
        let points = seen.points.iter();
        let fit = Fit::of_seen(
            account.rate,
            self.fit_settings.of_slide(),
            points.map(|p| (p.end - moved(p.moved), p.at - Ns::from(way_ns))),
        );
        let ahead = moved(self.trust.slide.moved());
        let least = if seen.by_count {
            1
        } else {
            self.least_jump(account.rate)
        };
        let count = ByCount::new(account.first, ahead, least);
        seen.teach(&mut self.learned, way_ns);
        self.place_by(account, fit, count, way_ns, true);
    }

    /// What the way here takes at least, in nanoseconds, by the numbers as they were before
    /// they jumped; 0, not known, where those were too old themselves.
    fn way_of(&self, aside: Aside) -> i64 {
        if self.may_be_right(aside.usual_ns) {
            aside.usual_ns.max(0)
        } else {
            0
        }
    }

    /// A source that is no longer believed, whose sound was placed evenly until now: by its
    /// numbers, or beside them where they are `aside`. It goes on from there. Whatever was
    /// seen that does not fit to how it comes now is left out. `by_numbers`: nothing is wrong
    /// with them, and its line lies where they are, however slow its way is just now.
    fn go_on_by_count(
        &mut self,
        account: &Account,
        len: i64,
        aside: Option<Aside>,
        by_numbers: bool,
    ) {
        if !self.wrote || (aside.is_none() && self.trust_settings.step_least_ns <= 0) {
            // (Nothing to go on from, or not known whether its numbers jumped.)
            return;
        }
        let rate = account.rate;
        // The place of a block's end by the numbers was this long before it arrived.
        let held = i64::from(account.added_ns).saturating_sub(length_ns(len, rate));
        let way_ns = aside.map_or(0, |aside| match self.way_of(aside) {
            way if way > 0 => way.saturating_add(held).max(0),
            _ => 0,
        });
        let points = alike(self.trust.slide.stretches(), rate);
        if points.is_empty() {
            return;
        }
        let way_at = |p: &Point| match by_numbers && way_ns > 0 {
            true => late_there(p, rate).max(0).saturating_add(held).max(0),
            false => way_ns,
        };
        let fit = Fit::of_seen(
            rate,
            self.fit_settings,
            (points.iter()).map(|p| (p.end - p.by, p.at - Ns::from(way_at(p)))),
        );
        for p in points {
            let due = fit.time_of((p.end - p.by) as f64).unwrap_or(p.at);
            let least = (p.at - due).clamp(0, Ns::from(i64::MAX)) as i64;
            let more = latest_there(p, rate).saturating_sub(late_there(p, rate));
            let most = least.saturating_add(more);
            self.learned.note(most, p.most_at);
        }
        let by = aside.map_or(0, |aside| aside.by);
        let least = if aside.is_some_and(|aside| aside.crept()) {
            // (It goes on with every step.)
            1
        } else {
            self.least_jump(rate)
        };
        let count = ByCount::new(account.first, by, least);
        self.place_by(account, fit, count, way_ns, false);
    }

    /// Places the source from the block `account` on by `count` and `fit`.
    fn place_by(&mut self, account: &Account, fit: Fit, count: ByCount, way_ns: i64, slides: bool) {
        let Some(taker) = self.a_taker(account.rate) else {
            return;
        };
        if let Some(at) = fit.time_of(account.first.saturating_sub(count.ahead) as f64) {
            leave_a_hole(&mut self.writers, at, self.rate);
        }
        self.foreign = Some(Foreign {
            fit,
            taker,
            waiting: None,
            count,
            moved_at: None,
            way_ns,
            slides,
            carried: false,
        });
    }

    /// What numbers the sound of a source of `rate` that is fitted to this clock.
    fn a_taker(&self, rate: u32) -> Option<Taker> {
        Taker::new(
            Edge::Foreign,
            rate,
            self.rate,
            self.writers.len(),
            self.take_settings,
        )
    }

    /// The moment on this machine's timeline of the moment `taken` on the source's, as its
    /// sound is played: the same while its numbers are taken as they are, as much beside them
    /// as its sound is while they are put aside after a jump, else where the fit of its
    /// numbers to their arrivals has it. What is stamped by the source's clock and is to be
    /// seen with its sound is placed by this. `None`: nothing has been taken.
    pub fn here(&self, taken: Ns) -> Option<Ns> {
        match &self.foreign {
            Some(foreign) => {
                let (_, rate) = self.source?;
                let place = (taken * Ns::from(rate)) as f64 / 1e9 - foreign.count.ahead as f64;
                foreign.fit.time_of(place)
            }
            None => {
                let by = self.aside.map_or(0, |aside| aside.by);
                (self.grade == Some(Grade::Measured))
                    .then(|| taken - Ns::from(length_ns(by, self.rate)))
            }
        }
    }

    /// A block has arrived at `now`, read from the clock `here` that this machine is
    /// on. Gives how late it was, in nanoseconds.
    ///
    /// The clock may be another from one block to the next, and its time then years away.
    /// The source is placed anew by it once two blocks in a row have come by it. A single one
    /// teaches nothing ([`NetIn::left_out`]): it is taken as if it had come by the clock
    /// before, when it was due.
    ///
    /// Call it where blocks come in. It takes memory when a source on another clock is
    /// first heard and while its first sound waits to be placed, so not on a sound
    /// thread.
    pub fn arrived<C: AsRef<[f32]>>(
        &mut self,
        account: &Account,
        channels: &[C],
        now: Ns,
        here: Clock,
    ) -> i64 {
        let len = channels.iter().map(|c| c.as_ref().len()).min().unwrap_or(0);
        let lay = std::mem::take(&mut self.lay_ns);
        let odd = self.odd;
        let Some((now, here)) = self.moment_of(account, len as i64, now, here) else {
            self.dropped += 1;
            return 0;
        };
        let named = (account.clock, account.rate);
        let turned = (self.here.is_some_and(|before| before != here))
            .then(|| odd.filter(|(on, _)| *on == here).map_or(now, |(_, at)| at));
        let renamed = self.source.is_some_and(|before| before != named);
        if renamed || turned.is_some() {
            if !self.goes_on(account, len as i64, now, turned) {
                if self.carried.take().is_some() && !renamed {
                    // (Its numbers were by the time of before, whatever the names say now.)
                    self.take_anew();
                    self.judge_anew();
                }
            } else {
                // The same sound under another name: nothing begins anew, and nothing that was
                // learned is forgotten.
                self.source = Some(named);
                if self.foreign.is_none() {
                    self.carried = self.carried.or(Some(now));
                }
            }
        }
        if account.clock.same_as(&here) {
            self.carried = None;
        }
        if self.here != Some(here) {
            if self.here.is_some() {
                self.learned.another_clock(now);
            }
            self.here = Some(here);
        }
        if self.source != Some(named) {
            if self.source.is_some() {
                // Numbers of another clock or rate say nothing of the ones before. (Not
                // at its first block: all there is then is what was remembered.)
                self.take_anew();
            }
            self.source = Some(named);
            self.foreign = None;
            self.trust = Trust::default();
            self.steps = Steps::default();
            (self.next, self.aside) = (None, None);
            self.creep = Creep::default();
            self.in_time = false;
            self.learn_as(account.clock, now);
        }
        let s = &self.trust_settings;
        let back_least = samples_up(s.back_least_ns.max(0), account.rate);
        self.creep.begin(now, s.step_for_ns, back_least);
        self.arrived_at = Some(now);
        let carry = Ns::from(self.trust_settings.carry_ns);
        if self
            .carried
            .is_some_and(|since| (now - since).abs() >= carry)
        {
            // They still differ: by its arrivals from here on, and from where its sound is.
            self.carried = None;
            // (Known to the full, also where it takes no time at all.)
            let level = |usual_ns: i64| Aside::level(usual_ns.max(1), now);
            let by_numbers = self.aside.is_none();
            let aside = (self.aside).or_else(|| self.quickest_ns(account.rate).map(level));
            self.go_on_by_count(account, len as i64, aside, by_numbers);
            if let Some(foreign) = &mut self.foreign {
                foreign.carried = true;
            }
        }
        let same = account.clock.same_as(&here) || self.carried.is_some();
        let believed = if same {
            let off =
                (now - account.earliest()).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
            let length = length_ns(len as i64, account.rate);
            self.limit = self.trips.limit(&self.trust_settings, length);
            if self
                .steps
                .note(account, len as i64, off, now, &self.trust_settings)
                && self.aside.is_none()
            {
                // Its clock was set. Whether it is believed goes on as it was: that
                // follows from the numbers it has now. (Where they are aside that is known.
                // Where it is placed by the count of its samples its sound went on.)
                let lately = 2 * Ns::from(self.trust_settings.step_for_ns);
                let went_on = (self.foreign.as_ref())
                    .and_then(|foreign| foreign.moved_at)
                    .is_some_and(|at| now - at <= lately);
                if !went_on {
                    self.take_anew();
                }
                self.trust.set_anew();
                self.in_time &= self.missed_from_ns().is_none();
            }
            self.look_for_a_jump(account, len as i64, off, now);
            let believed = self.believes(account, len as i64, off, now);
            if self.trust.doubted {
                // (Of another clock after all, and that is no fault of the source's.)
                self.carried = None;
            }
            match believed {
                Some(believed) => believed,
                // Numbers far from right, perhaps only for a moment: not played by
                // them, and nothing learned from them.
                None => {
                    self.dropped += 1;
                    if off > 0 && account.rate == self.rate && self.foreign.is_none() {
                        // (If they are right, the source had sent all the same.)
                        for writer in &mut self.writers {
                            writer.came_too_late(account.first, len);
                        }
                    }
                    return 0;
                }
            }
        } else {
            if self.trust.least_since.is_some() {
                // (It named this machine's clock until that became another.)
                self.judge_anew();
            }
            false
        };
        // (By itself: a ceiling or a fixed wait set lower makes no sound come later.)
        let allowed = self.own_need(now);
        self.grade = Some(if self.trust.doubted && account.clock.same_as(&here) {
            Grade::NotBelieved {
                off_ns: self.trust.off_ns,
            }
        } else if believed && account.rate == self.rate {
            Grade::Measured
        } else {
            Grade::Estimated
        });
        if believed && account.rate == self.rate {
            // (Beside its numbers while they are aside.)
            let by = self.aside.map_or(0, |aside| aside.by);
            if by > 0 && self.may_be_right(self.trust.off_ns) {
                // A little further on, too: there for whoever plays it when the numbers turn
                // out to be right, and written over by what belongs there when not.
                for (writer, channel) in self.writers.iter_mut().zip(channels) {
                    writer.write(account.first, &channel.as_ref()[..len]);
                }
            }
            let account = &Account {
                first: account.first - by,
                ..*account
            };
            for (writer, channel) in self.writers.iter_mut().zip(channels) {
                writer.write_numbered(account.first, &channel.as_ref()[..len]);
            }
            self.wrote = true;
            self.known = Delay::none().with(Part::Source, i64::from(account.added_ns));
            let late = (now - account.earliest()).clamp(0, i128::from(i64::MAX)) as i64;
            let learned = on_its_way(&self.still, late, now);
            self.learned.came_from(learned, lay, now);
            self.waits_anew += u64::from(self.learned.start_over());
            self.is_it_behind(learned, allowed, len as i64, now);
            return late;
        }
        // Numbers of another clock: fitted to this one by when they arrive.
        if self.foreign.is_none() {
            let Some(taker) = self.a_taker(account.rate) else {
                return 0;
            };
            let room = 2 * warm_up(account.rate) as usize
                + self.take_settings.most_block.clamp(16, 1 << 20);
            // (What a jump of a count made here means was found out where it was made.)
            let least = if account.clock.is_counted() {
                i64::MAX
            } else {
                self.least_jump(account.rate)
            };
            self.foreign = Some(Foreign {
                fit: Fit::new(account.rate, self.fit_settings),
                taker,
                waiting: Some(Waiting::new(self.writers.len(), room)),
                count: ByCount::new(account.first, 0, least),
                moved_at: None,
                way_ns: 0,
                slides: false,
                carried: false,
            });
        }
        let Some(Foreign {
            fit,
            taker,
            waiting,
            count,
            moved_at,
            way_ns,
            ..
        }) = &mut self.foreign
        else {
            return 0;
        };
        // (Where the sound is placed: before it arrives by what the way is known to take.)
        let placed = now - Ns::from(*way_ns);
        let late = |end: SampleNo| {
            let late = placed - fit.time_of(end as f64)?;
            Some(late.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
        };
        let numbers = Numbers {
            first: account.first,
            len: len as i64,
            by: 0,
        };
        let ahead = count.ahead;
        let telling = Telling::of(&self.trust_settings, fit.settled());
        // (Numbers counted here don't move.)
        let creep = (!account.clock.is_counted()).then_some(&mut self.creep);
        let begin = count.place(numbers, account.rate, telling, creep, late);
        if count.ahead != ahead {
            *moved_at = Some(now);
        }
        let end = begin + len as i64;
        let (turns, restarts) = (fit.turns(), fit.restarts());
        fit.note(end, placed);
        if fit.restarts() != restarts
            && let Some((from, by)) = fit.broke()
        {
            self.learned.later_since(from + Ns::from(*way_ns), by);
        }
        if fit.turns() != turns || (same && fit.restarts() != restarts) {
            // It slides no more, or otherwise than it did, or the way here takes longer, and
            // its sound has another place from here on, by milliseconds or more. What it needs
            // was learned against the old one: begun anew too, it is heard on across the
            // place.
            self.taken_anew += 1;
            self.behind = Behind::default();
            self.learned.forget();
            if let Some(seen) = self.trust.slide.seen(account.rate) {
                seen.teach(&mut self.learned, *way_ns);
            }
            taker.begin_again();
            if let Some(at) = fit.time_of(begin as f64) {
                leave_a_hole(&mut self.writers, at, self.rate);
            }
        } else if fit.restarts() != restarts
            && let Some((from, by)) = fit.broke()
            && by > 0
            && self.learned.forget_since(from + Ns::from(*way_ns))
        {
            // The time here was set ahead, or the way takes much longer for good. What came
            // since was late by the line before, and is not by this one: a wait raised for
            // it meanwhile goes back at once.
            self.taken_anew += 1;
        }
        let late = fit
            .time_of(end as f64)
            .map_or(0, |due| (now - due).clamp(0, i128::from(i64::MAX)) as i64);
        // (Later than any way takes: it was not the way. The line finds its place anew, and
        // until then nothing is to wait for it.)
        let believable = late <= self.learned.settings().most_ns;
        let learned = on_its_way(&self.still, late, now);
        if believable {
            self.learned.came_from(learned, lay, now);
            self.waits_anew += u64::from(self.learned.start_over());
        } else {
            self.left_out += 1;
        }
        // The fit's line is the earliest a block arrives: what the source and the way
        // here add is in it already. Left are the block's own length and the converter.
        self.known = Delay::none()
            .with(Part::Source, length_ns(len as i64, account.rate))
            .with(Part::Converter, taker.look_ahead_ns());
        let writers = &mut self.writers;
        let mut sink = |number: SampleNo, c: usize, samples: &[f32]| {
            if let Some(writer) = writers.get_mut(c) {
                writer.write(number, samples);
            }
        };
        if let Some(first) = waiting {
            // The first arrivals only tell the time, as a card's first calls do: one of
            // them alone may have come late. Their sound waits until the fit can place
            // it, and then goes where it belongs.
            first.keep(begin, channels, len);
            if first.frames < 2 * warm_up(account.rate) {
                return late;
            }
            let mut at = 0;
            for &(number, run) in &first.runs {
                let rows: Vec<&[f32]> = first.rows.iter().map(|r| &r[at..at + run]).collect();
                taker.take(number, &rows, fit, &mut sink);
                at += run;
            }
            *waiting = None;
        } else {
            taker.take(begin, channels, fit, &mut sink);
        }
        self.wrote = true;
        if same && believable {
            self.is_it_behind(learned, allowed, len as i64, now);
        }
        late
    }

    /// Notes for a source that names this machine's clock whether a block came after its
    /// place: `late` late, where `allowed` was waited for, in nanoseconds.
    fn is_it_behind(&mut self, late: i64, allowed: i64, len: i64, now: Ns) {
        let rate = self.source.map_or(self.rate, |(_, rate)| rate);
        self.behind.note(
            &self.trust_settings,
            late,
            allowed,
            length_ns(len, rate),
            now,
        );
    }

    /// What the network asks for at `now`, in nanoseconds, whatever is allowed for it
    /// ([`NetIn::set_wait`]): what was learned, or more while the sound keeps coming later
    /// than that. What would be waited if nothing were set.
    pub fn own_need(&mut self, now: Ns) -> i64 {
        let now = self.believable(now);
        let raised = self.behind.raised(&self.trust_settings, now);
        let most = self.learned.settings().most_ns;
        self.learned.own_need(now).max(raised.min(most))
    }

    /// What is waited for on the network's account at `now`, in nanoseconds.
    fn allowed(&mut self, now: Ns) -> i64 {
        let need = self.own_need(now);
        self.learned.settings().wait.allowed(need)
    }

    /// How the lateness of a source numbered by `clock` is learned from here on. Takes no
    /// memory: the window stays as long as it is.
    fn learn_as(&mut self, clock: Clock, now: Ns) {
        let before = self.learned.settings();
        let mut settings = if clock.is_counted() {
            self.learn_settings.of_counted()
        } else {
            self.learn_settings
        };
        // (As it is set now: [`NetIn::set_wait`].)
        settings.wait = before.wait;
        if settings != before {
            self.learned.set(settings, now);
        }
    }

    /// How long is waited for on the network's account from here on. What was learned is
    /// kept, and goes on being learned. Takes no memory.
    ///
    /// Where that is bounded, a source much of whose sound comes later than the bound by its
    /// numbers would never be heard whole: it is taken by its arrivals instead, and no longer
    /// believed ([`TrustSettings::lost_most_percent`]).
    ///
    /// Whoever plays it lets go of the delay it holds then ([`NetIn::waits_anew`]): else
    /// a shorter wait would come only once the time a delay is held for is over.
    pub fn set_wait(&mut self, wait: NetWait, now: Ns) {
        let settings = self.learned.settings();
        if settings.wait != wait {
            let now = self.believable(now);
            self.learned.set(LearnSettings { wait, ..settings }, now);
            self.waits_anew += 1;
        }
    }

    /// How long is waited for on the network's account, as it is set ([`NetIn::set_wait`]).
    pub fn wait(&self) -> NetWait {
        self.learned.settings().wait
    }

    /// How often that was changed, or the source's first moments turned out to have made it
    /// be waited for too long ([`Learned::start_over`]). The playing side lets go of the delay
    /// it holds each time ([`CardOut::let_go`], [`Held::not_needed`]), and only of that: the
    /// sound goes on, and goes to its new place at once, with one cross-fade. (Where it is
    /// played with its pictures they say when, so that both go together:
    /// [`Together::with_sound`](crate::together::Together::with_sound). The playing side only
    /// begins what it holds anew then: [`CardOut::hold_anew`].)
    pub fn waits_anew(&self) -> u64 {
        self.waits_anew
    }

    /// What the path up to the rings needs: what the source and a converter add, and
    /// what the lateness of arrivals has taught.
    pub fn needs(&mut self, now: Ns) -> Delay {
        self.known.set(Part::Network, self.allowed(now))
    }

    /// Whether any sound has gone into the rings yet: a playing end that starts before
    /// would only find it missing.
    pub fn wrote(&self) -> bool {
        self.wrote
    }

    /// From the next block on the source's channels are others: `from[c]` says which of
    /// those before is channel `c` now. That one's sound goes on in its ring as if nothing
    /// had happened. One that is new (`None`) gets a ring of its own, and what goes away is
    /// written no more; whoever still reads it finds what had arrived. All that is known of
    /// the path stays as it is: it is the same source on the same way. Takes memory.
    ///
    /// The playing end is made anew with the readers of the channels there are now, and
    /// goes on from the one before it ([`Player::go_on_from`]).
    pub fn change_channels(&mut self, from: &[Option<usize>]) {
        if from.is_empty() {
            return;
        }
        let len = self.writers.first().map_or(0, Writer::len);
        let before = std::mem::take(&mut self.writers);
        self.writers = moved(before, from, || ring(len).0);
        if let Some(foreign) = &mut self.foreign {
            foreign.taker.change_channels(from);
            if let Some(waiting) = &mut foreign.waiting {
                waiting.change_channels(from);
            }
        }
    }

    /// Another reading end for channel `c`.
    pub fn reader(&self, c: usize) -> Option<Reader> {
        self.writers.get(c).map(Writer::reader)
    }
}

/// A clock that takes another's place and shows a time further off than this, in
/// nanoseconds, counts from somewhere else. (One that is nearer goes on where the other
/// was, a block's time later.)
const ANOTHER_TIME_NS: Ns = 250_000_000;
/// Longer than any pause of a source: a clock that goes on by more has been set, in
/// nanoseconds (a day).
const LONGEST_PAUSE_NS: Ns = 86_400_000_000_000;
/// Two clocks that are no further apart than this, in nanoseconds, show the same time: a
/// source's sound goes on when one name takes the other's place.
const SAME_TIME_NS: i64 = 20_000_000;

/// A card that plays.
pub struct CardOut {
    fit: Fit,
    player: Player,
    held: Held,
    /// On the site clock at the site's rate: a frame's number is its count plus a fixed
    /// figure.
    plain: bool,
    card_rate: u32,
    rate: u32,
    clock: Option<Clock>,
    /// The card's count of the next frame.
    frames: i64,
    /// Whether the fit has let go of the card's first second.
    begun: bool,
    offset: Option<i64>,
    /// How often that figure had to be set anew.
    moves: u64,
    /// The delay of the group it plays in ([`CardOut::follow_group`]).
    group_ns: i64,
    /// The longest delay the rings hold sound for, in nanoseconds.
    most_ns: i64,
    /// How often the fit had moved its line at once, and found it too late, as last seen here.
    steps: u64,
    sooner: u64,
    /// When the last block was asked for.
    asked_at: Option<Ns>,
    stated: Delay,
}

impl CardOut {
    /// For a card of nominally `card_rate` frames a second that plays the channels
    /// behind `readers`, whose samples are numbered at `rate` a second. `edge` says
    /// whether the card itself runs on the site clock.
    ///
    /// `None` if there is no channel or the rates are too far apart to convert.
    pub fn new(
        edge: Edge,
        rate: u32,
        card_rate: u32,
        readers: Vec<Reader>,
        fit: FitSettings,
        play: PlaySettings,
        hold: HoldSettings,
    ) -> Option<Self> {
        let ring = readers.first().map_or(0, Reader::len) as i64;
        let most_ns = length_ns(ring, rate).min(hold.most_ns);
        Some(Self {
            fit: Fit::new(card_rate, fit),
            player: Player::new(edge, rate, card_rate, readers, play)?,
            held: Held::new(HoldSettings { most_ns, ..hold }),
            plain: edge == Edge::Site && rate == card_rate,
            card_rate,
            rate,
            clock: None,
            frames: 0,
            begun: false,
            offset: None,
            moves: 0,
            group_ns: 0,
            most_ns,
            steps: 0,
            sooner: 0,
            asked_at: None,
            stated: Delay::none(),
        })
    }

    /// The delay of the group it plays in, in nanoseconds, from the next block on: what the
    /// sound needs less by itself is waited on top ([`Part::Together`]). 0: it is in none.
    ///
    /// The wait is made up anew at each block, by what the card says at that block. So a
    /// card that comes to hold its sound longer is waited for less, and the whole stays the
    /// group's delay.
    ///
    /// A delay longer than the rings hold is not followed (nothing would be heard): the one
    /// before stays.
    pub fn follow_group(&mut self, delay_ns: i64) {
        if delay_ns <= self.most_ns {
            self.group_ns = delay_ns.max(0);
        }
    }

    /// Fills one block for the card: `out[c]` for channel `c`, all of one length.
    ///
    /// `now` is the time of the call, read from `clock`, and `latency_ns` how long after
    /// it the block's first frame is heard, as the card says. `needs` is what the path
    /// up to the rings needs ([`NetIn::needs`]) and the safety on top. Gives the whole
    /// delay that is wanted, part by part.
    pub fn block<O: AsMut<[f32]>>(
        &mut self,
        out: &mut [O],
        now: Ns,
        latency_ns: i64,
        clock: Clock,
        needs: Delay,
    ) -> Delay {
        if self.clock != Some(clock) {
            let far = |at: Ns| (now - at).abs() > ANOTHER_TIME_NS;
            if self.clock.is_some() && self.asked_at.is_some_and(far) {
                // Time goes on somewhere else: no delay found by the other clock holds, and
                // the sound that was played is not in the rings there.
                self.begin_anew();
            }
            self.clock = Some(clock);
            self.fit.reset();
            self.offset = None;
        }
        self.asked_at = Some(now);
        let len = out.iter_mut().map(|o| o.as_mut().len()).min().unwrap_or(0);
        let latency = latency_ns.max(0);
        if !self.begun && self.frames >= i64::from(self.card_rate) {
            // A card's first second is not like the rest (its buffer fills, its calls
            // come in a rush): the fit lets go of it, and so does the delay in force.
            self.begun = true;
            self.fit.forget();
            self.held.let_go();
        }
        let settling = self.fit.settling();
        self.fit.note(self.frames, now + i128::from(latency));
        let steps = self.fit.steps();
        if std::mem::replace(&mut self.steps, steps) != steps {
            // The card's frames are heard at another time than was thought, all at once: the
            // sound is that much further from its delay, and goes back to it at once too.
            // Moved to slowly, the next loss would come on top.
            self.player.at_once();
        }
        let sooner = self.fit.sooner();
        if std::mem::replace(&mut self.sooner, sooner) != sooner {
            // The clock was set back, and until this was found the card seemed to hold its
            // sound for longer than it does: what was wanted for that is not held.
            self.held.begin_anew();
        }
        let time = self.fit.time_of(self.frames as f64).unwrap_or(now);
        // How long the card holds the block before it is heard, by the fit: what the
        // card says at one call can be stale.
        let latency = (time - now).clamp(0, i128::from(latency) + 1_000_000_000) as i64;
        if self.frames < warm_up(self.card_rate) {
            // The first calls only tell the time (see the taking end): silence.
            for o in out.iter_mut() {
                o.as_mut().fill(0.0);
            }
            self.frames += len as i64;
            return self.stated;
        }
        let mut heard = Position::at_time(time, self.rate);
        if self.plain {
            // The card's frames are the site's samples: the nearest number, and from
            // then on the same distance, unless the card loses frames.
            let nearest =
                Position::at_time(time + i128::from(length_ns(1, self.rate) / 2), self.rate)
                    .whole();
            let wanted = nearest - self.frames;
            let offset = match self.offset {
                Some(offset) if (offset - wanted).abs() <= 2 => offset,
                before => {
                    // (Set right once its calls have settled, it is the same loss.)
                    self.moves += u64::from(before.is_some() && !settling);
                    wanted
                }
            };
            self.offset = Some(offset);
            heard = Position::new(self.frames + offset, 0.0);
        }
        // The samples of a block must all be there when it is asked for, and the card
        // holds it for a while before it is heard.
        self.stated = needs
            .with(Part::Converter, self.player.look_ahead_ns())
            .with(Part::Block, length_ns(len as i64, self.card_rate))
            .with(Part::Output, latency);
        let waits = self.group_ns - self.stated.total_ns();
        self.stated = self.stated.with(Part::Together, waits.max(0));
        if self.player.paused() {
            // (Nothing is heard: what was held is let go of.)
            self.held.begin_anew();
        }
        let delay = self.held.follow(self.stated.total_ns(), now);
        if self.held.leaves(self.player.delay_ns(), delay, now) {
            self.player.at_once();
        }
        self.player.set_drift(self.fit.ppm());
        self.player.play(heard, delay, out);
        self.frames += len as i64;
        self.stated
    }

    /// The card said it lost frames (it was not served in time): its count stands behind the
    /// time by what was lost, and what its calls told before no longer holds. Its frames are
    /// set against the timeline anew at the next block, and the sound goes to the delay
    /// wanted there with one cross-fade: what was due meanwhile is not played later. Where
    /// the card said wrong at first how long it holds its sound, that is put right once more
    /// when its calls have settled ([`FitSettings::settle_ns`]).
    pub fn card_fault(&mut self) {
        self.fit.lost_frames();
    }

    /// Begins anew, as an end newly made does, and takes no memory for it: the card's
    /// next calls only tell the time, and then it plays what is due at that moment. For a
    /// card whose calls stood still, and for an end that is taken into use again after
    /// another played in its place.
    pub fn begin_anew(&mut self) {
        self.clock = None;
        self.frames = 0;
        self.begun = false;
        self.moves = 0;
        self.stated = Delay::none();
        self.delay_anew();
    }

    /// Goes on where `old` is, from the next block on: the same card and the same source,
    /// whose channels have changed ([`NetIn::change_channels`]). What is known of the card's
    /// clock and the delay in force are the old one's, and a channel both have is played to
    /// the sample as the old one would have ([`Player::go_on_from`]). `old` stays as it is.
    ///
    /// `false`, and nothing has changed: the two were not made for the same rates with the
    /// same settings. Takes no memory.
    pub fn go_on_from(&mut self, old: &CardOut) -> bool {
        if !self.player.go_on_from(&old.player) {
            return false;
        }
        self.fit.go_on_from(&old.fit);
        self.held = old.held.clone();
        (self.clock, self.frames, self.begun) = (old.clock, old.frames, old.begun);
        (self.offset, self.moves) = (old.offset, old.moves);
        self.stated = old.stated;
        (self.steps, self.sooner) = (old.steps, old.sooner);
        self.asked_at = old.asked_at;
        true
    }

    /// Begins the delay anew: the next block is played at what is wanted then, not at
    /// what was held before. For when the source is taken anew ([`NetIn::taken_anew`]).
    pub fn delay_anew(&mut self) {
        self.held.begin_anew();
        self.player.begin_anew();
    }

    /// Goes to the delay wanted at the next block at once, also where that is a shorter one,
    /// with one cross-fade: the source is the same, and its sound goes on. For when what it
    /// waited for has gone there at once (`crate::together`).
    pub fn delay_at_once(&mut self) {
        self.held.begin_anew();
        self.player.at_once();
    }

    /// Lets go of a delay that turned out not to be needed, or that is no longer to be waited
    /// ([`NetIn::waits_anew`]): the sound goes on, and goes to what is wanted at the next block
    /// at once, with one cross-fade; so soon after the last time that it has to wait, a little
    /// later ([`Held::leaves`]).
    pub fn let_go(&mut self) {
        self.held.not_needed();
    }

    /// The same where others are heard or seen with it: only what is held is let go of. When
    /// the sound goes there at once they say ([`CardOut::delay_at_once`]).
    pub fn hold_anew(&mut self) {
        self.held.begin_anew();
    }

    /// How often a card on the timeline's own clock had its frames set against the
    /// timeline anew: frames it lost, or a card that is not on that clock after all.
    pub fn moves(&self) -> u64 {
        self.moves
    }

    /// The delay that was played at the start of the last block, in nanoseconds.
    pub fn delay_ns(&self) -> i64 {
        self.player.delay_ns()
    }

    /// The whole delay wanted at the last block, part by part.
    pub fn stated(&self) -> Delay {
        self.stated
    }

    /// The playing end itself, for its counts.
    pub fn player(&self) -> &Player {
        &self.player
    }

    /// How much slower than its nominal rate the card runs, in parts in a million.
    pub fn drift_ppm(&self) -> f64 {
        self.fit.ppm()
    }

    /// How often the card's clock had to be fitted again.
    pub fn restarts(&self) -> u64 {
        self.fit.restarts()
    }

    /// How often more was stated for the card than it takes, until its clock was fitted again
    /// ([`Fit::sooner`]). The delay held here is let go of by itself then; whoever holds what
    /// was stated elsewhere (a group's delay) lets go of it too.
    pub fn overstated(&self) -> u64 {
        self.fit.sooner()
    }
}
