//! The one decision: when a sample is heard.
//!
//! A sample is heard at its time plus the path's delay, and
//!
//! `delay = what is known + what must be learned + a small safety`
//!
//! - **Known** ([`Delay`]): each stage says what it adds: the source's block, processing,
//!   a converter, the reader's block, the card. Added up, it is right from the first
//!   sample. Nothing is found out by running dry.
//! - **Learned** ([`Learned`]): only how long sound takes to arrive beyond what was said,
//!   which is the network and its jitter. One late second raises nothing; the delay
//!   grows once as many seconds were late as the settings ask (two). For a source that
//!   gives no numbers the first late second counts at once, for a while ([`CountedLearn`]).
//!   What a network that was dead for a moment held up is not learned at all
//!   ([`LearnSettings::dead_ns`]). What was learned is allowed as it is, up to a ceiling, or not at all where a fixed
//!   figure is set ([`NetWait`]).
//! - **Safety** ([`Safety`](crate::safety::Safety)): a small room on top, a share of
//!   what the path itself takes and never less than a fixed least.
//!
//! The sum that is used is also the sum that is reported, part by part, so what a
//! program says of its delay and what it does cannot differ.
//!
//! Time is an argument everywhere. Nothing here reads a clock.

use crate::dead::{Dead, DeadMoments};
use crate::time::{Account, Ns, samples_up};
use std::collections::VecDeque;

const SECOND: i128 = 1_000_000_000;

/// From this on, in nanoseconds beyond what is usual for it, a sender says that it was late
/// itself ([`Learned::sent_late`]). What is less it doesn't say.
pub const SENT_LATE_FROM_NS: i64 = 10_000_000;

/// The parts a path's delay is made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Part {
    /// What the stages before this machine said they added (the block's account).
    Source = 0,
    /// The network: what arrival has taught ([`Learned`]).
    Network = 1,
    /// A rate converter at a foreign edge.
    Converter = 2,
    /// Processing on this machine: its blocks and what its stages declare.
    Processing = 3,
    /// The block the reader takes at a time.
    Block = 4,
    /// The card's or the wire's own output delay.
    Output = 5,
    /// The room on top ([`Safety`](crate::safety::Safety)).
    Safety = 6,
    /// The wait for what is heard and seen together with it (`crate::group`): not a need
    /// of the path itself.
    Together = 7,
}

/// Every [`Part`], in order.
pub const PARTS: [Part; 8] = [
    Part::Source,
    Part::Network,
    Part::Converter,
    Part::Processing,
    Part::Block,
    Part::Output,
    Part::Safety,
    Part::Together,
];

impl Part {
    /// The part's name in state, in plain words.
    pub fn name(self) -> &'static str {
        match self {
            Part::Source => "source",
            Part::Network => "network",
            Part::Converter => "converter",
            Part::Processing => "processing",
            Part::Block => "block",
            Part::Output => "output",
            Part::Safety => "safety",
            Part::Together => "together",
        }
    }
}

/// A path's delay, part by part, in nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Delay {
    parts: [i64; PARTS.len()],
}

impl Delay {
    /// No delay at all.
    pub fn none() -> Self {
        Self::default()
    }

    /// The same with `ns` more in `part`. Less than nothing counts as nothing.
    pub fn with(mut self, part: Part, ns: i64) -> Self {
        self.parts[part as usize] = self.parts[part as usize].saturating_add(ns.max(0));
        self
    }

    /// The same with `part` set to `ns`.
    pub fn set(mut self, part: Part, ns: i64) -> Self {
        self.parts[part as usize] = ns.max(0);
        self
    }

    /// What one part adds.
    pub fn part(&self, part: Part) -> i64 {
        self.parts[part as usize]
    }

    /// The whole delay: the sum of its parts.
    pub fn total_ns(&self) -> i64 {
        self.parts.iter().fold(0i64, |a, b| a.saturating_add(*b))
    }

    /// The whole delay in samples at `rate` Hz, rounded up.
    pub fn samples(&self, rate: u32) -> i64 {
        samples_up(self.total_ns(), rate)
    }

    /// The larger of the two, taken as wholes: a group is as late as its latest member.
    pub fn longer(self, other: Self) -> Self {
        if other.total_ns() > self.total_ns() {
            other
        } else {
            self
        }
    }
}

/// How long sound is waited for on the network's account: the one setting of it, the same
/// in every program that learns this from arrivals.
///
/// Whatever it says, the arrivals go on being learned from, so that what would be needed is
/// always known ([`Learned::own_need`]). It is only about the network: the blocks, the
/// converter, the card and the safety are added to it as ever.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetWait {
    /// As long as the arrivals have taught.
    #[default]
    Auto,
    /// The same, but never longer than this, in nanoseconds. Sound that comes later (a
    /// packet sent again on a link that loses some) is missing where it would have
    /// played, and the delay stays low.
    Ceiling(i64),
    /// Exactly this long, in nanoseconds, from the first block on: it neither grows nor
    /// falls, and nothing learned or remembered adds to it. Sound that comes later is
    /// missing where it would have played.
    Fixed(i64),
}

impl NetWait {
    /// The modes as settings name them, the default first.
    pub const MODES: [&'static str; 3] = ["auto", "ceiling", "fixed"];
    /// The longest figure a setting may give, in milliseconds: what every program's rings
    /// hold.
    pub const MOST_MS: u32 = 1000;
    /// The figure where a setting has none yet, in milliseconds.
    pub const USUAL_MS: u32 = 20;

    /// From the two halves of the setting: the mode's name and its figure in milliseconds
    /// (which "auto" does not use, but which must be a possible one all the same).
    pub fn of(mode: &str, ms: u32) -> Result<Self, String> {
        if ms > Self::MOST_MS {
            return Err(format!("net_wait_ms: 0 to {} ms", Self::MOST_MS));
        }
        let ns = i64::from(ms) * 1_000_000;
        match mode {
            "auto" => Ok(Self::Auto),
            "ceiling" => Ok(Self::Ceiling(ns)),
            "fixed" => Ok(Self::Fixed(ns)),
            _ => Err("net_wait: \"auto\", \"ceiling\" or \"fixed\"".into()),
        }
    }

    /// The mode's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => Self::MODES[0],
            Self::Ceiling(_) => Self::MODES[1],
            Self::Fixed(_) => Self::MODES[2],
        }
    }

    /// How long is waited where the arrivals ask for `need_ns`, both in nanoseconds.
    pub fn allowed(self, need_ns: i64) -> i64 {
        match self {
            Self::Auto => need_ns,
            Self::Ceiling(most) => need_ns.min(most.max(0)),
            Self::Fixed(ns) => ns.max(0),
        }
    }

    /// The longest that can ever be waited, in nanoseconds. `None`: as long as is learned.
    pub fn most_ns(self) -> Option<i64> {
        match self {
            Self::Auto => None,
            Self::Ceiling(ns) | Self::Fixed(ns) => Some(ns.max(0)),
        }
    }
}

/// Where less is waited for the network than its arrivals ask for, both in nanoseconds
/// (`waited_ns`: what [`NetWait::allowed`] gives; `need_ns`: [`Learned::own_need`]): the
/// two in milliseconds to a tenth, the need rounded up, so it never reads as if what is
/// waited were enough. That is why sound is missing: a ceiling or a fixed figure is set too
/// short. `None`: as long is waited as they ask for.
pub fn too_short_ms(waited_ns: i64, need_ns: i64) -> Option<(f64, f64)> {
    const TENTH: i64 = 100_000;
    let tenths = |t: i64| t as f64 / 10.0;
    (need_ns > waited_ns).then(|| {
        let (waited, need) = (waited_ns.max(0) / TENTH, need_ns.max(0));
        (
            tenths(waited),
            tenths(need / TENTH + i64::from(need % TENTH > 0)),
        )
    })
}

/// The settings of what is learned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LearnSettings {
    /// How long a late second is remembered, in seconds.
    pub window_s: u32,
    /// How many seconds must have been late before the delay covers their lateness.
    /// 2: one late second raises nothing.
    pub late_seconds: u32,
    /// What is allowed at least while little has been seen, in nanoseconds: a path that
    /// has just begun must not start from nothing and step up as it learns.
    pub first_ns: i64,
    /// For how many seconds of arrivals [`first_ns`](Self::first_ns) holds. After that
    /// only what was learned counts, and the delay falls to it without a step.
    pub first_seconds: u32,
    /// What a path's beginning made be waited for more than this beyond what turned out to be
    /// needed, in nanoseconds, is not held on to ([`Learned::start_over`]).
    pub start_off_ns: i64,
    /// What is allowed for the network of what was learned: all of it, no more than a
    /// ceiling, or a fixed figure in its place.
    pub wait: NetWait,
    /// For how many seconds a single late second is covered by itself, at once and
    /// whatever [`late_seconds`](Self::late_seconds) says; 0: not at all.
    pub once_s: u32,
    /// The most lateness that is covered so, in nanoseconds: what is later than this
    /// was no hiccup but a pause, which no delay is to cover after one time.
    pub once_most_ns: i64,
    /// Lateness above this is not learned, in nanoseconds: no way takes so long, so it is a
    /// time of another clock. (Where the sound goes into rings that hold less, that much:
    /// [`NetIn`](crate::ends::NetIn).)
    pub most_ns: i64,
    /// A network that brings nothing for longer than this, in nanoseconds, and then all that
    /// was held up at once, was dead for a moment ([`crate::dead`]): how late that comes is
    /// told, and it is missing, but it is not learned, however often it happens. Shorter
    /// hold-ups are learned like any lateness, and so is a way that stays longer afterwards.
    /// 0: all of them are learned. Of a network's blocks only ([`Learned::came`]).
    pub dead_ns: i64,
    /// What was late in the first so many seconds of a path is on trial: it is waited for as
    /// ever, but only until [`trial_ends_s`](Self::trial_ends_s) seconds after its first
    /// arrival, and is let go of then ([`Learned::start_over`]). For a program that is just
    /// starting, on a machine that is busy with it: its own threads come late then, twice and
    /// more often, and never again. What is late again after those seconds is learned from
    /// that. 0: nothing is on trial, and only what was late once at the beginning is let go of:
    /// where the program has run for long, what is late twice is the network. Nor is a path
    /// that is begun anew after its trial ([`Learned::forget`]).
    pub trial_s: u32,
    /// When that trial is over, in seconds from the path's first arrival.
    pub trial_ends_s: u32,
    /// What was late in the first so many seconds of such a path stays on trial after that: as
    /// soon as nothing has been late for [`calm_s`](Self::calm_s), it is let go of at once. For
    /// a start on a machine that is short of processor for longer than the program's own
    /// beginning takes. 0: only the first trial. What comes later is learned as ever.
    pub prove_s: u32,
    /// How many seconds without lateness show that. Twice as many each time it was late again
    /// after all.
    pub calm_s: u32,
    /// How long a late second is remembered that this program made itself, in seconds: its
    /// block had come and lay here before it was taken ([`Learned::came_from`]). It is waited
    /// for like any other, for no wait at all would be heard, but it says nothing of the
    /// network. 0: it is learned as the network's.
    pub own_window_s: u32,
    /// So many seconds before and after a block that its source sent late itself
    /// ([`Learned::sent_late`]) the source is short of processor, and late by less than it says
    /// as well: of the lateness of the other blocks then,
    pub sender_s: u32,
    /// this much is taken for the source's, in nanoseconds, and only what is more for the
    /// network's. 0 for either: all of it is the network's. What was needed before the source was
    /// short of processor is the network's all the same: no less is learned for it.
    pub sender_most_ns: i64,
    /// Where the seconds just before the first such block ask for no more than this beyond what
    /// was needed until then, in nanoseconds, that was the network; else the source.
    pub sender_least_ns: i64,
    /// And no less than that is waited for until so many seconds after the last such block.
    pub sender_keep_s: u32,
    /// What takes the place of some of these for a source that gives no numbers.
    pub counted: CountedLearn,
}

/// How the lateness of a source without numbers is learned ([`LearnSettings::of_counted`]).
///
/// Such a source is mostly a program that sends when its thread gets to it, not when a
/// sound card calls: it is some milliseconds late now and then, from its first second on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountedLearn {
    /// In place of [`LearnSettings::first_ns`].
    pub first_ns: i64,
    /// In place of [`LearnSettings::first_seconds`]: long enough for a sender that is
    /// late a few times a minute to have been.
    pub first_seconds: u32,
    /// In place of [`LearnSettings::once_s`].
    pub once_s: u32,
    /// In place of [`LearnSettings::once_most_ns`].
    pub once_most_ns: i64,
}

impl Default for CountedLearn {
    fn default() -> Self {
        Self {
            first_ns: 10_000_000,
            first_seconds: 60,
            once_s: 60,
            once_most_ns: 50_000_000,
        }
    }
}

impl LearnSettings {
    /// The same for a source that gives no numbers ([`crate::counted`]).
    pub fn of_counted(self) -> Self {
        Self {
            first_ns: self.counted.first_ns,
            first_seconds: self.counted.first_seconds,
            once_s: self.counted.once_s,
            once_most_ns: self.counted.once_most_ns,
            ..self
        }
    }
}

impl LearnSettings {
    /// The same with the first three seconds on trial ([`LearnSettings::trial_s`]), for ten,
    /// and the first minute until it is calm ([`LearnSettings::prove_s`]): for a program that
    /// begins to receive as it starts.
    pub fn just_started(self) -> Self {
        Self {
            trial_s: 3,
            trial_ends_s: 10,
            prove_s: 60,
            ..self
        }
    }

    /// The same for what this program was late by itself ([`LearnSettings::own_window_s`]).
    fn of_own(self) -> Self {
        Self {
            window_s: self.own_window_s,
            own_window_s: 0,
            first_ns: 0,
            first_seconds: 0,
            dead_ns: 0,
            ..self
        }
    }
}

impl Default for LearnSettings {
    fn default() -> Self {
        Self {
            window_s: 900,
            late_seconds: 2,
            first_ns: 2_000_000,
            first_seconds: 5,
            start_off_ns: 2_000_000,
            wait: NetWait::Auto,
            once_s: 0,
            once_most_ns: 0,
            most_ns: 3_000_000_000,
            dead_ns: 200_000_000,
            trial_s: 0,
            trial_ends_s: 10,
            prove_s: 0,
            calm_s: 7,
            own_window_s: 60,
            sender_s: 5,
            sender_most_ns: SENT_LATE_FROM_NS,
            sender_least_ns: 3_000_000,
            sender_keep_s: 60,
            counted: CountedLearn::default(),
        }
    }
}

/// What was learned of a path before, to begin with again ([`Learned::remember`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Remembered {
    /// The lateness that counted, in nanoseconds.
    pub late_ns: i64,
    /// How long before the path's last arrival it was seen, in nanoseconds.
    pub age_ns: i64,
}

/// A remembered lateness as it counts now.
#[derive(Clone, Copy, Debug)]
struct Kept {
    /// The second it counts as seen in.
    second: i64,
    late: i64,
    /// The newest second it was looked at in.
    at: i64,
}

/// Where a path's first seconds are ([`LearnSettings::trial_s`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Trial {
    /// Nothing has come yet.
    #[default]
    ToBegin,
    /// The second of the first arrival.
    Since(i64),
    Over,
}

/// What was late after the first trial, until it has shown to be needed
/// ([`LearnSettings::prove_s`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Proof {
    /// The first second that is not on trial.
    until: i64,
    /// How many calm seconds it takes.
    calm: i64,
    /// The most that was late in them when it was last let go of.
    went_to: Option<i64>,
    /// The second it was last looked at in.
    looked: i64,
}

/// A source that was late itself ([`Learned::sent_late`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sender {
    /// The last second in which it was.
    last: i64,
    /// What was needed for the network before.
    usual: i64,
}

/// How long sound takes to arrive beyond what its account says, learned from arrivals.
///
/// Every arriving block is noted with the moment it came. Its lateness is that moment
/// less the earliest moment the block could have been here ([`Account::earliest`]: a
/// source that sends whole blocks adds its block's length to the account, since the
/// block's first sample has waited that long). The largest lateness of each second is kept for the window. What
/// is needed is the lateness that as many seconds as [`LearnSettings::late_seconds`]
/// reached: with 2, the second largest. So a single bad second is carried by nobody, and
/// a path that is bad again and again is covered. Two seconds side by side count as one:
/// a single late moment often falls across the edge of a second.
///
/// Until that many seconds have been seen, the largest so far is needed: at the start
/// there is nothing else to go by.
///
/// Where the settings say so ([`LearnSettings::once_s`]) a single late second is covered
/// too, from the moment it is seen, but for a short while only.
///
/// A path that was heard before may begin with what it needed then
/// ([`Learned::remember`]): that much is needed at least until the remembered lateness
/// leaves the window, and more as soon as the arrivals ask for more.
///
/// All its room is made with it ([`Learned::new`], [`Learned::set`]): noting an arrival
/// and asking for the need take no memory, so both may be done on a sound thread.
#[derive(Debug)]
pub struct Learned {
    settings: LearnSettings,
    /// The second each entry is for, and the largest lateness in it. Oldest first.
    seconds: VecDeque<(i64, i64)>,
    /// What is remembered from before.
    kept: Option<Kept>,
    /// The need as of the last change, so asking is cheap.
    need: i64,
    /// The late second the need of the arrivals alone rests on, once there were late
    /// moments enough: the second and its lateness.
    rests_on: Option<(i64, i64)>,
    trial: Trial,
    proof: Option<Proof>,
    /// What this program was late by itself ([`Learned::came_from`]).
    own: Option<Box<Learned>>,
    /// Its source, once that was late itself.
    sender: Option<Sender>,
    /// The most that was needed while there was nothing else to go by than the largest
    /// lateness so far, or while the first seconds were on trial.
    start_most: i64,
    /// Whether that turned out to be too much ([`Learned::start_over`]).
    start_over: bool,
    /// The moments in which nothing came ([`Learned::came`]).
    dead: Dead,
    /// Room to work the need out in.
    work: Vec<i64>,
}

/// The most seconds room is made for ahead of time (a window of 18 hours).
const MOST_ROOM: usize = 1 << 16;

impl Clone for Learned {
    /// With all its room, as one newly made.
    fn clone(&self) -> Self {
        let mut new = Self::new(self.settings);
        new.seconds.extend(self.seconds.iter().copied());
        new.kept = self.kept;
        new.need = self.need;
        new.rests_on = self.rests_on;
        (new.trial, new.proof) = (self.trial, self.proof);
        (new.own, new.sender) = (self.own.clone(), self.sender);
        (new.start_most, new.start_over) = (self.start_most, self.start_over);
        new.dead = self.dead;
        new
    }
}

impl Learned {
    /// Nothing learned yet.
    pub fn new(settings: LearnSettings) -> Self {
        let mut new = Self {
            settings,
            seconds: VecDeque::new(),
            kept: None,
            need: 0,
            rests_on: None,
            trial: Trial::ToBegin,
            proof: None,
            own: (settings.own_window_s > 0).then(|| Box::new(Self::new(settings.of_own()))),
            sender: None,
            start_most: 0,
            start_over: false,
            dead: Dead::default(),
            work: Vec::new(),
        };
        new.make_room();
        new
    }

    /// Room for every second of the window and for working out the need, so that none
    /// is made later.
    fn make_room(&mut self) {
        let seconds = (self.settings.window_s.max(1) as usize + 2).min(MOST_ROOM);
        self.seconds
            .reserve(seconds.saturating_sub(self.seconds.len()));
        let work = (self.settings.late_seconds.max(1) as usize + 1).min(MOST_ROOM);
        self.work.reserve(work.saturating_sub(self.work.len()));
    }

    /// The settings in force.
    pub fn settings(&self) -> LearnSettings {
        self.settings
    }

    /// Changes the settings. What was seen is kept. A longer window or more late
    /// seconds take memory: not on a sound thread then.
    pub fn set(&mut self, settings: LearnSettings, now: Ns) {
        self.settings = settings;
        self.make_room();
        self.forget_old(now);
        self.work_out();
        match &mut self.own {
            _ if settings.own_window_s == 0 => self.own = None,
            Some(own) => own.set(settings.of_own(), now),
            None => self.own = Some(Box::new(Self::new(settings.of_own()))),
        }
    }

    /// Begins with what was learned of the path before, as if it had been seen that long
    /// before `now`: it leaves the window when an arrival of then would. It counts for as
    /// many late seconds as the settings ask for, since that is what it was learned from.
    /// Until it leaves, no less is needed, and more at once when the arrivals need more.
    /// `false`: too old, or longer than [`LearnSettings::most_ns`], so nothing is taken from
    /// it.
    pub fn remember(&mut self, what: Remembered, now: Ns) -> bool {
        let age = i128::from(what.age_ns.max(0)) / SECOND;
        let known = (0..=self.settings.most_ns).contains(&what.late_ns);
        if !known || age >= i128::from(self.settings.window_s.max(1)) {
            return false;
        }
        let at = now.div_euclid(SECOND) as i64;
        self.kept = Some(Kept {
            second: at - age as i64,
            late: what.late_ns,
            at,
        });
        self.work_out();
        true
    }

    /// What there is to remember of the path for another time: the lateness the need
    /// rests on, without the first allowance and whatever [`LearnSettings::wait`] makes of
    /// it. `None` while too little has been seen to say.
    pub fn learned(&self) -> Option<Remembered> {
        let newest = self.seconds.back()?.0;
        let enough = self.seconds.len() >= self.settings.first_seconds as usize;
        let seen = self
            .rests_on
            .filter(|_| enough)
            .map(|(second, late)| (late, newest - second));
        let kept = self.kept.map(|k| (k.late, k.at - k.second));
        let (late_ns, age_s) = match (seen, kept) {
            (Some(seen), Some(kept)) if seen.0 < kept.0 => kept,
            (Some(seen), _) => seen,
            (None, kept) => kept?,
        };
        Some(Remembered {
            late_ns,
            age_ns: age_s.max(0).saturating_mul(SECOND as i64),
        })
    }

    /// The times given are read from another clock from `now` on. What is remembered
    /// from before keeps its age.
    pub fn another_clock(&mut self, now: Ns) {
        self.dead.another_clock();
        self.sender = None;
        if let Some(own) = &mut self.own {
            own.another_clock(now);
        }
        if let Some(kept) = &mut self.kept {
            let at = now.div_euclid(SECOND) as i64;
            kept.second += at - kept.at;
            kept.at = at;
        }
    }

    /// Notes a block that arrived at `now`. Gives its lateness in nanoseconds (never
    /// below 0).
    pub fn arrived(&mut self, account: &Account, now: Ns) -> i64 {
        let late = (now - account.earliest()).clamp(0, i128::from(i64::MAX)) as i64;
        self.came(late, now);
        late
    }

    /// Notes a block of a network that came at `now`, `late_ns` late: each one, as it comes.
    /// `false`: a network that was dead for a moment had held it up
    /// ([`LearnSettings::dead_ns`]), and nothing is learned from it.
    pub fn came(&mut self, late_ns: i64, now: Ns) -> bool {
        if self.of_a_dead_moment(late_ns, now) {
            return false;
        }
        self.note(late_ns, now);
        true
    }

    /// The same for a block that had come `own_ns` before it was taken here: the rest of its
    /// lateness is the network's. Where at least half of it is this program's own, all of it
    /// counts as that: a machine short of processor is late in more places than can be
    /// measured. That is waited for too, but soon forgotten ([`LearnSettings::own_window_s`]).
    pub fn came_from(&mut self, late_ns: i64, own_ns: i64, now: Ns) -> bool {
        let late = late_ns.max(0);
        let own = own_ns.min(late);
        let mine = own > self.settings.start_off_ns.max(0) && self.own.is_some();
        if self.of_a_dead_moment(late, now) {
            return false;
        }
        let way = match mine {
            true if own >= late - own => 0,
            true => late - own,
            false => late,
        };
        self.note(way, now);
        if let Some(own) = &mut self.own {
            // (Also that it was not: calm seconds are counted.)
            own.note(if mine { late } else { 0 }, now);
        }
        true
    }

    /// The same for a block that its source says it sent late itself: nothing is learned of the
    /// network from it. (Whoever plays it covers it for as long as it lasts:
    /// [`crate::brief`].) And less is learned from the others around it, those noted before it
    /// too ([`LearnSettings::sender_s`]). `false`: of a dead moment all the same.
    pub fn sent_late(&mut self, late_ns: i64, now: Ns) -> bool {
        if self.of_a_dead_moment(late_ns, now) {
            return false;
        }
        let second = now.div_euclid(SECOND) as i64;
        let around = i64::from(self.settings.sender_s);
        if around == 0 {
            return true;
        }
        if let Some(sender) = &mut self.sender
            && (sender.last - second).abs() <= around
        {
            // (Since the last such time it was taken off as they were noted.)
            sender.last = second;
            return true;
        }
        let first = second - around;
        let usual = self.usual_before(first);
        // (Nor twice from those that were near the last such time.)
        let done = (self.sender.filter(|s| s.last < second)).map_or(i64::MIN, |s| s.last + around);
        self.sender = Some(Sender {
            last: second,
            usual,
        });
        let most = self.settings.sender_most_ns;
        let first = first.max(done.saturating_add(1));
        let mut changed = false;
        for (_, late) in self.seconds.iter_mut().rev().take_while(|s| s.0 >= first) {
            let rest = without(*late, most, usual);
            changed |= rest != *late;
            *late = rest;
        }
        if changed {
            let before = self.need;
            self.work_out();
            self.start_over |= before - self.need > self.settings.start_off_ns.max(0);
        }
        true
    }

    /// What was needed for the network before its source was short of processor, which it may
    /// have been from the second `first` on.
    fn usual_before(&mut self, first: i64) -> i64 {
        let k = self.settings.late_seconds.max(1) as usize;
        let mut work = std::mem::take(&mut self.work);
        let kept = self.kept.map_or(0, |kept| kept.late);
        let before = self.needed_by(k, &mut work, |s| s.0 < first);
        // (Nothing was seen before: the least of what was seen since.)
        let least = || self.seconds.iter().map(|s| s.1).min().unwrap_or(0);
        let before = before.unwrap_or_else(least).max(kept);
        let most = before.saturating_add(self.settings.sender_least_ns.max(0));
        let usual = if self.need <= most {
            self.need
        } else {
            let others = self.needed_by(k, &mut work, |s| s.1 <= most);
            before.max(others.unwrap_or(0))
        };
        self.work = work;
        usual
    }

    /// What of a lateness of `late_ns` in the second `second` is not its source's own.
    fn less_the_senders(&self, late_ns: i64, second: i64) -> i64 {
        let around = i64::from(self.settings.sender_s);
        let near = |s: &Sender| around > 0 && (s.last - second).abs() <= around;
        match self.sender.filter(near) {
            Some(sender) => without(late_ns, self.settings.sender_most_ns, sender.usual),
            None => late_ns,
        }
    }

    /// What is waited for at least in the second `second`, because it was needed before the
    /// source was late itself ([`LearnSettings::sender_keep_s`]).
    fn needed_before(&self, second: i64) -> i64 {
        let keep = i64::from(self.settings.sender_keep_s);
        let lately = |s: &Sender| second - s.last <= keep;
        self.sender.filter(lately).map_or(0, |s| s.usual)
    }

    /// Whether a block that came at `now`, `late_ns` late, was held up in a dead moment.
    /// Asked once for each block; it is not noted by this.
    pub(crate) fn of_a_dead_moment(&mut self, late_ns: i64, now: Ns) -> bool {
        self.dead.note(late_ns.max(0), now, self.settings.dead_ns)
    }

    /// Whether what such a moment held up may still be emptying at `now`.
    pub(crate) fn empties(&self, now: Ns) -> bool {
        self.dead.empties(now)
    }

    /// The network's dead moments so far. Also counted on when all else is forgotten.
    pub fn dead_moments(&self) -> DeadMoments {
        self.dead.moments()
    }

    /// All sound since `from` comes `by_ns` later for good: what looked like a dead moment
    /// of that length then was a pause of the source.
    pub(crate) fn later_since(&mut self, from: Ns, by_ns: i64) {
        self.dead.later_since(from, by_ns);
    }

    /// Notes a lateness of `late_ns` seen at `now`, whatever made it (for a block of a
    /// network: [`Learned::came`]). One that is no way's ([`LearnSettings::most_ns`]) is left
    /// out, and so is one seen earlier that was of a dead moment.
    pub fn note(&mut self, late_ns: i64, now: Ns) {
        let dead = self.dead.was(late_ns, now, self.settings.dead_ns);
        if dead || late_ns > self.settings.most_ns {
            return;
        }
        let second = now.div_euclid(SECOND) as i64;
        let late = self.less_the_senders(late_ns.max(0), second);
        let mut changed = self.forget_old(now);
        let window = i64::from(self.settings.window_s.max(1));
        if (self.seconds.back()).is_some_and(|(newest, _)| newest.saturating_sub(second) > window) {
            // A clock that went back by more than is remembered: those seconds would never
            // leave the window.
            self.seconds.clear();
            self.another_clock(now);
            changed = true;
        }
        self.trial = match self.trial {
            Trial::ToBegin => Trial::Since(second),
            // (A clock that went back.)
            Trial::Since(began) => Trial::Since(began.min(second)),
            Trial::Over => Trial::Over,
        };
        match self.seconds.back_mut() {
            Some((s, most)) if *s == second => {
                if late > *most {
                    *most = late;
                    changed = true;
                }
            }
            // A second before the newest: a clock that stepped back. Counted with the
            // newest, so nothing is lost and the order holds.
            Some((s, most)) if *s > second => {
                if late > *most {
                    *most = late;
                    changed = true;
                }
            }
            _ => {
                self.seconds.push_back((second, late));
                changed = true;
            }
        }
        if changed {
            self.work_out();
        }
    }

    /// What is allowed for the network at `now`, in nanoseconds: what the arrivals ask for
    /// ([`Learned::own_need`]), as far as [`LearnSettings::wait`] lets it.
    pub fn need(&mut self, now: Ns) -> i64 {
        let own = self.own_need(now);
        self.settings.wait.allowed(own)
    }

    /// What the arrivals ask for at `now`, in nanoseconds, whatever is allowed
    /// ([`LearnSettings::wait`]): what would be waited if nothing were set.
    pub fn own_need(&mut self, now: Ns) -> i64 {
        if self.forget_old(now) {
            self.work_out();
        }
        let own = self.own.as_mut().map_or(0, |own| own.own_need(now));
        let second = now.div_euclid(SECOND) as i64;
        let learned = (self.need.max(own)).max(self.once(second));
        let learned = learned.max(self.needed_before(second));
        if self.seconds.len() < self.settings.first_seconds as usize {
            learned.max(self.settings.first_ns)
        } else {
            learned
        }
    }

    /// The largest lateness of the newest seconds, up to `second`, that is covered though it
    /// was seen once only ([`LearnSettings::once_s`]).
    fn once(&self, second: i64) -> i64 {
        let oldest = second - i64::from(self.settings.once_s);
        self.seconds
            .iter()
            .rev()
            .take_while(|(second, _)| self.settings.once_s > 0 && *second > oldest)
            .map(|(_, late)| *late)
            .filter(|late| *late <= self.settings.once_most_ns)
            .max()
            .unwrap_or(0)
    }

    /// Whether the path's beginning made be waited for longer than is needed now. Said once
    /// each time that is found out: as soon as there were moments enough to go by, for a single
    /// late one at the start is no more to be covered than one later on; and when the first
    /// seconds were on trial, once that is over ([`LearnSettings::trial_s`]). Whoever holds the
    /// delay lets go of it then.
    pub fn start_over(&mut self) -> bool {
        let own = self.own.as_mut().is_some_and(|own| own.start_over());
        std::mem::take(&mut self.start_over) || own
    }

    /// Asks only the arrivals from the moment `from` on, where less would do for them by more
    /// than [`LearnSettings::start_off_ns`]: what was late before is forgotten, and
    /// [`Learned::start_over`] says so. For whoever would rather have that sound missing once
    /// more than go on waiting for it. `false`: they ask for as much, and nothing is
    /// forgotten.
    pub fn only_since(&mut self, from: Ns) -> bool {
        let own = self.own.as_mut().is_some_and(|own| own.only_since(from));
        let first = from.div_euclid(SECOND) as i64;
        let Some((newest, _)) = self.seconds.back().filter(|s| s.0 >= first).copied() else {
            return own;
        };
        let (before, lately) = (self.need.max(self.once(newest)), self.most_since(first));
        if !self.is_less(before, lately) {
            return own;
        }
        self.start_most = self.start_most.max(before);
        while self.seconds.front().is_some_and(|s| s.0 < first) {
            self.seconds.pop_front();
        }
        self.kept = self.kept.filter(|kept| kept.late <= lately);
        self.work_out();
        true
    }

    /// The largest lateness from the second `first` on.
    fn most_since(&self, first: i64) -> i64 {
        let lately = self.seconds.iter().rev().take_while(|s| s.0 >= first);
        lately.map(|s| s.1).max().unwrap_or(0)
    }

    /// Whether so much less is waited for a need of `after` than for one of `before` that the
    /// longer wait is let go of.
    fn is_less(&self, before: i64, after: i64) -> bool {
        let s = &self.settings;
        let waited = |ns: i64| s.wait.allowed(ns.max(s.first_ns));
        waited(before) - waited(after) > s.start_off_ns.max(0)
    }

    /// How many seconds are remembered.
    pub fn seconds(&self) -> usize {
        self.seconds.len()
    }

    /// The largest lateness seen in the window: what one more late second like it would make
    /// the need.
    pub fn worst(&self) -> i64 {
        self.seconds.iter().map(|s| s.1).max().unwrap_or(0)
    }

    /// Forgets everything: the path changed, and what was learned of the old one says
    /// nothing of the new. (Its dead moments stay counted.)
    pub fn forget(&mut self) {
        self.seconds.clear();
        (self.kept, self.sender) = (None, None);
        self.need = 0;
        self.rests_on = None;
        if self.trial != Trial::Over {
            self.trial = Trial::ToBegin;
        }
        (self.start_most, self.start_over) = (0, false);
        if let Some(own) = &mut self.own {
            own.forget();
        }
    }

    /// All sound comes `by_ns` later from now on, for a reason that is known and is not the
    /// network (the source's clock was set back by that much): so does all that was seen,
    /// and the need is that much more. Takes no memory.
    pub fn all_later_by(&mut self, by_ns: i64) {
        let later = |late: i64| late.saturating_add(by_ns).max(0);
        for (_, late) in &mut self.seconds {
            *late = later(*late);
        }
        if let Some(kept) = &mut self.kept {
            kept.late = later(kept.late);
        }
        if let Some(sender) = &mut self.sender {
            sender.usual = later(sender.usual);
        }
        self.start_most = 0;
        self.work_out();
    }

    /// Forgets the arrivals from the moment `from` on, whole seconds: they were not late,
    /// the time they were held against was wrong. Says whether less is needed now, by more
    /// than [`LearnSettings::start_off_ns`]: whoever holds the delay lets go of it then.
    pub fn forget_since(&mut self, from: Ns) -> bool {
        let first = from.div_euclid(SECOND) as i64;
        while self.seconds.back().is_some_and(|s| s.0 >= first) {
            self.seconds.pop_back();
        }
        let own = (self.own.as_mut()).is_some_and(|own| own.forget_since(from));
        let before = self.need;
        self.start_most = 0;
        self.work_out();
        before - self.need > self.settings.start_off_ns.max(0) || own
    }

    /// Lets go of what has left the window. Says whether anything has.
    fn forget_old(&mut self, now: Ns) -> bool {
        let second = now.div_euclid(SECOND) as i64;
        let oldest = second - i64::from(self.settings.window_s.max(1));
        let before = self.seconds.len();
        while self.seconds.front().is_some_and(|s| s.0 <= oldest) {
            self.seconds.pop_front();
        }
        let (trial, ends) = (self.settings.trial_s, self.settings.trial_ends_s);
        if let Trial::Since(began) = self.trial
            && second.saturating_sub(began) >= i64::from(ends.max(trial))
        {
            self.trial = Trial::Over;
            self.start_most = self.start_most.max(self.need).max(self.once(second));
            let first = began.saturating_add(i64::from(trial));
            while self.seconds.front().is_some_and(|s| s.0 < first) {
                self.seconds.pop_front();
            }
            self.proof = (self.settings.prove_s > 0).then(|| Proof {
                until: began.saturating_add(i64::from(self.settings.prove_s)),
                calm: i64::from(self.settings.calm_s.max(1)),
                went_to: None,
                looked: second,
            });
        }
        self.prove(second);
        let mut gone = self.seconds.len() != before;
        if let Some(kept) = &mut self.kept {
            kept.at = kept.at.max(second);
            if kept.second <= oldest {
                self.kept = None;
                gone = true;
            }
        }
        gone
    }

    /// Lets go of what was late while the path had just begun, once it has been calm for long
    /// enough by the second `second` ([`LearnSettings::prove_s`]). Whoever calls it works the
    /// need out.
    fn prove(&mut self, second: i64) {
        let Some(mut proof) = self.proof.filter(|proof| proof.looked != second) else {
            return;
        };
        proof.looked = second;
        let need = self.need.max(self.once(second));
        if proof.went_to.is_some_and(|to| self.is_less(need, to)) {
            // It was needed after all.
            proof.calm = proof.calm.saturating_mul(2);
            proof.went_to = None;
        }
        self.proof = Some(proof);
        let first = second.saturating_sub(proof.calm);
        let on_trial = |s: &(i64, i64)| s.0 < proof.until.min(first);
        if !self.seconds.front().is_some_and(on_trial) {
            if second >= proof.until.saturating_add(proof.calm) {
                self.proof = None;
            }
            return;
        }
        // (Seconds in which nothing came show nothing.)
        let lately = self.seconds.iter().rev().take_while(|s| s.0 >= first);
        let heard = lately.filter(|s| s.0 < second).count() as i64;
        let most = self.most_since(first);
        if heard < proof.calm || !self.is_less(need, most) {
            return;
        }
        self.start_most = self.start_most.max(need);
        while self.seconds.front().is_some_and(on_trial) {
            self.seconds.pop_front();
        }
        self.proof = Some(Proof {
            went_to: Some(most),
            ..proof
        });
    }

    /// Works out the need, and what it rests on.
    fn work_out(&mut self) {
        let k = self.settings.late_seconds.max(1) as usize;
        // (The room made with it, taken for the while: nothing is made here.)
        let mut work = std::mem::take(&mut self.work);
        self.rests_on = self.apart(k, &mut work, |_| true);
        let seen = match self.rests_on {
            Some((_, late)) => late,
            None => self.plain(k, &mut work, |_| true).unwrap_or(0),
        };
        self.work = work;
        // (What is remembered stands for `k` late moments as late as it is. The lateness
        // that `k` of all of them reached is then the larger of the two.)
        self.need = seen.max(self.kept.map_or(0, |kept| kept.late));
        if self.rests_on.is_none() {
            self.start_most = self.start_most.max(self.need);
            return;
        }
        // (Where a single late second is covered for a while, that one still is.)
        let once = self.seconds.back().map_or(0, |s| self.once(s.0));
        self.start_over |= self.is_less(self.start_most, self.need.max(once));
        self.start_most = 0;
    }

    /// What only the seconds `of` ask for. `None`: there are none of them.
    fn needed_by(
        &self,
        k: usize,
        work: &mut Vec<i64>,
        of: impl Fn(&(i64, i64)) -> bool + Copy,
    ) -> Option<i64> {
        match self.apart(k, work, of) {
            Some((_, late)) => Some(late),
            None => self.plain(k, work, of),
        }
    }

    /// The lateness that `k` late moments reached among the seconds `of`: the k largest, one
    /// after the other. A second next to one already taken is the same late moment, fallen across
    /// the edge of a second: not taken again. Gives the least late of them, its second and
    /// its lateness. `None` while there are fewer moments apart than that (a path's first
    /// seconds).
    fn apart(
        &self,
        k: usize,
        taken: &mut Vec<i64>,
        of: impl Fn(&(i64, i64)) -> bool,
    ) -> Option<(i64, i64)> {
        taken.clear();
        let mut least = None;
        for _ in 0..k {
            let (second, late) = self
                .seconds
                .iter()
                .filter(|s| of(s) && taken.iter().all(|t| (s.0 - t).abs() > 1))
                .max_by_key(|(_, late)| *late)?;
            taken.push(*second);
            least = Some((*second, *late));
        }
        least
    }

    /// The lateness that `k` of the seconds `of` reached, each for itself; the largest while
    /// there are fewer. `None` while there are none.
    fn plain(&self, k: usize, top: &mut Vec<i64>, of: impl Fn(&(i64, i64)) -> bool) -> Option<i64> {
        // The k largest, smallest of them first.
        top.clear();
        for (_, late) in self.seconds.iter().filter(|s| of(s)) {
            let at = top.partition_point(|t| t < late);
            top.insert(at, *late);
            if top.len() > k {
                top.remove(0);
            }
        }
        let least = if top.len() < k {
            top.last()
        } else {
            top.first()
        };
        least.copied()
    }
}

/// A lateness of `late_ns` without the up to `most_ns` of it that may be its source's own, but
/// no less than the `usual_ns` that were needed before, as far as it was that much.
fn without(late_ns: i64, most_ns: i64, usual_ns: i64) -> i64 {
    (late_ns - most_ns.max(0)).max(late_ns.min(usual_ns))
}

/// How the delay in force follows the delay wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoldSettings {
    /// How fast the delay in force falls towards a smaller wanted one, in nanoseconds a
    /// second. Slow enough not to be heard as a change of pitch.
    pub fall_ns_per_s: i64,
    /// A wanted delay must be smaller by this much before the delay in force falls at
    /// all: small changes move nothing.
    pub slack_ns: i64,
    /// The delay in force falls no lower than the most that was wanted in this long a
    /// time, in nanoseconds (remembered for once to twice as long). A need that comes
    /// and goes then costs no rise each time it comes.
    pub hold_ns: i64,
    /// Each rise that follows a fall doubles the time above, up to this: a need that
    /// comes back more slowly is learned too.
    pub most_hold_ns: i64,
    /// A wanted delay above this is not taken, in nanoseconds: it is a figure gone wrong,
    /// and taken it would be held long after. The delay in force stays as it is.
    pub most_ns: i64,
    /// A delay that turned out not to be needed ([`Held::not_needed`]) is left at once where
    /// more than this too much is played, in nanoseconds ([`i64::MAX`]: never); what is less
    /// is moved to slowly.
    pub leave_from_ns: i64,
    /// After it the next time comes no sooner than this, in nanoseconds, and twice as long
    /// after each further one, up to `most_hold_ns`. Meanwhile the delay is moved to slowly.
    pub leave_rest_ns: i64,
}

impl Default for HoldSettings {
    fn default() -> Self {
        Self {
            fall_ns_per_s: 1_000_000,
            slack_ns: 250_000,
            hold_ns: 20_000_000_000,
            most_hold_ns: 3_600_000_000_000,
            most_ns: 10_000_000_000,
            leave_from_ns: 2_500_000,
            leave_rest_ns: 3_000_000_000,
        }
    }
}

/// How long something is not done again after it was done: twice as long each time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rest {
    pub(crate) last: Option<Ns>,
    ns: i64,
}

impl Rest {
    pub(crate) fn new(ns: i64) -> Self {
        Rest {
            last: None,
            ns: ns.max(0),
        }
    }

    /// Whether it may be done at `now`.
    pub(crate) fn is_over(&self, now: Ns) -> bool {
        self.last.is_none_or(|last| now - last >= Ns::from(self.ns))
    }

    /// It is done at `now`. The rest grows no longer than `most_ns`.
    pub(crate) fn begin(&mut self, now: Ns, most_ns: i64) {
        if self.last.replace(now).is_some() {
            self.ns = self.ns.saturating_mul(2).min(most_ns.max(self.ns));
        }
    }
}

/// The delay in force on a path.
///
/// A larger wanted delay is taken at once: sound would be missing otherwise. Each such
/// rise is counted. A smaller one is moved to slowly, and only once it is smaller by
/// more than the slack.
#[derive(Clone, Debug)]
pub struct Held {
    settings: HoldSettings,
    ns: i64,
    at: Option<Ns>,
    rises: u64,
    /// The time the most wanted is remembered for, as it has grown.
    hold_ns: i64,
    /// The most wanted in the running stretch of that length and in the one before.
    most: [i64; 2],
    stretch_end: Ns,
    /// Whether the delay has fallen since its last rise.
    fell: bool,
    /// What was played before is still to be left at once ([`Held::not_needed`]), and when
    /// that was last done.
    leaves: bool,
    leave_rest: Rest,
}

impl Held {
    /// Nothing in force yet: the first wanted delay is taken as it is.
    pub fn new(settings: HoldSettings) -> Self {
        Self {
            settings,
            ns: 0,
            at: None,
            rises: 0,
            hold_ns: settings.hold_ns.max(0),
            most: [0; 2],
            stretch_end: 0,
            fell: false,
            leaves: false,
            leave_rest: Rest::new(settings.leave_rest_ns),
        }
    }

    /// The delay in force at `now`, given the delay wanted. Call it as time goes on.
    pub fn follow(&mut self, wanted_ns: i64, now: Ns) -> i64 {
        let wanted = wanted_ns.max(0);
        if wanted > self.settings.most_ns {
            return self.ns;
        }
        self.leave_rest.last = self.leave_rest.last.map(|last| last.min(now));
        // (A clock that went back: what was timed by it before would never be over.)
        let back = |at: Ns| at - now > SECOND;
        if self.at.is_some_and(back) {
            self.at = Some(now);
            self.stretch_end = now + i128::from(self.hold_ns);
        }
        let Some(at) = self.at else {
            self.ns = wanted;
            self.at = Some(now);
            self.most = [wanted, 0];
            self.stretch_end = now + i128::from(self.hold_ns);
            return self.ns;
        };
        let passed = (now - at).clamp(0, i128::from(i64::MAX)) as i64;
        self.at = Some(now.max(at));
        if now >= self.stretch_end {
            self.most = [0, self.most[0]];
            self.stretch_end = now + i128::from(self.hold_ns);
        }
        self.most[0] = self.most[0].max(wanted);
        let floor = if self.hold_ns > 0 {
            wanted.max(self.most[0]).max(self.most[1])
        } else {
            wanted
        };
        if wanted > self.ns {
            self.ns = wanted;
            self.rises += 1;
            if self.fell {
                // It fell and was needed again: remembered for longer from here on.
                self.fell = false;
                self.hold_ns = self
                    .hold_ns
                    .saturating_mul(2)
                    .min(self.settings.most_hold_ns.max(self.hold_ns));
            }
        } else if self.ns - floor > self.settings.slack_ns.max(0) {
            let step = (i128::from(self.settings.fall_ns_per_s.max(0)) * i128::from(passed)
                / SECOND) as i64;
            self.fell |= step > 0;
            self.ns = (self.ns - step).max(floor);
        }
        self.ns
    }

    /// Lets go of what was wanted before now: the delay in force may fall to what is
    /// wanted from here on. For when the past is not like what comes (a path's first
    /// moments).
    pub fn let_go(&mut self) {
        self.most = [0; 2];
    }

    /// Begins anew: the next delay wanted is taken as it is, as the first was. For
    /// when the sound itself begins anew (a source that is taken another way from
    /// here on): what was in force belongs to what was played before.
    pub fn begin_anew(&mut self) {
        self.at = None;
        self.fell = false;
        self.hold_ns = self.settings.hold_ns.max(0);
        self.leaves = false;
    }

    /// Begins anew because what was wanted before turned out not to be needed
    /// ([`Learned::start_over`]), or a shorter wait was set. The sound goes on, and is to go
    /// to the shorter delay at once, not slowly: [`Held::leaves`] says when. (A delay that
    /// falls because less is needed than before is no such thing.)
    pub fn not_needed(&mut self) {
        self.begin_anew();
        self.leaves = true;
    }

    /// For whoever plays, at each block after [`Held::follow`]: whether the sound, played
    /// `played_ns` late until now, goes to the delay `delay_ns` at once
    /// ([`Player::at_once`](crate::play::Player::at_once)). Said once for each time it was
    /// [not needed](Held::not_needed); so soon after the last time that it has to wait
    /// ([`HoldSettings::leave_rest_ns`]), it is said later, if the sound is not there by then.
    pub fn leaves(&mut self, played_ns: i64, delay_ns: i64, now: Ns) -> bool {
        let leaves = self.is_to_leave(played_ns, delay_ns) && self.may_leave(now);
        if leaves {
            self.left(now);
        }
        leaves
    }

    /// The first half of [`Held::leaves`], for several that go together: whether this one is
    /// still to go there at once, and is far enough from it.
    pub fn is_to_leave(&mut self, played_ns: i64, delay_ns: i64) -> bool {
        let from = self.settings.leave_from_ns.max(0);
        self.leaves &= played_ns.saturating_sub(delay_ns) > from;
        self.leaves
    }

    /// The second: whether the last time is long enough ago.
    pub fn may_leave(&self, now: Ns) -> bool {
        self.leave_rest.is_over(now)
    }

    /// And the third: it goes there at `now`.
    pub fn left(&mut self, now: Ns) {
        self.leaves = false;
        self.leave_rest.begin(now, self.settings.most_hold_ns);
    }

    /// The delay in force as of the last call.
    pub fn ns(&self) -> i64 {
        self.ns
    }

    /// How often the delay had to rise since the start.
    pub fn rises(&self) -> u64 {
        self.rises
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Clock;

    const MS: i64 = 1_000_000;

    fn at(seconds: f64) -> Ns {
        (seconds * 1e9) as Ns
    }

    /// Blocks of 5 ms for 20 s on a way of 1 ms. Nothing comes for `dead_ms` after 5 s and
    /// after 10 s, and then all of it; from 10 s on the way takes `more_ms` longer.
    fn dead_twice(dead_ns: i64, dead_ms: i64, more_ms: i64) -> Learned {
        let mut l = Learned::new(LearnSettings {
            dead_ns,
            ..LearnSettings::default()
        });
        let mut now = 0;
        for due in (0..20_000).step_by(5) {
            let dead = [5_000, 10_000].map(|from| (from, from + dead_ms));
            let held = dead.iter().find(|(from, to)| (*from..*to).contains(&due));
            let way = if due >= 10_000 { 1 + more_ms } else { 1 };
            let comes = held.map_or(due + way, |(_, to)| (due + way).max(*to));
            now = Ns::from(comes * MS).max(now);
            l.came((now - Ns::from(due * MS)) as i64, now);
        }
        l
    }

    /// What a dead network held up is counted and not learned, however often. Where that is
    /// turned off it is learned, and so are shorter hold-ups, and a way that is longer from
    /// then on.
    #[test]
    fn a_dead_moment_is_not_learned() {
        let default = LearnSettings::default().dead_ns;
        let need = |l: &mut Learned| l.need(at(20.0));
        let mut l = dead_twice(default, 700, 0);
        assert_eq!(need(&mut l), MS);
        assert_eq!(l.dead_moments().count, 2);
        let longest = l.dead_moments().longest_ns;
        assert!((700 * MS..=705 * MS).contains(&longest), "{longest}");
        let mut off = dead_twice(0, 700, 0);
        assert_eq!(need(&mut off), 700 * MS);
        assert_eq!(off.dead_moments(), DeadMoments::default());
        let mut short = dead_twice(default, 150, 0);
        assert_eq!(need(&mut short), 150 * MS);
        assert_eq!(short.dead_moments().count, 0);
        let mut longer = dead_twice(default, 700, 30);
        assert_eq!(need(&mut longer), 31 * MS);
        assert_eq!(longer.dead_moments().count, 2);
        // Told again later from what was kept of those times it is not learned either; and the
        // path forgotten, they stay counted.
        l.forget();
        l.note(650 * MS, at(5.71));
        l.note(650 * MS, at(10.71));
        l.note(3 * MS, at(12.0));
        l.note(3 * MS, at(14.0));
        assert_eq!((l.need(at(20.0)), l.dead_moments().count), (3 * MS, 2));
    }

    #[test]
    fn a_delay_is_the_sum_of_its_parts() {
        let d = Delay::none()
            .with(Part::Source, 1_333_333)
            .with(Part::Block, 666_667)
            .with(Part::Output, 2 * MS)
            .with(Part::Safety, MS / 2)
            .with(Part::Block, -5);
        assert_eq!(d.total_ns(), 4_500_000);
        assert_eq!(d.samples(48_000), 216);
        assert_eq!(d.part(Part::Block), 666_667);
        assert_eq!(d.part(Part::Network), 0);
        assert_eq!(d.set(Part::Block, MS).total_ns(), 4_833_333);
        let sum: i64 = PARTS.iter().map(|p| d.part(*p)).sum();
        assert_eq!(sum, d.total_ns());
        let longer = Delay::none().with(Part::Network, 30 * MS);
        assert_eq!(d.longer(longer), longer);
        assert_eq!(longer.longer(d), longer);
        assert_eq!(Part::Network.name(), "network");
    }

    #[test]
    fn one_late_second_raises_nothing_and_two_do() {
        let mut l = Learned::new(LearnSettings::default());
        // Ten quiet seconds: half a millisecond at most.
        for s in 0..10 {
            for i in 0..100 {
                l.note(MS / 2 - i, at(s as f64 + i as f64 / 100.0));
            }
        }
        assert_eq!(l.need(at(10.0)), MS / 2);
        // One second with a 40 ms arrival.
        l.note(40 * MS, at(10.5));
        assert_eq!(l.need(at(11.0)), MS / 2);
        assert_eq!(l.worst(), 40 * MS);
        // A second one, of 25 ms: now the path has been late twice, and 25 is covered.
        l.note(25 * MS, at(60.2));
        assert_eq!(l.need(at(61.0)), 25 * MS);
        // A third, of 30: the two worst are 40 and 30.
        l.note(30 * MS, at(61.5));
        assert_eq!(l.need(at(62.0)), 30 * MS);
    }

    /// What was late while the program was starting is waited for until ten seconds after the
    /// first arrival; then that is said, once, so that nobody holds it. What is late twice
    /// after that is learned as ever, and so is the start of a path begun anew later. With
    /// nothing on trial it stays.
    #[test]
    fn what_was_late_at_the_start_is_on_trial() {
        let trial = Learned::new(LearnSettings::default().just_started());
        let plain = Learned::new(LearnSettings::default());
        for (mut l, after) in [(trial, MS), (plain, 48 * MS)] {
            for s in 0..60 {
                let late = if s == 0 || s == 2 { 48 * MS } else { MS };
                l.note(late, at(s as f64 + 0.5));
                let over = l.start_over();
                assert_eq!(over, s == 10 && after == MS, "second {s}");
                if s >= 2 {
                    let want = if s < 10 { 48 * MS } else { after };
                    assert_eq!(l.need(at(s as f64 + 0.6)), want, "second {s}");
                }
            }
            l.note(60 * MS, at(70.5));
            assert_eq!(l.need(at(70.6)), after);
            l.note(60 * MS, at(80.5));
            assert_eq!(l.need(at(80.6)), 60 * MS);
            l.forget();
            for s in 100..120 {
                let late = if s == 100 || s == 102 { 48 * MS } else { MS };
                l.note(late, at(s as f64 + 0.5));
                assert!(!l.start_over(), "second {s}");
            }
            assert_eq!(
                l.need(at(120.0)),
                48 * MS,
                "the program had started long before"
            );
        }
    }

    /// The machine is busy for the first 22 seconds of a start, and all its sound late. That is
    /// waited for as long as it lasts, and seven calm seconds later it is let go of, once. Where
    /// it comes back every ten seconds it is soon kept, and so is what was late after the first
    /// minute.
    #[test]
    fn a_start_on_a_busy_machine_is_not_remembered() {
        let run = |late: &dyn Fn(i64) -> bool, seconds: i64| {
            let mut l = Learned::new(LearnSettings::default().just_started());
            let (mut over, mut needs) = (Vec::new(), Vec::new());
            for s in 0..seconds {
                let ns = if late(s) { 150 * MS } else { MS };
                l.note(ns, at(s as f64 + 0.5));
                if l.start_over() {
                    over.push(s);
                }
                needs.push(l.need(at(s as f64 + 0.6)));
            }
            (over, needs)
        };
        let (over, needs) = run(&|s| s < 22, 120);
        assert_eq!(over, [29]);
        assert!(needs[2..29].iter().all(|ns| *ns == 150 * MS), "{needs:?}");
        assert!(needs[29..].iter().all(|ns| *ns == MS), "{needs:?}");
        let (over, needs) = run(&|s| s % 10 == 0, 120);
        assert!(over.len() <= 2, "{over:?}");
        assert!(needs[50..].iter().all(|ns| *ns == 150 * MS), "{needs:?}");
        let (over, needs) = run(&|s| s < 22 || s == 65 || s == 70, 200);
        assert_eq!(over, [29]);
        assert!(needs[70..].iter().all(|ns| *ns == 150 * MS), "{needs:?}");
    }

    /// Blocks come 130 ms late for ten seconds, and `own` of that they lay in this program. It
    /// is all waited for while it lasts; a minute later only the network's part still is, and
    /// none where most of it was the program's.
    #[test]
    fn what_a_program_is_late_by_itself_is_soon_forgotten() {
        for (own, after) in [(120, 1), (30, 100), (1, 130)] {
            let mut l = Learned::new(LearnSettings::default());
            for s in 0..90 {
                let (late, own) = if s < 10 { (130, own) } else { (1, 0) };
                l.came_from(late * MS, own * MS, at(s as f64 + 0.5));
                if s == 5 {
                    assert_eq!(l.need(at(5.6)), 130 * MS, "{own} ms");
                }
            }
            assert_eq!(l.need(at(90.0)), after * MS, "{own} ms");
        }
    }

    /// A source is short of processor from the tenth second to the 22nd. It says so of what it
    /// sends 10 ms late or more, not of the 9 ms before and between. None of it is learned as
    /// the network's, and what the first seconds raised is let go of. The same lateness of a
    /// source that says nothing is learned as ever.
    #[test]
    fn what_a_source_is_late_by_itself_is_not_the_networks() {
        let run = |says: bool| {
            let mut l = Learned::new(LearnSettings::default());
            let mut over = Vec::new();
            for s in 0..40 {
                let when = |part: f64| at(s as f64 + part);
                l.came(2 * MS, when(0.1));
                if (10..22).contains(&s) {
                    l.came(9 * MS, when(0.3));
                }
                if s == 12 {
                    assert_eq!(l.need(when(0.4)), 9 * MS);
                }
                if (12..22).contains(&s) {
                    let late = (5 + s * 7 % 26) * MS;
                    if says {
                        assert!(l.sent_late(late, when(0.6)));
                    } else {
                        l.came(late, when(0.6));
                    }
                }
                if l.start_over() {
                    over.push(s);
                }
            }
            (l.need(at(39.9)), over)
        };
        assert_eq!(run(true), (2 * MS, vec![12]));
        assert_eq!(run(false), (25 * MS, vec![]));
    }

    /// What was needed before a source was late itself is needed while it is, too, and for a
    /// while after it: also where that was learned in the last seconds before its first late
    /// block, and only then, and beside what was late by the source then.
    #[test]
    fn a_source_that_is_late_itself_takes_nothing_from_the_network() {
        const NEED: i64 = 2_500_000;
        for soon in [false, true] {
            let mut l = Learned::new(LearnSettings::default());
            let mut needs = Vec::new();
            for s in 0..130 {
                let when = |part: f64| at(s as f64 + part);
                // (From the 61st second on the network is better than it was.)
                l.came(
                    if (7..60).contains(&s) {
                        NEED
                    } else {
                        1_800_000
                    },
                    when(0.1),
                );
                if soon && (10..13).contains(&s) {
                    l.came(9 * MS, when(0.3));
                }
                if (12..24).contains(&s) {
                    assert!(l.sent_late(25 * MS, when(0.6)));
                    l.came(6 * MS, when(0.7));
                }
                needs.push(l.own_need(when(0.9)));
            }
            assert!(needs[10..].iter().all(|ns| *ns >= NEED), "{needs:?}");
            assert!(needs[12..].iter().all(|ns| *ns == NEED), "{needs:?}");
        }
        // (By itself it would be less: the seconds it rested on have left the window.)
        let mut l = Learned::new(LearnSettings {
            window_s: 20,
            ..LearnSettings::default()
        });
        for s in 0..90 {
            l.came(if s < 10 { NEED } else { MS }, at(s as f64 + 0.1));
            if s == 10 {
                l.sent_late(25 * MS, at(10.6));
            }
            let want = if s <= 70 { NEED } else { MS };
            assert_eq!(l.own_need(at(s as f64 + 0.9)), want, "second {s}");
        }
    }

    /// While a source is late itself, a network that is late by more than that is learned all
    /// the same, less what may be the source's; some seconds later all of it again.
    #[test]
    fn a_network_that_is_late_beside_its_source_is_learned() {
        let mut l = Learned::new(LearnSettings::default());
        for s in 0..10 {
            l.came(MS, at(s as f64 + 0.5));
        }
        assert!(l.sent_late(12 * MS, at(10.5)));
        l.came(40 * MS, at(11.5));
        assert_eq!(l.need(at(11.6)), MS);
        l.came(40 * MS, at(13.5));
        assert_eq!(l.need(at(13.6)), 30 * MS);
        l.came(40 * MS, at(17.5));
        l.came(40 * MS, at(19.5));
        assert_eq!(l.need(at(19.6)), 40 * MS);
    }

    /// Asked for its last ten seconds only, a path forgets what was late before them, and says
    /// so once. Where those ask for as much nothing is forgotten.
    #[test]
    fn a_path_asked_for_its_last_seconds_forgets_the_rest() {
        let mut l = Learned::new(LearnSettings::default());
        for s in 0..30 {
            let late = if s < 10 { 150 * MS } else { MS };
            l.note(late, at(s as f64 + 0.5));
        }
        l.start_over();
        assert!(!l.only_since(at(5.0)));
        assert_eq!((l.need(at(29.8)), l.start_over()), (150 * MS, false));
        assert!(l.only_since(at(20.0)));
        assert_eq!((l.need(at(29.8)), l.start_over()), (MS, true));
        assert!(!l.only_since(at(20.0)));
        assert!(!l.start_over());
    }

    /// For a source without numbers the first late second is covered at once, for a minute;
    /// one so late that it was a pause isn't; and what was late twice stays for the window.
    #[test]
    fn one_late_second_of_a_counted_source_counts_for_a_while() {
        let settings = LearnSettings::default().of_counted();
        let first = i64::from(settings.first_seconds);
        let mut l = Learned::new(settings);
        assert_eq!(l.need(at(0.0)), settings.first_ns);
        for s in 0..first {
            l.note(MS, at(s as f64 + 0.5));
        }
        assert_eq!(l.need(at(first as f64 - 0.4)), MS);
        l.note(25 * MS, at(100.5));
        for s in 100..300 {
            l.note(MS, at(s as f64 + 0.6));
            let want = if s < 160 { 25 * MS } else { MS };
            assert_eq!(l.need(at(s as f64 + 0.7)), want, "second {s}");
        }
        l.note(300 * MS, at(300.5));
        assert_eq!(l.need(at(300.6)), 25 * MS, "late twice by now");
        let mut pause = Learned::new(settings);
        for s in 0..first {
            pause.note(MS, at(s as f64 + 0.5));
        }
        pause.note(300 * MS, at(100.5));
        assert_eq!(pause.need(at(100.6)), MS);
        l.note(25 * MS, at(400.5));
        assert_eq!(l.need(at(600.0)), 25 * MS);
    }

    #[test]
    fn two_late_arrivals_in_one_second_are_one_late_second() {
        let mut l = Learned::new(LearnSettings::default());
        for s in 0..5 {
            l.note(MS, at(s as f64 + 0.1));
        }
        l.note(40 * MS, at(5.1));
        l.note(40 * MS, at(5.6));
        assert_eq!(l.need(at(6.0)), MS);
    }

    #[test]
    fn a_path_that_has_just_begun_is_allowed_something_until_enough_is_seen() {
        let mut l = Learned::new(LearnSettings::default());
        assert_eq!(l.need(at(0.0)), 2 * MS);
        for s in 0..4 {
            l.note(MS / 2, at(s as f64 + 0.1));
            assert_eq!(l.need(at(s as f64 + 0.2)), 2 * MS);
        }
        // A path that needs more gets more from the start.
        l.note(7 * MS, at(3.3));
        l.note(7 * MS, at(3.4));
        assert_eq!(l.need(at(3.5)), 2 * MS, "one late second raises nothing");
        // The fifth second: from here on what was learned.
        l.note(MS / 2, at(4.1));
        assert_eq!(l.need(at(4.2)), MS / 2);
    }

    /// With a ceiling no more is allowed than it, however late sound keeps arriving;
    /// under it, and with it taken away, what was learned.
    #[test]
    fn with_a_ceiling_no_more_is_allowed_than_it() {
        let settings = LearnSettings {
            first_ns: 0,
            first_seconds: 0,
            wait: NetWait::Ceiling(20 * MS),
            ..LearnSettings::default()
        };
        let mut l = Learned::new(settings);
        for s in 0..10 {
            l.note(3 * MS, at(s as f64 + 0.5));
        }
        assert_eq!(l.need(at(9.6)), 3 * MS);
        l.note(50 * MS, at(12.5));
        l.note(50 * MS, at(15.5));
        assert_eq!(l.need(at(15.6)), 20 * MS);
        assert_eq!(l.own_need(at(15.6)), 50 * MS, "what it would take");
        l.set(
            LearnSettings {
                wait: NetWait::Auto,
                ..settings
            },
            at(15.7),
        );
        assert_eq!(l.need(at(15.8)), 50 * MS);
        // At the start too, where a first allowance holds.
        let mut young = Learned::new(LearnSettings {
            wait: NetWait::Ceiling(MS),
            ..LearnSettings::default()
        });
        assert_eq!(young.need(at(0.0)), MS);
    }

    /// A fixed figure holds from before the first arrival on: no first allowance, no late
    /// second, nothing remembered moves it either way. What would be needed is learned all
    /// the same, and counts as soon as nothing is set.
    #[test]
    fn a_fixed_wait_never_moves_and_the_learning_goes_on() {
        let settings = LearnSettings {
            first_ns: 30 * MS,
            wait: NetWait::Fixed(8 * MS),
            ..LearnSettings::default()
        };
        let mut l = Learned::new(settings);
        assert_eq!(l.need(at(0.0)), 8 * MS);
        assert_eq!(l.own_need(at(0.0)), 30 * MS, "the first allowance");
        let before = Remembered {
            late_ns: 90 * MS,
            age_ns: 0,
        };
        assert!(l.remember(before, at(0.0)));
        assert_eq!(l.need(at(0.1)), 8 * MS);
        l.forget();
        // A quiet path, then one that is late again and again.
        for s in 0..10 {
            l.note(MS, at(f64::from(s) + 0.5));
            assert_eq!(l.need(at(f64::from(s) + 0.6)), 8 * MS);
        }
        assert_eq!(l.own_need(at(9.6)), MS);
        for s in [12.5, 15.5, 18.5] {
            l.note(50 * MS, at(s));
            assert_eq!(l.need(at(s + 0.1)), 8 * MS);
        }
        assert_eq!(l.own_need(at(18.7)), 50 * MS);
        assert_eq!(l.learned().map(|r| r.late_ns), Some(50 * MS));
        let wait = NetWait::Auto;
        l.set(LearnSettings { wait, ..settings }, at(18.8));
        assert_eq!(l.need(at(18.9)), 50 * MS);
    }

    /// A source without numbers has its own way of learning, and the same setting.
    /// A wait set too short is told with both figures, and never as if it were enough.
    #[test]
    fn a_wait_that_is_too_short_is_told_with_what_it_takes() {
        assert_eq!(too_short_ms(5 * MS, 18 * MS), Some((5.0, 18.0)));
        assert_eq!(too_short_ms(5 * MS, 5 * MS + 1), Some((5.0, 5.1)));
        assert_eq!(too_short_ms(0, 18_340_000), Some((0.0, 18.4)));
        assert_eq!(too_short_ms(5 * MS, 5 * MS), None);
        assert_eq!(too_short_ms(20 * MS, 18 * MS), None);
        // As long as was learned is never too short.
        let need = 18 * MS;
        assert_eq!(too_short_ms(NetWait::Auto.allowed(need), need), None);
        let ceiling = NetWait::Ceiling(5 * MS).allowed(need);
        assert_eq!(too_short_ms(ceiling, need), Some((5.0, 18.0)));
    }

    #[test]
    fn a_counted_source_obeys_the_wait() {
        for (wait, need) in [
            (NetWait::Auto, 40 * MS),
            (NetWait::Ceiling(15 * MS), 15 * MS),
            (NetWait::Fixed(3 * MS), 3 * MS),
            (NetWait::Fixed(0), 0),
        ] {
            let settings = LearnSettings {
                wait,
                ..LearnSettings::default()
            };
            let mut l = Learned::new(settings.of_counted());
            l.note(40 * MS, at(0.5));
            assert_eq!(l.need(at(0.6)), need, "{wait:?}");
            assert_eq!(l.own_need(at(0.6)), 40 * MS, "{wait:?}");
        }
    }

    /// The setting's two halves: every mode by its name, the figure within its limits, and
    /// a refusal that says what is possible.
    #[test]
    fn the_wait_is_made_of_a_mode_and_a_figure() {
        for mode in NetWait::MODES {
            assert_eq!(NetWait::of(mode, 5).unwrap().name(), mode);
        }
        assert_eq!(NetWait::of("auto", 5), Ok(NetWait::Auto));
        assert_eq!(NetWait::of("ceiling", 5), Ok(NetWait::Ceiling(5 * MS)));
        assert_eq!(NetWait::of("fixed", 0), Ok(NetWait::Fixed(0)));
        let most = NetWait::MOST_MS;
        assert!(NetWait::of("fixed", most).is_ok());
        assert_eq!(
            NetWait::of("fixed", most + 1),
            Err(format!("net_wait_ms: 0 to {most} ms"))
        );
        let e = NetWait::of("always", 5).unwrap_err();
        assert!(NetWait::MODES.iter().all(|m| e.contains(m)), "{e}");
    }

    #[test]
    fn at_the_start_the_largest_so_far_is_needed() {
        let mut l = Learned::new(LearnSettings {
            first_ns: 0,
            ..LearnSettings::default()
        });
        assert_eq!(l.need(at(0.0)), 0);
        l.note(3 * MS, at(0.2));
        assert_eq!(l.need(at(0.3)), 3 * MS);
        l.note(MS, at(1.2));
        // Two seconds seen: the second largest.
        assert_eq!(l.need(at(1.3)), MS);
    }

    /// One late moment that falls across the edge of a second raises nothing, however
    /// late; the same lateness a few seconds later does.
    #[test]
    fn one_late_moment_across_two_seconds_counts_once() {
        let mut l = Learned::new(LearnSettings {
            first_ns: 0,
            first_seconds: 0,
            ..LearnSettings::default()
        });
        for s in 0..10 {
            l.note(MS, at(s as f64 + 0.5));
        }
        // (Also at the very start: the first two seconds.)
        let mut young = l.clone();
        young.forget();
        young.note(40 * MS, at(100.98));
        young.note(38 * MS, at(101.01));
        assert_eq!(young.need(at(101.1)), 38 * MS);
        young.note(MS, at(102.5));
        assert_eq!(young.need(at(102.6)), MS);
        l.note(40 * MS, at(10.98));
        l.note(38 * MS, at(11.01));
        for s in 11..20 {
            l.note(MS, at(s as f64 + 0.5));
            assert_eq!(l.need(at(s as f64 + 0.6)), MS, "second {s}");
        }
        l.note(30 * MS, at(20.5));
        assert_eq!(l.need(at(20.6)), 30 * MS);
    }

    #[test]
    fn what_was_late_is_forgotten_after_the_window() {
        let mut l = Learned::new(LearnSettings {
            window_s: 60,
            late_seconds: 2,
            first_ns: 0,
            first_seconds: 0,
            ..LearnSettings::default()
        });
        l.note(20 * MS, at(1.0));
        l.note(20 * MS, at(3.0));
        for s in 4..200 {
            l.note(MS, at(s as f64));
            let need = l.need(at(s as f64 + 0.5));
            // The first late second leaves at 61, and then one alone raises nothing.
            let want = if s < 61 { 20 * MS } else { MS };
            assert_eq!(need, want, "second {s}");
        }
        assert!(l.seconds() <= 60);
        l.forget();
        assert_eq!((l.need(at(200.0)), l.seconds()), (0, 0));
    }

    /// A path that begins with what it needed before needs that from its first moment on,
    /// with nothing seen yet. The network is better now: once the remembered lateness is
    /// as old as the window is long, only what was seen since counts.
    #[test]
    fn a_remembered_need_counts_at_once_and_falls_away_with_the_window() {
        let mut l = Learned::new(LearnSettings::default());
        let before = Remembered {
            late_ns: 12 * MS,
            age_ns: 100_000 * MS,
        };
        assert!(l.remember(before, at(50.0)));
        assert_eq!(l.need(at(50.0)), 12 * MS);
        for s in 50..1_000 {
            l.note(MS, at(s as f64 + 0.5));
            // Seen 100 s before second 50, and remembered for 900.
            let want = if s < 850 { 12 * MS } else { MS };
            assert_eq!(l.need(at(s as f64 + 0.6)), want, "second {s}");
        }
    }

    /// What is as old as the window, or older, is not taken: the path begins as a new one.
    #[test]
    fn a_need_remembered_from_before_the_window_is_ignored() {
        let mut l = Learned::new(LearnSettings::default());
        let of = |age_s: i64| Remembered {
            late_ns: 12 * MS,
            age_ns: age_s * 1_000 * MS,
        };
        assert!(!l.remember(of(900), at(5.0)));
        assert!(!l.remember(of(i64::MAX / (1_000 * MS)), at(5.0)));
        assert_eq!(l.need(at(5.0)), 2 * MS);
        assert_eq!(l.learned(), None);
        assert!(l.remember(of(899), at(5.0)));
        assert_eq!(l.need(at(5.9)), 12 * MS);
        assert_eq!(l.need(at(6.0)), 2 * MS, "over with the next second");
    }

    /// A remembered need holds no larger one back: the first late second counts at once,
    /// as on a path nothing is known of, and later ones by the usual rule.
    #[test]
    fn a_worse_network_raises_a_remembered_need_at_once() {
        let mut l = Learned::new(LearnSettings::default());
        let before = Remembered {
            late_ns: 12 * MS,
            age_ns: 0,
        };
        assert!(l.remember(before, at(0.0)));
        l.note(60 * MS, at(0.2));
        assert_eq!(l.need(at(0.3)), 60 * MS);
        // One late second alone: back to what is remembered, not to less.
        l.note(MS, at(1.2));
        assert_eq!(l.need(at(1.3)), 12 * MS);
        l.note(50 * MS, at(3.2));
        assert_eq!(l.need(at(3.3)), 50 * MS);
        l.forget();
        assert_eq!(l.need(at(3.4)), 2 * MS, "another path: nothing remembered");
    }

    /// What there is to remember is the lateness the need rests on and how old it is:
    /// nothing while little was seen, what was remembered before while nothing seen
    /// is later than that, and given to another it makes the same need.
    #[test]
    fn what_was_learned_can_be_remembered() {
        let mut l = Learned::new(LearnSettings::default());
        for s in 0..10 {
            assert_eq!(l.learned().is_some(), s >= 5, "second {s}");
            let late = match s {
                3 => 20 * MS,
                6 => 25 * MS,
                _ => MS,
            };
            l.note(late, at(s as f64 + 0.5));
        }
        let found = l.learned().expect("enough was seen");
        let want = Remembered {
            late_ns: 20 * MS,
            age_ns: 6_000 * MS,
        };
        assert_eq!(found, want);
        // Another run, on a clock that starts elsewhere and is then changed for a third.
        let mut next = Learned::new(LearnSettings::default());
        assert!(next.remember(found, at(70_000.0)));
        next.another_clock(at(5.0));
        assert_eq!(next.need(at(5.0)), l.need(at(9.9)));
        assert_eq!(next.learned(), None, "nothing has arrived yet");
        next.note(MS, at(7.0));
        let older = Remembered {
            age_ns: 8_000 * MS,
            ..want
        };
        assert_eq!(next.learned(), Some(older));
        // Later sound than that takes its place.
        for s in 8..20 {
            next.note(30 * MS, at(s as f64));
        }
        assert_eq!(next.learned().map(|r| r.late_ns), Some(30 * MS));
        assert_eq!(next.clone().learned(), next.learned());
    }

    #[test]
    fn an_arrival_is_late_by_what_its_account_does_not_explain() {
        let mut l = Learned::new(LearnSettings::default());
        // A block taken from second 100 on; its source's block and a stage added 2 ms.
        let account = Account::taken(100 * 48_000, 48_000, Clock::Site(1)).after(2_000_000);
        // Here the moment it could be: not late.
        assert_eq!(l.arrived(&account, at(100.0) + 2_000_000), 0);
        // 700 µs later than that.
        assert_eq!(l.arrived(&account, at(100.0) + 2_700_000), 700_000);
        // Early (a clock a little off) is not less than nothing.
        assert_eq!(l.arrived(&account, at(100.0)), 0);
    }

    #[test]
    fn other_settings_ask_for_more_or_fewer_late_seconds() {
        let mut one = Learned::new(LearnSettings {
            window_s: 900,
            late_seconds: 1,
            first_ns: 0,
            first_seconds: 0,
            ..LearnSettings::default()
        });
        let mut three = Learned::new(LearnSettings {
            window_s: 900,
            late_seconds: 3,
            first_ns: 0,
            first_seconds: 0,
            ..LearnSettings::default()
        });
        for (s, late) in [(0, 1), (1, 1), (2, 1), (4, 9), (6, 7), (8, 5)] {
            one.note(late * MS, at(s as f64));
            three.note(late * MS, at(s as f64));
        }
        assert_eq!(one.need(at(9.0)), 9 * MS);
        assert_eq!(three.need(at(9.0)), 5 * MS);
        three.set(LearnSettings::default(), at(6.0));
        assert_eq!(three.need(at(6.0)), 7 * MS);
    }

    #[test]
    fn a_need_that_comes_and_goes_costs_one_rise_and_then_none() {
        // Wanted: 5 ms, and for one second in every ten 6 ms.
        let mut h = Held::new(HoldSettings::default());
        let mut lowest = i64::MAX;
        for tenth in 0..36_000 {
            let wanted = if tenth % 100 < 10 { 6 * MS } else { 5 * MS };
            let now = h.follow(wanted, at(tenth as f64 / 10.0));
            if tenth >= 100 {
                lowest = lowest.min(now);
            }
        }
        assert_eq!(h.rises(), 0);
        assert_eq!(lowest, 6 * MS);

        // One second in every two minutes: longer than is remembered at first. It falls
        // and rises a few times, each time remembered for twice as long, and then stays.
        let mut h = Held::new(HoldSettings::default());
        let mut late_rises = 0;
        for tenth in 0..72_000 {
            let wanted = if tenth % 1_200 < 10 { 6 * MS } else { 5 * MS };
            h.follow(wanted, at(tenth as f64 / 10.0));
            if tenth == 36_000 {
                late_rises = h.rises();
            }
        }
        assert!((1..=4).contains(&late_rises), "{late_rises}");
        assert_eq!(h.rises(), late_rises);

        // A need that is gone for good is let go of, after the time it is remembered for.
        let mut h = Held::new(HoldSettings::default());
        h.follow(9 * MS, at(0.0));
        for tenth in 1..=600 {
            let now = h.follow(5 * MS, at(tenth as f64 / 10.0));
            match tenth {
                1..=200 => assert_eq!(now, 9 * MS, "{tenth}"),
                // (Down to within the slack.)
                480.. => assert!((5 * MS..=5 * MS + 250_000).contains(&now), "{tenth}: {now}"),
                _ => {}
            }
        }
    }

    /// The lateness of a path's first two seconds is waited for, for want of anything else.
    /// When two more have come without it, that is said, once: the delay need not be held.
    /// Not where the first seconds were no later than the rest or it comes again, and not
    /// where a single late second is covered for a while.
    #[test]
    fn what_only_the_first_moments_asked_for_is_said_once() {
        let over = |settings: LearnSettings, late_ms: [i64; 6]| {
            let mut l = Learned::new(settings);
            let mut said = Vec::new();
            for (s, late) in late_ms.into_iter().enumerate() {
                l.note(late * MS, at(s as f64));
                if s == 1 {
                    // (What they ask for, whatever is allowed.)
                    assert!(l.own_need(at(1.0)) >= late_ms[0].min(late_ms[1]) * MS);
                }
                if l.start_over() {
                    said.push(s);
                }
            }
            said
        };
        let usual = LearnSettings::default();
        assert_eq!(over(usual, [30, 30, 1, 1, 1, 1]), [3]);
        assert_eq!(over(usual, [30, 1, 1, 1, 30, 1]), [2]);
        assert_eq!(over(usual, [2, 3, 1, 1, 1, 1]), [], "hardly less");
        assert_eq!(over(usual, [30, 30, 30, 1, 1, 1]), [], "late twice");
        assert_eq!(over(usual, [1, 1, 1, 30, 1, 1]), [], "not at the start");
        assert_eq!(over(usual.of_counted(), [30, 30, 1, 1, 1, 1]), []);
        // (So late that it was a pause, which none covers.)
        assert_eq!(over(usual.of_counted(), [80, 80, 1, 1, 1, 1]), [3]);
        let fixed = LearnSettings {
            wait: NetWait::Fixed(5 * MS),
            ..usual
        };
        assert_eq!(over(fixed, [30, 30, 1, 1, 1, 1]), [], "never waited for");
    }

    /// All sound is later by a known step: the need is that much more at once, and what was
    /// seen goes on counting, with what was remembered.
    #[test]
    fn a_known_step_moves_all_that_was_learned() {
        let mut learned = Learned::new(LearnSettings {
            first_ns: 0,
            ..LearnSettings::default()
        });
        for (second, late) in [(0.0, 3 * MS), (2.0, 7 * MS), (4.0, 6 * MS)] {
            learned.note(late, at(second));
        }
        assert_eq!(learned.need(at(4.0)), 6 * MS);
        learned.all_later_by(10 * MS);
        assert_eq!(learned.need(at(4.0)), 16 * MS);
        learned.note(16 * MS + MS / 2, at(6.0));
        assert_eq!(learned.need(at(6.0)), 16 * MS + MS / 2);
    }

    #[test]
    fn begun_anew_the_delay_is_what_is_wanted_from_then_on() {
        let mut h = Held::new(HoldSettings::default());
        h.follow(500 * MS, at(0.0));
        assert_eq!(h.follow(5 * MS, at(1.0)), 500 * MS, "held");
        h.begin_anew();
        assert_eq!(h.follow(5 * MS, at(1.1)), 5 * MS);
        // And held from there as from a first start.
        assert_eq!(h.follow(4 * MS, at(1.2)), 5 * MS);
        assert_eq!(h.follow(7 * MS, at(1.3)), 7 * MS);
        assert_eq!(h.rises(), 1);
    }

    /// What turned out not to be needed is left at once, but no sooner than 3 s after the last
    /// time, then 6 s. What is only a little too long is not, and neither is a delay that fell
    /// because less is needed.
    #[test]
    fn a_delay_that_was_not_needed_is_left_at_once_now_and_then() {
        let mut h = Held::new(HoldSettings::default());
        h.follow(50 * MS, at(0.0));
        assert!(
            !h.leaves(50 * MS, 10 * MS, at(0.0)),
            "nothing was let go of"
        );
        // `played` until now, `wanted` from here on: whether it is left at `now`.
        let mut then = |anew: bool, played: i64, wanted: i64, now: f64| {
            if anew {
                h.not_needed();
            }
            let delay = h.follow(wanted * MS, at(now));
            h.leaves(played * MS, delay, at(now))
        };
        assert!(!then(true, 12, 10, 1.0), "2 ms too long");
        assert!(!then(false, 50, 10, 1.1), "that is over");
        assert!(then(true, 50, 10, 2.0));
        assert!(!then(false, 50, 10, 2.1), "said once");
        assert!(!then(true, 50, 10, 3.0), "too soon");
        assert!(!then(false, 48, 10, 4.9), "still");
        assert!(then(false, 47, 10, 5.0));
        assert!(!then(true, 50, 10, 10.9), "twice as long now");
        assert!(!then(false, 11, 10, 10.95), "it is there by itself");
        assert!(!then(false, 50, 10, 11.1), "so that is over");
        // A clock that went back: no longer than the rest is waited from there on.
        assert!(!then(true, 50, 10, 3.0));
        assert!(then(false, 50, 10, 15.0));
    }

    /// The sound begins anew: there is nothing left to leave.
    #[test]
    fn begun_anew_no_delay_is_left_at_once() {
        let mut h = Held::new(HoldSettings::default());
        h.follow(50 * MS, at(0.0));
        h.not_needed();
        h.begin_anew();
        let delay = h.follow(10 * MS, at(1.0));
        assert_eq!(delay, 10 * MS);
        assert!(!h.leaves(50 * MS, delay, at(1.0)));
    }

    #[test]
    fn the_delay_in_force_rises_at_once_and_falls_slowly() {
        let mut h = Held::new(HoldSettings {
            hold_ns: 0,
            ..HoldSettings::default()
        });
        assert_eq!(h.follow(5 * MS, at(0.0)), 5 * MS);
        assert_eq!(h.rises(), 0);
        // A rise is taken at once and counted.
        assert_eq!(h.follow(12 * MS, at(1.0)), 12 * MS);
        assert_eq!(h.rises(), 1);
        // A fall of less than the slack moves nothing.
        assert_eq!(h.follow(12 * MS - 200_000, at(2.0)), 12 * MS);
        // A real fall goes at 1 ms a second.
        assert_eq!(h.follow(5 * MS, at(3.0)), 11 * MS);
        assert_eq!(h.follow(5 * MS, at(3.5)), 10 * MS + MS / 2);
        assert_eq!(h.follow(5 * MS, at(60.0)), 5 * MS);
        assert_eq!(h.ns(), 5 * MS);
        // Time that goes back moves nothing.
        assert_eq!(h.follow(MS, at(59.0)), 5 * MS);
        assert_eq!(h.rises(), 1);
    }

    /// The time from the start of a clock to another's, taken for a lateness and for a
    /// delay: neither is learned or gone to, whatever was there before.
    #[test]
    fn a_time_of_another_clock_is_no_delay() {
        const YEARS: i64 = 1_798_245_272_441_330_000;
        for before in [0, 10] {
            let mut l = Learned::new(LearnSettings::default());
            let mut h = Held::new(HoldSettings::default());
            for s in 0..before {
                l.note(MS, at(s as f64));
                h.follow(20 * MS, at(s as f64));
            }
            let (need, held) = (l.own_need(at(10.0)), h.ns());
            l.note(YEARS, at(10.0));
            assert_eq!(l.own_need(at(10.0)), need, "after {before} s");
            assert_eq!(h.follow(YEARS, at(10.0)), held, "after {before} s");
            assert_eq!(h.follow(20 * MS, at(10.1)), 20 * MS);
            assert_eq!(h.rises(), 0);
            let known = Remembered {
                late_ns: YEARS,
                age_ns: 0,
            };
            assert!(!l.remember(known, at(10.0)));
        }
    }

    /// A clock that goes back by years: what was late before leaves, and a delay held falls,
    /// as if it had just been wanted.
    #[test]
    fn a_clock_that_goes_back_holds_nothing_for_ever() {
        let far = 1_800_000_000.0;
        let mut l = Learned::new(LearnSettings::default());
        let mut h = Held::new(HoldSettings::default());
        for s in 0..10 {
            l.note(30 * MS, at(far + s as f64));
            h.follow(40 * MS, at(far + s as f64));
        }
        for tenth in 0..1_000 {
            let now = at(100.0 + f64::from(tenth) / 10.0);
            l.note(MS, now);
            h.follow(5 * MS, now);
        }
        assert_eq!(l.need(at(200.0)), MS);
        assert!(h.ns() <= 5 * MS + MS / 4, "{}", h.ns());
    }
}
