//! What the other threads ask of the running desk, and what they see of it.
//!
//! While the clock's thread runs the desk's blocks, it alone has the desk. Another
//! thread that wants it changed, or wants something only the desk knows, makes an
//! [`Ask`] (with all the room its answer needs), posts it, and the clock's thread takes
//! it between two blocks ([`idn_sound::mail`]): the ask comes back filled in, with what
//! it replaced inside it, to be freed by the thread that asked. The clock never waits
//! for a thread that has the desk, because none has.
//!
//! What is only looked at (which channels are in use, what rests, what is learned) is
//! read from a copy the clock's thread fills ([`Seen`]), without asking.
//!
//! While no clock runs the blocks (not started, an export has the desk, it has ended),
//! the thread that asks takes the desk itself, as the only one that wants it then.

use super::*;
use crate::desk::{Inserts, LearnRoom, LearnStrip, Needed, NoRoundTrip, OldHosts, Prepared};
use crate::desk::{Replaced, Rings, Room, Seen, Sleepers, Timeline};
use idn_sound::mail::{Answer, Mail, Refused};
use std::collections::BTreeSet;

/// One thing asked of the desk. What goes in and what comes back are in the same
/// place: the thread that asked reads it there, and frees it.
pub(crate) enum Ask {
    /// New settings in force ([`Desk::set_shared_at`]) from sample `at` of the desk's
    /// timeline (`None`: the next block's first): shared (the sender keeps a hold), whether
    /// they come in slowly, what was made for them ahead; `old`: what they replaced (`None`
    /// while they wait for their sample); `room`: the changes for later samples again, and
    /// what those that waited replaced or left.
    Settings {
        at: Option<i64>,
        room: Room,
        s: Arc<Settings>,
        slow: bool,
        made: Box<Prepared>,
        old: Box<Option<Replaced>>,
    },
    /// What `s` needs made ahead ([`Desk::needed_into`]), and what is in force and waits
    /// ([`Desk::timeline_into`]).
    Needs {
        s: Arc<Settings>,
        needed: Needed,
        timeline: Timeline,
    },
    /// [`Desk::rings_wanted`].
    RingsWanted {
        chains: BTreeMap<u32, u32>,
        rings: Rings,
    },
    /// [`Desk::set_plugins_in`]; `old`: the hosts it had.
    Plugins {
        plugins: Option<Arc<dyn Inserts>>,
        chains: BTreeMap<u32, u32>,
        rings: Rings,
        old: Option<OldHosts>,
    },
    /// [`Desk::set_chains_in`].
    Chains {
        chains: BTreeMap<u32, u32>,
        rings: Rings,
    },
    /// [`Desk::swap_sleepers`]; comes back with those it had.
    Sleepers {
        tails: Sleepers,
        changed: BTreeSet<u32>,
    },
    /// [`Desk::set_on_air`]: comes back as what was on air before.
    OnAir(Option<BTreeSet<String>>),
    /// [`Desk::next_fade`].
    Fade(f32),
    /// Which inputs are routed and which sound ([`Desk::swap_routed`]; `None`: left as it
    /// is, and each comes back as the list it replaced); `before` and `after`: the
    /// channels in use before and after it.
    Routed {
        routed: Option<Vec<bool>>,
        live: Option<Vec<bool>>,
        before: Vec<bool>,
        after: Vec<bool>,
    },
    /// [`Desk::swap_played`]; comes back as the list it replaced.
    Played(Vec<bool>),
    /// [`Desk::reset_loudness`].
    ResetLoudness,
    /// [`Desk::start_round_trip`].
    RoundTrip {
        output: usize,
        input: usize,
        told: Result<(), NoRoundTrip>,
    },
    /// [`Desk::learn_start`].
    LearnStart {
        strip: LearnStrip,
        told: Result<(), &'static str>,
    },
    /// [`Desk::learn_stop_into`].
    LearnStop {
        strip: LearnStrip,
        room: LearnRoom,
        told: Result<(), &'static str>,
    },
    /// [`Desk::learn_cancel`].
    LearnCancel(LearnStrip),
    /// [`Desk::set_analyze`] for channel `ch`; `fresh`: it just joined.
    Analyze {
        ch: usize,
        fresh: bool,
    },
    /// [`Desk::scope_into`].
    Scope {
        ch: usize,
        out: Vec<f32>,
        listened: bool,
    },
    /// The recording that takes the desk's blocks ([`beside`]), a soundcheck, a set list,
    /// the inputs kept live: each comes back as what it replaced.
    Recorder(Option<Arc<crate::record::Intake>>),
    Soundcheck(Option<Box<crate::record::SoundcheckFeed>>),
    Player(Option<Box<crate::player::PlayerFeed>>),
    Live(Vec<bool>),
    /// The feedback watch takes every bus strip's newest frame
    /// ([`crate::feedback::Watch::take_bus`]).
    Buses(Box<crate::feedback::Watch>),
    /// The feedback watch hands its changed notches to the desk
    /// ([`crate::feedback::Watch::apply`]); `moved`: whether any were.
    Notches {
        watch: Box<crate::feedback::Watch>,
        moved: bool,
    },
}

/// The asks on their way to the clock's thread, and back with the number of each (the
/// how-many-th it put in force: [`Shared::seen_asks`] says which of them the copy the
/// others read holds already).
pub(super) type DeskMail = Mail<Ask, (u64, Ask)>;

/// Does what `ask` asks, on the thread that has the desk. Nothing is freed here: what
/// an ask replaces stays in it.
pub(super) fn take(d: &mut Desk, beside: &mut beside::Beside, ask: &mut Ask) {
    use std::mem::swap;
    match ask {
        Ask::Settings {
            at,
            room,
            s,
            slow,
            made,
            old,
        } => {
            // (The boxes go back as they came.)
            let made = std::mem::take(&mut **made);
            **old = d.set_shared_at(*at, s.clone(), *slow, made, room);
        }
        Ask::Needs {
            s,
            needed,
            timeline,
        } => {
            d.needed_into(s, needed);
            d.timeline_into(timeline);
        }
        Ask::RingsWanted { chains, rings } => d.rings_wanted(chains, rings),
        Ask::Plugins {
            plugins,
            chains,
            rings,
            old,
        } => {
            *old = Some(d.set_plugins_in(plugins.take(), std::mem::take(chains), rings));
        }
        Ask::Chains { chains, rings } => d.set_chains_in(std::mem::take(chains), rings),
        Ask::Sleepers { tails, changed } => d.swap_sleepers(tails, changed),
        Ask::OnAir(names) => *names = d.set_on_air(names.take()),
        Ask::Fade(secs) => d.next_fade(*secs),
        Ask::Routed {
            routed,
            live,
            before,
            after,
        } => {
            d.active_into(before);
            d.swap_routed(routed, live);
            d.active_into(after);
        }
        Ask::Played(inputs) => d.swap_played(inputs),
        Ask::ResetLoudness => d.reset_loudness(),
        Ask::RoundTrip {
            output,
            input,
            told,
        } => *told = d.start_round_trip(*output, *input),
        Ask::LearnStart { strip, told } => *told = d.learn_start(*strip),
        Ask::LearnStop { strip, room, told } => *told = d.learn_stop_into(*strip, room),
        Ask::LearnCancel(strip) => d.learn_cancel(*strip),
        Ask::Analyze { ch, fresh } => *fresh = d.set_analyze(Some(*ch)),
        Ask::Scope { ch, out, listened } => *listened = d.scope_into(*ch, out),
        Ask::Recorder(r) => swap(r, &mut beside.recorder),
        Ask::Soundcheck(s) => swap(s, &mut beside.soundcheck),
        Ask::Player(p) => swap(p, &mut beside.player),
        Ask::Live(l) => swap(l, &mut beside.live),
        Ask::Buses(watch) => {
            for k in 0..BUS_STRIPS {
                watch.take_bus(d, k);
            }
        }
        Ask::Notches { watch, moved } => *moved = watch.apply(d),
    }
}

/// The desk as it is now copied for the other threads, if none of them reads the copy
/// at this moment (then at the next look): by the thread that has the desk, which never
/// waits for a reader. `asks`: how many asks the desk has taken. Whether it was copied.
pub(super) fn show(sh: &Shared, d: &Desk, asks: u64) -> bool {
    let Some(mut seen) = sh.seen.try_lock_ok() else {
        return false;
    };
    d.seen_into(&mut seen);
    sh.seen_asks.store(asks, Ordering::Release);
    true
}

/// What the desk shows of itself ([`Seen`]): the copy the clock's thread keeps while it
/// runs the blocks, else looked up now.
pub(super) fn seen(sh: &Shared) -> Seen {
    if !sh.mail.taken() {
        let d = sh.desk.lock_ok();
        // (A clock that began meanwhile fills it as well: the same desk, looked at twice.)
        d.seen_into(&mut sh.seen.lock_ok());
    }
    sh.seen.lock_ok().clone()
}

/// How often a thread that posted an ask looks whether it is answered, and after how
/// long it takes back one the clock has not taken (a clock that stands still: one block
/// is 5 ms at the most).
const MAIL_LOOK: Duration = Duration::from_micros(50);
const MAIL_WAIT: Duration = Duration::from_millis(100);

/// An ask that went with a clock thread that ended while it had it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gone {
    /// Done, but what came back is lost.
    Done,
    /// Not done, or only in part.
    NotDone,
}

/// What a command answers when its ask went with the clock's thread.
pub(super) const CLOCK_ENDED: &str = "the desk's clock stopped and starts again: try again";

impl From<Gone> for String {
    fn from(_: Gone) -> String {
        CLOCK_ENDED.into()
    }
}

/// Asks the desk, and waits for the answer: the ask, filled in.
///
/// While the clock runs its blocks it does what is asked itself, between two of them,
/// and the thread that asks only waits: the clock never waits for a thread that holds
/// the desk. While it runs none, the ask is done from here, the desk held for it. What
/// the others read of the desk ([`seen`]) shows the ask done when this returns.
pub(super) fn ask(sh: &Shared, mut ask: Ask) -> Result<Ask, Gone> {
    let direct = |mut ask: Ask| {
        let mut d = sh.desk.lock_ok();
        take(&mut d, &mut sh.beside.lock_ok(), &mut ask);
        d.seen_into(&mut sh.seen.lock_ok());
        ask
    };
    let ticket = loop {
        match sh.mail.post(ask) {
            Ok(ticket) => break ticket,
            Err(Refused::NotTaken(ask)) => return Ok(direct(ask)),
            // (Another's ask waits to be taken: a block at the most.)
            Err(Refused::Full(back)) => {
                ask = back;
                std::thread::sleep(MAIL_LOOK);
            }
        }
    };
    let since = Instant::now();
    loop {
        match sh.mail.answer(&ticket) {
            Some(Answer::Done((no, ask))) => {
                // Until the copy the others read holds it. (Nearly always at once: the
                // clock copies in the same breath, unless a reader had the copy.)
                let since = Instant::now();
                while sh.seen_asks.load(Ordering::Acquire) < no
                    && sh.mail.taken()
                    && since.elapsed() < MAIL_WAIT
                {
                    std::thread::sleep(MAIL_LOOK);
                }
                return Ok(ask);
            }
            Some(Answer::DoneLost) => return Err(Gone::Done),
            Some(Answer::Lost) => return Err(Gone::NotDone),
            None => {}
        }
        if (!sh.mail.taken() || since.elapsed() > MAIL_WAIT)
            && let Some(ask) = sh.mail.take_back(&ticket)
        {
            return Ok(direct(ask));
        }
        #[cfg(test)]
        if pretend::waited() {
            continue;
        }
        std::thread::sleep(MAIL_LOOK);
    }
}

/// An ask whose answer nobody reads, and that is made again soon anyway (what the
/// routes, the plugins or the switcher say each round): one that went with the clock's
/// thread is let go.
pub(super) fn tell(sh: &Shared, a: Ask) -> Option<Ask> {
    ask(sh, a).ok()
}

/// An ask that has to be done: made again (`make`) for as long as each went, not done, with
/// a clock's thread that ended. What came back is freed here. (It ends: while no clock runs
/// the ask is done from here.)
pub(super) fn put(sh: &Shared, make: impl Fn() -> Ask) {
    while let Err(Gone::NotDone) = ask(sh, make()) {}
}

/// Puts normalised settings in force, from sample `at` of the desk's timeline (`None`: the
/// next block's first), and gives what they replaced, to be freed here. `None`: they wait
/// for their sample, or are in force, but what was replaced went with a clock thread that
/// ended.
///
/// `before`: what was said of the settings as `s` was made from them. Of `s` only what
/// differs from it begins at `at`: the changes that wait for later samples keep theirs, with
/// that in them ([`carried::carried`]).
///
/// What the desk needs for them (suppressors, effect units, delay lines, the outputs' last
/// stages) is asked first and made here: its thread makes and frees nothing.
pub(super) fn put_in_force(
    sh: &Shared,
    at: Option<i64>,
    before: &Settings,
    s: Arc<Settings>,
    slow: bool,
) -> Result<Option<Replaced>, String> {
    loop {
        let (mut made, timeline) = made_for(sh, &s);
        let mut room = Room::default();
        let mut own = s.clone();
        // (Nearly always nothing waits, and `s` is what is put in force.)
        if let Some((first, mut later)) = carried::carried(at, before, &s, &timeline)? {
            own = first;
            // (The last of them is `s`.)
            let last = later.pop();
            for l in later {
                let made = made_for(sh, &l.s).0;
                room.then(l, made);
            }
            if let Some(l) = last {
                room.then(l, made);
            }
            made = made_for(sh, &own).0;
        }
        let a = Ask::Settings {
            at,
            room,
            s: own,
            slow,
            made: Box::new(made),
            old: Box::new(None),
        };
        match ask(sh, a) {
            Ok(Ask::Settings { old, .. }) => return Ok(*old),
            Ok(_) | Err(Gone::Done) => return Ok(None),
            // The clock's thread ended with it in hand, and what was made with it: once
            // more. (It ends, as `put`.)
            Err(Gone::NotDone) => {}
        }
    }
}

/// What the desk needs for `s`, made here, and what is in force on it and waits.
fn made_for(sh: &Shared, s: &Arc<Settings>) -> (Prepared, Timeline) {
    loop {
        let a = Ask::Needs {
            s: s.clone(),
            needed: Needed::with_room(s, sh.said.shape().1),
            timeline: Timeline::default(),
        };
        // (Lost with a clock's thread that ended: only looked at, so asked again.)
        if let Ok(Ask::Needs {
            needed, timeline, ..
        }) = ask(sh, a)
        {
            return (Prepared::make(s, sh.rate, needed), timeline);
        }
    }
}

/// The feedback watch lent to the desk for `what` (made with [`Ask::Buses`] or
/// [`Ask::Notches`]) and taken back. A watch that went with the clock's thread is made
/// anew: what it had found is found again.
pub(super) fn with_watch(
    sh: &Shared,
    slot: &mut Option<Box<crate::feedback::Watch>>,
    what: impl FnOnce(Box<crate::feedback::Watch>) -> Ask,
) -> bool {
    let watch = slot
        .take()
        .unwrap_or_else(|| Box::new(crate::feedback::Watch::new(sh.rate)));
    let (watch, moved) = match ask(sh, what(watch)) {
        Ok(Ask::Buses(watch)) => (watch, false),
        Ok(Ask::Notches { watch, moved }) => (watch, moved),
        _ => (Box::new(crate::feedback::Watch::new(sh.rate)), false),
    };
    *slot = Some(watch);
    moved
}

/// For the tests: the clock's thread ends (a panic) with an ask in hand, once, before it
/// does it or right after; and how many of those asks its thread began and did.
#[cfg(test)]
#[derive(Default)]
pub(super) struct TestCrash {
    /// The asks meant (others are asked meanwhile).
    of: Option<fn(&Ask) -> bool>,
    /// When it ends: with the ask not done yet (`false`), or done.
    at: Option<bool>,
    pub began: usize,
    pub did: usize,
}

#[cfg(test)]
impl TestCrash {
    pub fn set(sh: &Shared, of: fn(&Ask) -> bool, done: bool) {
        *sh.test_crash.lock_ok() = TestCrash {
            of: Some(of),
            at: Some(done),
            ..TestCrash::default()
        };
    }

    /// On the clock's thread, with `ask` in hand: about to be done, or `done`.
    pub fn look(sh: &Shared, ask: &Ask, done: bool) {
        let mut t = sh.test_crash.lock_ok();
        if !t.of.is_some_and(|of| of(ask)) {
            return;
        }
        if done {
            t.did += 1;
        } else {
            t.began += 1;
        }
        let ends = t.at == Some(done);
        if ends {
            t.at = None;
        }
        drop(t);
        assert!(!ends, "the clock's thread ends here, as the test asks");
    }
}
