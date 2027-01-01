//! One delay for a source's picture and sound, on the presentation group
//! ([`crate::group`]): for whoever receives a source and shows and plays it.
//!
//! The sound says what it needs, as the engine adds it up ([`SoundEnd`]): the source's
//! block, what the network's lateness has taught, the converter, the card. The pictures say what they
//! need: how late they come and are ready to draw, learned by the same rule (one late
//! second raises nothing, two do), the wait for a refresh, the time to draw, the screen's
//! own delay where it is set. The group's delay is the larger, and a picture is shown, and
//! a sample heard, that long after the moment it is stamped with.
//!
//! The sound moves to another delay slowly where it can, so that nobody hears it. While it
//! is on its way the pictures follow the delay it is really played at, not the one it is
//! going to: the two are together at every moment.
//!
//! A delay that lies far above what is needed ([`Settings::far_off_ns`]) for some seconds is
//! not held for what may come back, nor made up slowly: it was raised by something that is
//! over (a source's clock that was set, a card that stood still once). Pictures and sound go
//! to what is needed at once then, the sound with one cross-fade. Each time that is done the
//! next one waits twice as long, so a need that does come back is held after all.
//!
//! So do they, without that wait and however little it is, where it is known that a delay was
//! not needed: a source's first moments were not like the rest, a card's clock was set back,
//! another wait for the network was set ([`SoundEnd::waits_anew`], [`Learned::start_over`]).
//! That is done no more than once in a few seconds ([`Settings::let_go_rest_ns`]).
//!
//! A picture is always shown. The room for pictures that wait is limited, in time and in
//! memory: one whose moment lies further ahead than there is room for is shown as late as
//! the room allows, before its moment, and counted.
//!
//! Pictures and sound of a source are placed by one judgement: while its sound is not
//! played by its numbers (a wrong clock), its pictures are placed beside that sound and not
//! by their stamps. Pictures without sound are held to the same limits.
//!
//! In a wall of screens the pictures' delay is the wall's, made by all its screens
//! (`sync/1`), and never moved here. The sound takes part: it waits for the wall's
//! moments, and where the settings say so the wall is asked to wait for it. The wall's
//! pictures go to another delay at once, and do not follow the sound. So what is slowly made
//! up elsewhere is here gone to at once, with one cross-fade, where the sound would be left
//! behind by more than [`Settings::wall_off_ns`]: a wall's delay that fell (from the one it
//! begins with to the one it needs, or by a second once a source's clock was put right), what
//! only the card's first second asked for, and a place the card's clock was found to be off by.
//!
//! How far the sound is from the pictures is kept account of ([`Together::apart`]): whatever
//! pulls them apart, it is to be seen.
//!
//! Nothing here reads a clock: the time comes in as an argument.
//!
//! [`Stamps`] gives what a source stamps by its own clock its place on this machine's
//! timeline. (Sound that comes without numbers is counted: [`crate::counted`].)

use crate::dead::DeadMoments;
use crate::delay::{Delay, HoldSettings, LearnSettings, Learned, NetWait, Part, Rest};
use crate::ends::Judge;
use crate::fit::{Fit, FitSettings};
use crate::group::{Group, Kind, MemberId};
use crate::still::Still;
use crate::time::Ns;
use std::collections::VecDeque;
use std::sync::Arc;

/// Where a source's sound goes in to be played: what the pictures shown with it have to
/// know of it, and where it is told the delay of both.
pub trait SoundEnd {
    /// How the source's numbers are taken: `true` as they are, `false` by when its sound
    /// arrives; and how often that has changed, or the source was taken anew. `None`
    /// before the first block.
    fn how_taken(&self) -> Option<(bool, u64)>;
    /// How often the sound let go of what it was waited for on the network's account, though
    /// it is taken as before ([`NetIn::waits_anew`](crate::ends::NetIn::waits_anew)), or on its
    /// card's ([`CardOut::overstated`](crate::ends::CardOut::overstated)).
    fn waits_anew(&self) -> u64;
    /// What the sound needs by itself, without the wait for its group: the most since this
    /// was last asked. `None` until some has played, also after the source was taken anew.
    fn need(&mut self) -> Option<Delay>;
    /// Whether the output's first second is over: what the sound needed before says little
    /// of what comes.
    fn settled(&self) -> bool;
    /// The delay that is really played, in nanoseconds. `None` while nothing is.
    fn played_ns(&self) -> Option<i64>;
    /// The group's delay: the sound is heard no sooner than that after it was taken.
    fn follow_group(&self, delay_ns: i64);
    /// The group's delay last told begins anew: the sound goes to it at once, with one
    /// cross-fade, instead of slowly from the delay it was played at.
    fn group_anew(&self);
    /// The sound is heard much later than what it belongs to: only the blocks that came from
    /// `from` on are to say how long the network is waited for, where less would do for them
    /// ([`NetIn::only_since`](crate::ends::NetIn::only_since)). [`SoundEnd::waits_anew`] tells
    /// if it does. Without this, all of them go on saying it.
    fn only_since(&mut self, from: Ns) {
        let _ = from;
    }
}

/// How picture and sound are kept together. Times in nanoseconds.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// The screen's refreshes are this far apart.
    pub refresh_ns: i64,
    /// A picture is handed over at least this long before its refresh, to be drawn.
    pub draw_ns: i64,
    /// How long the screen itself takes to show a picture it was given.
    pub screen_ns: i64,
    /// The lateness of a source's pictures counts from this long after its first one: the
    /// first ones are late by the connection's start.
    pub settle_ns: i64,
    /// Without a picture for this long, the sound no longer waits for pictures.
    pub gone_ns: i64,
    /// Sound played this much sooner than the group's delay is still on its slow way
    /// there. Sound further off is about to go there at once: the pictures don't follow it.
    pub near_ns: i64,
    /// A moment further ahead than this is a clock's step, not a wait; and sound said to be
    /// played later than this is counted by another clock, not late: the pictures don't
    /// follow it.
    pub most_ahead_ns: i64,
    /// The longest a picture waits for its moment, and the most memory the waiting ones
    /// take, in bytes. With a longer wait asked for they are shown early, each as late as
    /// there is room for.
    pub most_wait_ns: i64,
    pub most_bytes: usize,
    /// A source that is taken another way: what its sound needs counts again this long
    /// after, and not before the card has played it for its first second.
    pub anew_ns: i64,
    /// How the pictures' lateness is learned. What it says of the wait for the network
    /// ([`LearnSettings::wait`]) is for how late they come, not for how long they then take
    /// to be decoded.
    pub learn: LearnSettings,
    /// How the group's delay follows what is needed.
    pub hold: HoldSettings,
    /// In a wall of screens: sound left later than it need be by more than this (the wall's
    /// delay fell, the card's first second is over, or it is not played at the delay it was
    /// told) goes back at once. What is less is gone back slowly.
    pub wall_off_ns: i64,
    /// In a wall of screens, whose pictures don't wait for the sound: sound that needs so much
    /// longer than they are shown after that it is this far behind them, for so long without a
    /// break, is asked whether it needed that in all that time, too. Where it did not, it goes
    /// back at once, and what it needed before is forgotten. After it that is asked again no
    /// sooner than this, and twice as long after each further time, up to
    /// [`HoldSettings::most_hold_ns`].
    pub wall_apart_ns: i64,
    pub wall_apart_for_ns: i64,
    pub wall_apart_rest_ns: i64,
    /// Not in a wall: a delay longer than what is needed by more than this, for so long
    /// without a break, is let go of at once, by pictures and sound. What is less is held for
    /// a while and then gone back slowly ([`Settings::hold`]). After it the next one comes no
    /// sooner than [`HoldSettings::hold_ns`], and twice as long after each further one.
    pub far_off_ns: i64,
    pub far_for_ns: i64,
    /// A delay that turned out not to be needed is let go of at once, where the sound is
    /// played later than it need be by more than [`Settings::near_ns`]. After it the next
    /// time comes no sooner than this, and twice as long after each further one, up to
    /// [`HoldSettings::most_hold_ns`]; meanwhile the sound goes there slowly.
    pub let_go_rest_ns: i64,
    /// Sound further than this from its pictures, for so long without a break, is told as
    /// apart from them ([`Together::apart`]).
    pub apart_ns: i64,
    pub apart_for_ns: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            refresh_ns: 16_666_667,
            draw_ns: 5_000_000,
            screen_ns: 0,
            settle_ns: 1_000_000_000,
            gone_ns: 2_000_000_000,
            near_ns: 2_500_000,
            most_ahead_ns: 10_000_000_000,
            most_wait_ns: 2_000_000_000,
            most_bytes: 512_000_000,
            anew_ns: 200_000_000,
            learn: LearnSettings::default(),
            hold: HoldSettings::default(),
            wall_off_ns: 5_000_000,
            wall_apart_ns: 40_000_000,
            wall_apart_for_ns: 10_000_000_000,
            wall_apart_rest_ns: 60_000_000_000,
            far_off_ns: 100_000_000,
            far_for_ns: 3_000_000_000,
            let_go_rest_ns: 3_000_000_000,
            apart_ns: 80_000_000,
            apart_for_ns: 5_000_000_000,
        }
    }
}

/// The stretch over which the soonest a picture was ready is kept, in nanoseconds (told
/// for one to two of them).
const SOONEST_OVER: Ns = 5_000_000_000;
/// So many pictures fewer wait than there is memory for: one comes before the oldest goes.
const SPARE: usize = 2;

/// A picture that waits.
struct Waiting<T> {
    /// The moment it is stamped with, when it came, and the memory it takes.
    stamp: Ns,
    came: Ns,
    bytes: usize,
    picture: T,
}

/// How long pictures wait for their moment, for the state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Waits {
    /// How long the soonest of them is to wait, and how long it can.
    pub asked_ns: i64,
    pub possible_ns: i64,
    /// Pictures shown before their moment, for want of room.
    pub early: u64,
    /// The network's dead moments ([`LearnSettings::dead_ns`]), as the pictures came.
    pub dead: DeadMoments,
}

/// How far a source's sound is from its pictures, for the state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Apart {
    /// How long after its pictures the sound is heard; below 0: before them.
    pub off_ns: i64,
    /// Whether that has been too far for too long ([`Settings::apart_ns`]).
    pub too_far: bool,
}

/// A source's pictures (`T`) and sound, seen and heard together.
pub struct Together<T> {
    settings: Settings,
    /// When the thread that takes the pictures stood still ([`Together::excused_by`]).
    still: Option<Arc<Still>>,
    group: Group,
    pictures: Option<MemberId>,
    sound: Option<MemberId>,
    /// How late pictures came, and how late they were ready to draw.
    came: Learned,
    ready: Learned,
    first: Option<Ns>,
    last: Option<Ns>,
    /// The delay the sound is really played at.
    played: Option<i64>,
    settled: bool,
    /// When the card's first second was over, until a wall's sound has let go of it.
    first_over: Option<Ns>,
    /// Since when a wall's sound is played later than it was told to.
    behind_since: Option<Ns>,
    /// Since when it is far behind the wall's pictures ([`Settings::wall_apart_ns`]), and when
    /// it was last asked for that.
    wall_apart_since: Option<Ns>,
    wall_apart_rest: Rest,
    /// Since when the delay has been far above what is needed, and when it was last let go of
    /// for that.
    far_since: Option<Ns>,
    far_rest: Rest,
    /// The delay of the wall of screens this one is part of.
    wall: Option<i64>,
    /// The longest the wall's delay was since the sound was last where it is wanted.
    wall_most: i64,
    /// How far the sound was from its pictures at its last block, and since when that has
    /// been too far.
    off: Option<Apart>,
    apart_since: Option<Ns>,
    /// Pictures waiting, by the moment they are stamped with, and the memory they take.
    waiting: VecDeque<Waiting<T>>,
    bytes: usize,
    /// How long after its stamp the soonest picture was ready, in this stretch of
    /// [`SOONEST_OVER`] and in the one before, and when this one began.
    soonest: [Option<Ns>; 2],
    soonest_since: Ns,
    /// The moment the last picture was given for.
    handed: Option<Ns>,
    /// Pictures shown before their moment, for want of room.
    early: u64,
    /// [`SoundEnd::how_taken`]'s count as last seen, and when it last changed, until the
    /// sound's need counts again.
    taken_anew: Option<u64>,
    anew: Option<Ns>,
    /// [`SoundEnd::waits_anew`]'s count as last seen.
    waits_anew: Option<u64>,
    /// What it was waited for turned out not to be needed, by the sound or by its pictures
    /// ([`Learned::start_over`]): the sound is still to go to its new delay at once. And when
    /// it last did.
    let_go: bool,
    let_go_rest: Rest,
}

impl<T> Together<T> {
    /// Nothing yet.
    pub fn new(settings: Settings) -> Self {
        Together {
            settings,
            still: None,
            group: Group::new(settings.hold),
            pictures: None,
            sound: None,
            came: Learned::new(settings.learn),
            ready: Learned::new(LearnSettings {
                wait: NetWait::Auto,
                ..settings.learn
            }),
            first: None,
            last: None,
            played: None,
            settled: false,
            first_over: None,
            behind_since: None,
            wall_apart_since: None,
            wall_apart_rest: Rest::new(settings.wall_apart_rest_ns),
            far_since: None,
            far_rest: Rest::new(settings.hold.hold_ns),
            wall: None,
            wall_most: 0,
            off: None,
            apart_since: None,
            waiting: VecDeque::new(),
            bytes: 0,
            soonest: [None; 2],
            soonest_since: 0,
            handed: None,
            early: 0,
            taken_anew: None,
            anew: None,
            waits_anew: None,
            let_go: false,
            let_go_rest: Rest::new(settings.let_go_rest_ns),
        }
    }

    /// `still` is told of each turn of the thread that takes the pictures and hands them on,
    /// and of how long it means to sleep: what a picture is late by because that stood still
    /// (the program was stopped, the machine was busy) is not learned. No wait helps against
    /// it: nothing was shown meanwhile.
    pub fn excused_by(&mut self, still: Arc<Still>) {
        self.still = Some(still);
    }

    /// The clock the time is read from is another one, or the source's was set: nothing
    /// timed by the old one means anything. The pictures waiting are due now.
    pub fn begin_again(&mut self) {
        let settings = self.settings;
        let old = std::mem::replace(self, Together::new(settings));
        self.still = old.still;
        (self.bytes, self.early) = (old.bytes, old.early);
        // (Forgotten, and not made anew: the program doesn't start with it once more,
        // [`LearnSettings::trial_s`].)
        (self.came, self.ready) = (old.came, old.ready);
        self.came.forget();
        self.ready.forget();
        self.waiting = old.waiting;
        for w in &mut self.waiting {
            // (Before every moment there is.)
            w.stamp = Ns::from(i64::MIN);
        }
    }

    /// The pictures are placed another way from the next one on, which came at `came` and
    /// lies at `at`: how late they were by the old one says nothing, and the delay it asked
    /// for is let go of. Those that wait are moved along, so that they go before it as they
    /// came.
    pub fn placed_anew(&mut self, at: Ns, came: Ns) {
        self.take_anew();
        if let Some(last) = self.waiting.back() {
            let by = at - (came - last.came) - last.stamp;
            for w in &mut self.waiting {
                w.stamp += by;
            }
        }
    }

    /// The source's clock was set, or found to be another, as its sound tells
    /// ([`Stamps::sound`]): pictures that came before were placed by the old one, and seemed
    /// late or early by all of the difference. What they seemed to need is let go of before
    /// the sound is told of it. (A wall's pictures are not placed here.)
    pub fn source_was_set(&mut self) {
        if self.wall.is_none() {
            self.take_anew();
        }
    }

    /// What was learned of the pictures is forgotten, and the delay in force with it.
    fn take_anew(&mut self) {
        self.came.forget();
        self.ready.forget();
        self.first = None;
        self.soonest = [None; 2];
        if self.wall.is_none()
            && let Some(id) = self.pictures.take()
        {
            self.group.leave(id);
        }
        self.group.begin_anew();
    }

    /// A picture stamped `stamp` came at `came` and was ready to draw at `ready`, all on
    /// this machine's timeline. It takes `bytes` of memory while it waits here for its
    /// moment ([`Together::due`]).
    pub fn picture(&mut self, stamp: Ns, came: Ns, ready: Ns, picture: T, bytes: usize) {
        self.seen(stamp, came, ready);
        let k = self.waiting.partition_point(|w| w.stamp <= stamp);
        self.waiting.insert(
            k,
            Waiting {
                stamp,
                came,
                bytes,
                picture,
            },
        );
        self.bytes = self.bytes.saturating_add(bytes);
    }

    /// The same for a picture that waits for its moment elsewhere (in a decoder that shows
    /// it at a time it is given): only what it says of the pictures' need is taken.
    pub fn seen(&mut self, stamp: Ns, came: Ns, ready: Ns) {
        self.seen_held(stamp, came, ready, 0);
    }

    /// The same for one that was kept from being decoded for `held_ns` after it came, because
    /// its time hadn't come: `ready` is when it would have been without that.
    pub fn seen_held(&mut self, stamp: Ns, came: Ns, ready: Ns, held_ns: i64) {
        let still = |from: Ns, to: Ns| match &self.still {
            Some(still) if to > from => still.within(from, to),
            _ => 0,
        };
        // (Without the time in which this program stood still, until then.)
        let late = |at: Ns, stood: i64| {
            let late = (at - stamp).clamp(0, Ns::from(i64::MAX)) as i64;
            (late - stood).max(0)
        };
        let held = Ns::from(held_ns.max(0));
        // (A first one still to come: the clock was set back since.)
        let first = self.first.filter(|first| *first <= ready).unwrap_or(came);
        self.first = Some(first);
        self.last = Some(ready);
        // (What it stood still while the picture was kept made it no later.)
        let kept = still(stamp.max(came), came + held);
        let is_ready = late(ready, still(stamp, ready + held) - kept);
        let came_late = late(came, still(stamp, came));
        // (What a network that was dead for a moment held up teaches nothing, nor what
        // waited to be decoded behind it.)
        let dead = self.came.of_a_dead_moment(came_late, came);
        let behind = self.ready.of_a_dead_moment(is_ready, ready) && self.came.empties(ready);
        if ready - first >= Ns::from(self.settings.settle_ns) {
            if !dead {
                self.came.note(came_late, ready);
            }
            if !dead && !behind {
                self.ready.note(is_ready, ready);
            }
        }
        let over = [self.came.start_over(), self.ready.start_over()];
        if over.contains(&true) && self.wall.is_none() {
            self.group.begin_anew();
            self.let_go = true;
        }
        let need = self.need_at(ready);
        self.pictures_need(need);
        self.group.follow(ready);
        self.soonest_since = self.soonest_since.min(ready);
        if self.soonest == [None; 2] || ready - self.soonest_since >= SOONEST_OVER {
            self.soonest = [None, self.soonest[0]];
            self.soonest_since = ready;
        }
        let after = ready - stamp;
        self.soonest[0] = Some(self.soonest[0].map_or(after, |s| s.min(after)));
    }

    /// What the pictures need at `now`, by how late they came and were ready.
    fn need_at(&mut self, now: Ns) -> Delay {
        // (What is done to them here takes as long whatever is allowed for the network.)
        let decoding = self.ready.need(now) - self.came.own_need(now);
        Delay::none()
            .with(Part::Network, self.came.need(now))
            // Decoding, and what else is done to it before it can be drawn.
            .with(Part::Processing, decoding)
            // Shown at the refresh nearest its moment: up to half a refresh before it.
            .with(
                Part::Output,
                self.settings.refresh_ns / 2 + self.settings.draw_ns + self.settings.screen_ns,
            )
    }

    /// How long pictures can wait: as set, or as long as there is memory for them.
    fn room_ns(&self) -> i64 {
        let most = self.settings.most_wait_ns.max(0);
        let n = self.waiting.len();
        let (Some(first), Some(last)) = (self.waiting.front(), self.waiting.back()) else {
            return most;
        };
        if n < 3 || self.bytes == 0 {
            return most;
        }
        let apart = (last.stamp - first.stamp) / (n as Ns - 1);
        let each = (self.bytes / n).max(1);
        let fit = (self.settings.most_bytes / each)
            .saturating_sub(SPARE)
            .max(1);
        (apart * fit as Ns).clamp(0, Ns::from(most)) as i64
    }

    /// The soonest a picture was ready, after its stamp.
    fn soonest(&self) -> Option<Ns> {
        self.soonest.iter().flatten().min().copied()
    }

    /// How long pictures wait, and how many were shown before their moment. `None` before
    /// the first.
    pub fn waits(&self) -> Option<Waits> {
        let delay = Ns::from(self.show_ns());
        let asked = (delay - self.soonest()?).clamp(0, Ns::from(i64::MAX));
        Some(Waits {
            asked_ns: asked as i64,
            possible_ns: self.room_ns(),
            early: self.early,
            dead: self.came.dead_moments(),
        })
    }

    fn pictures_need(&mut self, need: Delay) {
        let id = match self.pictures {
            Some(id) => id,
            None => self.group.join("pictures", Kind::Pictures),
        };
        self.pictures = Some(id);
        self.group.need(id, need);
    }

    /// How long is waited for the network from here on, for the pictures: the same as is
    /// set for the sound ([`crate::ends::NetIn::set_wait`]), said for both before the next
    /// block of it goes in. A picture that comes later is shown when it is ready. The delay
    /// in force begins anew: at first with the pictures' need alone, until the card has
    /// played by the new wait.
    pub fn set_wait(&mut self, wait: NetWait, now: Ns) {
        if self.settings.learn.wait == wait {
            return;
        }
        self.settings.learn.wait = wait;
        self.came.set(self.settings.learn, now);
        self.sound_anew(now);
        if self.wall.is_none() && self.pictures.is_some() {
            let need = self.need_at(now);
            self.pictures_need(need);
        }
        self.group.begin_anew();
    }

    /// What the sound needed counts no more, until the card has played by what it needs now.
    fn sound_anew(&mut self, now: Ns) {
        if let Some(id) = self.sound.take() {
            self.group.leave(id);
            self.anew = Some(now);
        }
    }

    /// The wall of screens this one is part of shows its pictures `delay_ns` after their
    /// stamps.
    pub fn wall(&mut self, delay_ns: i64) {
        // (Measured with a few microseconds of noise where the source is on another clock.)
        let slack = self.settings.hold.slack_ns.max(0);
        if self.wall.is_none_or(|w| (w - delay_ns).abs() > slack) {
            self.wall = Some(delay_ns);
        }
        let delay = self.wall.unwrap_or(delay_ns);
        self.wall_most = self.wall_most.max(delay);
        self.pictures_need(Delay::none().with(Part::Together, delay));
    }

    /// The time is `now`, by the same clock as ever, which may have been set back: what began
    /// at a moment still to come began now. Left as it was, what lasts for some seconds from
    /// there on would last until the clock is past that moment again.
    fn not_before(&mut self, now: Ns) {
        for began in [
            &mut self.last,
            &mut self.first_over,
            &mut self.behind_since,
            &mut self.wall_apart_since,
            &mut self.wall_apart_rest.last,
            &mut self.far_since,
            &mut self.far_rest.last,
            &mut self.let_go_rest.last,
            &mut self.apart_since,
            &mut self.anew,
        ] {
            *began = began.map(|t| t.min(now));
        }
    }

    /// The sound's part, at each of its blocks: what it needs by itself joins the group,
    /// and it is told the group's delay. `end`: where its blocks go in.
    pub fn with_sound(&mut self, end: &mut impl SoundEnd, now: Ns) {
        self.not_before(now);
        if let Some((_, count)) = end.how_taken()
            && let Some(was) = self.taken_anew.replace(count)
            && was != count
        {
            // Its sound begins anew: what either needed before belongs to the old way.
            self.take_anew();
            if let Some(id) = self.sound.take() {
                self.group.leave(id);
            }
            self.anew = Some(now);
            self.let_go = false;
        }
        let waits = end.waits_anew();
        if self
            .waits_anew
            .replace(waits)
            .is_some_and(|was| was != waits)
        {
            // It is taken as before and waited for less: the delay goes there at once, and
            // the pictures with it.
            self.sound_anew(now);
            self.group.begin_anew();
            self.let_go = true;
        }
        let need = end.need();
        let least = Ns::from(self.settings.anew_ns);
        // (Until the card has played its new first second it tells of the old one.)
        let old = self.anew.is_some_and(|t| now - t < least || !end.settled());
        if !old {
            self.anew = None;
        }
        if let Some(need) = need.filter(|_| !old) {
            let id = match self.sound {
                Some(id) => id,
                None => self.group.join("sound", Kind::Sound),
            };
            self.sound = Some(id);
            self.group.need(id, need);
        }
        let settled = end.settled();
        if settled && !self.settled {
            // The card's first second is over, and what it needed then with it.
            self.group.let_go();
            self.first_over = Some(now);
        }
        self.settled = settled;
        self.played = end.played_ns();
        let mut delay = self.follow(now);
        let most = self.settings.most_ahead_ns;
        let held = self.played.filter(|played| *played <= most);
        let far = self.is_far_above(held.map_or(delay, |played| played.max(delay)), now);
        let fell = far || self.wall_fell(delay, now);
        let fell = self.lets_go(delay, fell, now) || fell;
        if fell {
            self.group.begin_anew();
            delay = self.follow(now);
        }
        end.follow_group(delay);
        if self.wall_behind(delay, fell, now) || fell {
            // (After the delay: whoever sees the one finds the other.)
            end.group_anew();
        }
        self.look_apart(now);
        if let Some(from) = self.far_behind_the_wall(now) {
            end.only_since(from);
        }
    }

    /// Since when the sound has been far behind the pictures of its wall, once that has lasted
    /// ([`Settings::wall_apart_ns`]).
    fn far_behind_the_wall(&mut self, now: Ns) -> Option<Ns> {
        let most = self.settings.wall_apart_ns.max(0);
        let far = self.wall.is_some() && self.off.is_some_and(|off| off.off_ns > most);
        if !far {
            self.wall_apart_since = None;
            return None;
        }
        let since = *self.wall_apart_since.get_or_insert(now);
        let long = now - since >= Ns::from(self.settings.wall_apart_for_ns);
        if !long || !self.wall_apart_rest.is_over(now) {
            return None;
        }
        self.wall_apart_since = None;
        (self.wall_apart_rest).begin(now, self.settings.hold.most_hold_ns);
        Some(now - Ns::from(self.settings.wall_apart_for_ns))
    }

    /// Whether a delay of `held`, off a wall, has been far above what is needed for long
    /// enough to be let go of at once ([`Settings::far_off_ns`]).
    fn is_far_above(&mut self, held: i64, now: Ns) -> bool {
        let off = self.settings.far_off_ns.max(0);
        // (While the sound's need isn't known, what is needed isn't either.)
        let known = self.wall.is_none() && self.anew.is_none();
        let wanted = self.group.wanted().filter(|_| known);
        if wanted.is_none_or(|(_, need)| held.saturating_sub(need.total_ns()) <= off) {
            self.far_since = None;
            return false;
        }
        let since = *self.far_since.get_or_insert(now);
        if now - since < Ns::from(self.settings.far_for_ns) || !self.far_rest.is_over(now) {
            return false;
        }
        self.far_rest.begin(now, self.settings.hold.most_hold_ns);
        self.far_since = None;
        true
    }

    /// Whether the sound is to go to the `delay` in force at once, because a longer one turned
    /// out not to be needed. `fell`: it goes there at once as it is. (What the sound needs by
    /// itself beyond that delay is kept by whoever plays it.)
    fn lets_go(&mut self, delay: i64, fell: bool, now: Ns) -> bool {
        if fell {
            self.let_go = false;
        }
        let Some(played) = self.played.filter(|_| self.let_go) else {
            return false;
        };
        if played.saturating_sub(delay) <= self.settings.near_ns.max(0) {
            // (Not over while the sound's own need isn't known yet, or while its pictures
            // still ask for as much: they let go of it at about the same time.)
            self.let_go = self.anew.is_some();
            return false;
        }
        if !self.let_go_rest.is_over(now) {
            return false;
        }
        self.let_go_rest.begin(now, self.settings.hold.most_hold_ns);
        self.let_go = false;
        true
    }

    /// Whether the sound, held at `delay`, is left too late by a wall whose delay fell (its
    /// pictures have gone back at once), or by what only the card's first second asked for.
    fn wall_fell(&mut self, delay: i64, now: Ns) -> bool {
        let Some(wall) = self.wall else { return false };
        let late = delay - self.group.wanted().map_or(0, |w| w.1.total_ns());
        let off = self.settings.wall_off_ns.max(0);
        // (A little later: what the sound said it needs is then of after that second.)
        let least = Ns::from(self.settings.anew_ns);
        let first = self.first_over.is_some_and(|t| now - t >= least);
        if first {
            self.first_over = None;
        }
        let fell = late > off && (first || self.wall_most - wall > off);
        if fell || late <= self.settings.hold.slack_ns.max(0) {
            self.wall_most = wall;
        }
        fell
    }

    /// Whether a wall's sound has been played later than at the `delay` it is told for a
    /// while ([`Settings::settle_ns`]): the card's clock was found to be elsewhere, say.
    /// `fell`: it goes there at once as it is.
    fn wall_behind(&mut self, delay: i64, fell: bool, now: Ns) -> bool {
        let off = self.settings.wall_off_ns.max(0);
        let behind = !fell && self.wall.is_some() && self.played.is_some_and(|p| p - delay > off);
        if !behind {
            self.behind_since = None;
            return false;
        }
        let since = *self.behind_since.get_or_insert(now);
        let long = now - since >= Ns::from(self.settings.settle_ns);
        if long {
            // (Looked at anew from here: not at every block.)
            self.behind_since = None;
        }
        long
    }

    /// Looks how far the sound is from the pictures at `now`.
    fn look_apart(&mut self, now: Ns) {
        let off = self.off_ns();
        let far = off.is_some_and(|ns| ns.saturating_abs() > self.settings.apart_ns.max(0));
        self.apart_since = far.then(|| self.apart_since.unwrap_or(now));
        let long = Ns::from(self.settings.apart_for_ns);
        let too_far = self.apart_since.is_some_and(|t| now - t >= long);
        self.off = off.map(|off_ns| Apart { off_ns, too_far });
    }

    /// How long after the pictures the sound is heard, by the delay each really has. `None`
    /// without either.
    fn off_ns(&self) -> Option<i64> {
        let played = self.played?;
        if let Some(wall) = self.wall {
            return Some(played - wall);
        }
        self.pictures?;
        // (Pictures there is no room for are shown that much sooner.)
        let early = (self.waits()).map_or(0, |w| (w.asked_ns - w.possible_ns).max(0));
        Some(played - self.pictures_ns() + early)
    }

    /// How far the sound was from its pictures at its last block. `None` without either.
    pub fn apart(&self) -> Option<Apart> {
        self.off
    }

    /// No sound any more: the pictures wait for none.
    pub fn sound_gone(&mut self) {
        if let Some(id) = self.sound.take() {
            self.group.leave(id);
        }
        self.played = None;
        (self.off, self.apart_since) = (None, None);
        (self.first_over, self.behind_since) = (None, None);
        self.wall_apart_since = None;
        self.settled = false;
        (self.taken_anew, self.waits_anew) = (None, None);
        self.anew = None;
        self.let_go = false;
    }

    /// The group's delay in force at `now`, in nanoseconds.
    pub fn follow(&mut self, now: Ns) -> i64 {
        self.not_before(now);
        let gone = Ns::from(self.settings.gone_ns);
        if self.wall.is_none()
            && self.last.is_none_or(|t| now - t > gone)
            && let Some(id) = self.pictures.take()
        {
            self.group.leave(id);
        }
        let delay = self.group.follow(now);
        // (With sound, at its blocks: it has to be told.)
        if self.sound.is_none() && self.played.is_none() && self.is_far_above(delay, now) {
            self.group.begin_anew();
            return self.group.follow(now);
        }
        delay
    }

    /// The delay pictures are shown at, in nanoseconds: a wall's own, else the one the
    /// sound is really played at, else (no sound, or none yet) the group's.
    pub fn pictures_ns(&self) -> i64 {
        if let Some(wall) = self.wall {
            return wall;
        }
        let group = self.group.delay_ns();
        match self.played {
            Some(played)
                if played >= group - self.settings.near_ns
                    && played <= self.settings.most_ahead_ns =>
            {
                played
            }
            _ => group,
        }
    }

    /// How long after its stamp a picture is given to the screen, in nanoseconds: the
    /// pictures' delay less what the screen takes itself.
    pub fn show_ns(&self) -> i64 {
        self.pictures_ns() - self.settings.screen_ns
    }

    /// When a picture stamped `stamp` is to be put on the screen.
    fn moment(&self, stamp: Ns) -> Ns {
        stamp + Ns::from(self.show_ns())
    }

    /// When the oldest picture waiting is to be put on the screen, and when it is: before
    /// that, where there is no room to wait so long.
    fn front(&self) -> Option<(Ns, Ns)> {
        let stamp = self.waiting.front()?.stamp;
        let wanted = self.moment(stamp);
        let room = Ns::from(self.room_ns());
        let at = self
            .soonest()
            .map_or(wanted, |s| wanted.min(stamp + s + room));
        Some((wanted, at))
    }

    /// Whether the pictures waiting take more memory than they may (they became larger, or
    /// many came at once): the oldest goes now.
    fn full(&self) -> bool {
        self.bytes > self.settings.most_bytes
    }

    /// The next picture whose moment comes within `lead_ns` of `now`, and that moment. None
    /// is left out: one there is no room for is given before its moment.
    pub fn due(&mut self, now: Ns, lead_ns: i64) -> Option<(Ns, T)> {
        let (wanted, mut at) = self.front()?;
        let soon = now + Ns::from(lead_ns);
        let too_far = at - now > Ns::from(self.settings.most_ahead_ns);
        if self.full() || too_far {
            at = at.min(soon);
        }
        if at > soon {
            return None;
        }
        // (In the order they are given: a delay that fell puts none before the last.)
        if let Some(last) = self.handed {
            at = at.max(last.min(soon));
        }
        self.handed = Some(at);
        self.early += u64::from(wanted - at > Ns::from(self.settings.refresh_ns / 2));
        let w = self.waiting.pop_front()?;
        self.bytes = self.bytes.saturating_sub(w.bytes);
        Some((at, w.picture))
    }

    /// When [`Together::due`] gives the next picture, as far as is known now.
    pub fn next(&self, lead_ns: i64) -> Option<Ns> {
        let (_, at) = self.front()?;
        if self.full() {
            return Some(Ns::from(i64::MIN));
        }
        Some(at - Ns::from(lead_ns))
    }

    /// The members, what each needs and the delay in force, for a status line.
    pub fn line(&self) -> String {
        let ms = |ns: i64| ns as f64 / 1e6;
        let mut out = format!(
            "delay {:.2} ms, pictures at {:.2}",
            ms(self.group.delay_ns()),
            ms(self.pictures_ns()),
        );
        if let Some(w) = self.waits() {
            out += &format!(
                ", waiting {:.2} of {:.2} at most, {} shown early",
                ms(w.asked_ns),
                ms(w.possible_ns),
                w.early
            );
        }
        for m in self.group.state() {
            out += &format!("; {} needs {:.2}:", m.name, ms(m.need.total_ns()));
            for part in crate::delay::PARTS {
                let ns = m.need.part(part);
                if ns > 0 {
                    out += &format!(" {} {:.2}", part.name(), ms(ns));
                }
            }
        }
        out
    }
}

/// How a picture's stamp was given its place on this machine's timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placed {
    /// It is site time, and this machine is on the same site clock.
    Site,
    /// Beside the sound stamped alike.
    BySound,
    /// By when the pictures arrive.
    ByArrival,
}

/// A stamp further than this from its arrival is not on the clock it was taken to be on.
const FAR: Ns = 10_000_000_000;
/// The same for stamps placed by their arrivals: the source started again, or its clock
/// was set.
const FAR_BY_ARRIVAL: Ns = 1_000_000_000;
/// The sound's place against its stamps moves this share of the way at each block, so
/// stamps written by a rough clock don't shake the pictures...
const EASE: Ns = 16;
/// ...unless it is off by more than this: the source's clock was set.
const FAR_BY_SOUND: Ns = 50_000_000;
/// What a picture counts for at most when its source's stamps are judged, in nanoseconds:
/// one that stands for long says no more than a few that move.
const PICTURE_NS: i64 = 50_000_000;

/// The place on this machine's timeline of what a source stamps by its own clock.
pub struct Stamps {
    /// The sound's place on its sample timeline less its stamp.
    sound: Option<Ns>,
    /// Pictures' stamps (as frames of a clock that counts microseconds) and arrivals.
    arrivals: Fit,
    placed: Option<Placed>,
    /// [`Stamps::sound`] has told of a wrong place since the last picture.
    told: bool,
    /// Where the last picture that was not placed by site time lay, less its stamp.
    off: Option<Ns>,
    /// Whether pictures without sound are believed for their stamps.
    judge: Judge,
    /// The sound's count of the times it was taken anew, as last seen.
    anew: Option<u64>,
}

impl Default for Stamps {
    fn default() -> Self {
        Stamps {
            sound: None,
            // (How long a picture takes to come goes with its size: no step of a clock.)
            arrivals: Fit::new(
                1_000_000,
                FitSettings {
                    step_windows: 0,
                    ..FitSettings::default().over_network()
                },
            ),
            placed: None,
            told: false,
            off: None,
            judge: Judge::default(),
            anew: None,
        }
    }
}

impl Stamps {
    /// A block of sound stamped `stamp` whose first sample was taken at `taken` on its own
    /// timeline; `how`: as for [`Stamps::place`], with this block taken. Gives, once, whether
    /// the pictures before it may have been placed wrong ([`Together::source_was_set`]): beside
    /// the sound, and the source's clock was set, so its stamps have another place from this
    /// block on; or by site time, before there was sound that isn't taken by it.
    pub fn sound(&mut self, stamp: Option<Ns>, taken: Ns, how: Option<(bool, u64)>) -> bool {
        let Some(stamp) = stamp else { return false };
        let off = taken - stamp;
        let near = |was: &Ns| (off - was).abs() <= FAR_BY_SOUND;
        let set = self.sound.is_some_and(|was| !near(&was));
        self.sound = Some(match self.sound.filter(near) {
            Some(was) => was + (off - was) / EASE,
            None => off,
        });
        let wrong = match self.placed {
            Some(Placed::BySound) => set,
            Some(Placed::Site) => how.is_some_and(|(by_numbers, _)| !by_numbers),
            _ => false,
        };
        wrong && !std::mem::replace(&mut self.told, wrong)
    }

    /// Where sound stamped `stamp` lies on its own timeline, by the even run of its stamps:
    /// a block stamped late (as it was sent, by a busy sender) doesn't lie later for it.
    /// `None` without a stamp, or before the first [`Stamps::sound`].
    pub fn taken(&self, stamp: Option<Ns>) -> Option<Ns> {
        Some(stamp? + self.sound?)
    }

    /// No sound any more to place pictures beside.
    pub fn sound_gone(&mut self) {
        self.sound = None;
    }

    /// The place of a picture that arrived at `came`, and whether it was found another way
    /// than the one before it, or the source's clock was set: what was learned of the
    /// pictures before says nothing then ([`Together::placed_anew`]). `stamp`: its stamp by
    /// the source's clock; `site`: the same as site time, where it is; `sound`: how the
    /// source's sound is taken ([`SoundEnd::how_taken`]); `here`: the sound's timeline to
    /// this machine's.
    ///
    /// Site time counts only while the sound's numbers are taken as they are. Without sound
    /// the stamps are judged by themselves.
    pub fn place(
        &mut self,
        stamp: Option<Ns>,
        site: Option<Ns>,
        came: Ns,
        sound: Option<(bool, u64)>,
        here: impl Fn(Ns) -> Option<Ns>,
    ) -> (Ns, bool) {
        let near = |at: &Ns| (came - *at).abs() <= FAR;
        // (Judged with sound too: known at once when the sound ends.)
        let alone = site.is_some_and(|at| {
            let off = (came - at).clamp(Ns::from(i64::MIN), Ns::from(i64::MAX));
            self.judge.note(off as i64, PICTURE_NS, came)
        });
        let sound = sound.filter(|_| self.sound.is_some());
        let believed = sound.map_or(alone, |(by_numbers, _)| by_numbers);
        let by_sound = || here(self.taken(stamp)?).filter(near);
        let (at, placed) = if let Some(at) = site.filter(near).filter(|_| believed) {
            (at, Placed::Site)
        } else if let Some(at) = by_sound() {
            (at, Placed::BySound)
        } else {
            if self.placed != Some(Placed::ByArrival) {
                // (Its arrivals from before say nothing of now.)
                self.arrivals.reset();
            }
            (self.by_arrival(stamp, came), Placed::ByArrival)
        };
        let mut changed = self.placed.is_some_and(|was| was != placed);
        self.placed = Some(placed);
        self.told = false;
        // The source's clock was set: seen by the arrivals, or by the sound.
        let off = stamp
            .filter(|_| placed != Placed::Site)
            .map(|stamp| at - stamp);
        changed |= matches!((self.off, off), (Some(a), Some(b)) if (a - b).abs() > FAR_BY_SOUND);
        self.off = off;
        let anew = sound.map(|s| s.1);
        changed |= matches!((self.anew, anew), (Some(a), Some(b)) if a != b);
        self.anew = anew;
        (at, changed)
    }

    fn by_arrival(&mut self, stamp: Option<Ns>, came: Ns) -> Ns {
        let Some(stamp) = stamp else { return came };
        let us = (stamp / 1_000) as i64;
        self.arrivals.note(us, came);
        match self.arrivals.time_of(us as f64) {
            Some(at) if (came - at).abs() <= FAR_BY_ARRIVAL => at,
            _ => {
                self.arrivals.reset();
                self.arrivals.note(us, came);
                came
            }
        }
    }
}
