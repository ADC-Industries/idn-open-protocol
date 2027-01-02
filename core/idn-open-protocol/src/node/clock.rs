//! The site clock as programs see it (spec/extensions/idn-clock.md §C.3): the machine's
//! IDN Node runs PTP ([`crate::ptp`]) and tells its programs how this machine's monotonic
//! clock maps to site time, in a `<clock>` element when they connect and whenever the
//! mapping moves.
//!
//! ```xml
//! <clock state="slave" locked="true" gm="00-1d-…" offset_ns="-120" delay_ns="35000"
//!        domain="0" ports="319/320"><map mono_ns="…" site_ns="…" rate="1.000012"/></clock>
//! ```
//! `state` is also `master`, `listening`, `faulty`, `off` (no clock at all) or `machine`
//! (no PTP: the machine's own clock, its grandmaster `machine-…`; with `error` when PTP's
//! sockets couldn't be opened).

use crate::ptp::{Mapping, Ns, State, Status, identity_str, mono_ns};
use crate::xml::Element;
use idn_common::sync::RwLockOk as _;
use idn_sound::time::Clock;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};
use std::time::Duration;

/// The clock as a program last heard it from the Node.
#[derive(Debug, Clone, PartialEq)]
pub struct ClockInfo {
    /// `master`, `slave`, `listening`, `faulty`, `off` or `error`.
    pub state: String,
    /// A slave whose offset has been within the limit for 10 s.
    pub locked: bool,
    /// The grandmaster's clock identity, `aa-bb-…`.
    pub grandmaster: String,
    /// The offset from the master the servo sees, ns.
    pub offset_ns: f64,
    /// The path delay to the master, ns.
    pub delay_ns: f64,
    /// Monotonic time to site time.
    pub mapping: Option<Mapping>,
}

/// Whether a clock in `state` (a `<clock>` element's, empty when it says none) runs without the
/// lock it should have: PTP follows another clock, or looks for one. Not one that is off or
/// couldn't start, nor the machine's own or a master, which have nothing to lock to.
pub fn runs_unlocked(state: &str, locked: bool) -> bool {
    !locked && !matches!(state, "" | "off" | "error" | "machine" | "master")
}

impl ClockInfo {
    /// Master, a locked slave, or this machine's own clock (no PTP: programs here share
    /// it), with a mapping: site time can be trusted.
    pub fn usable(&self) -> bool {
        self.mapping.is_some()
            && (self.state == "master"
                || self.state == "machine"
                || (self.state == "slave" && self.locked))
    }

    /// [`usable`](Self::usable), and the site's clock: PTP (master, or a locked slave),
    /// not this machine's own clock given in its place (state `machine`, the Node's clock
    /// off or its PTP unable to run). For what follows the site's time only while there
    /// is one (the switcher's frame clock: its own clock otherwise).
    pub fn site_usable(&self) -> bool {
        self.usable() && self.state != "machine"
    }

    /// How far the mapping's rate (site time per tick of this machine's monotonic clock)
    /// is off 1.0, in parts per million: positive, site time runs faster than the machine's
    /// clock. `None` without a mapping.
    pub fn rate_ppm(&self) -> Option<f64> {
        self.mapping.map(|m| (m.rate - 1.0) * 1e6)
    }

    /// The element for a clock's status (the Node).
    pub fn element(s: &Status, domain: u8, ports: (u16, u16)) -> Element {
        let mut e = Element::new("clock")
            .with_attr("state", s.state.name())
            .with_attr("locked", if s.state.usable() { "true" } else { "false" })
            .with_attr("gm", &identity_str(&s.grandmaster))
            .with_attr("offset_ns", &format!("{:.0}", s.offset_ns))
            .with_attr("delay_ns", &format!("{:.0}", s.delay_ns))
            .with_attr("domain", &domain.to_string())
            .with_attr("ports", &format!("{}/{}", ports.0, ports.1));
        if s.two_domains {
            e = e.with_attr("two_domains", "true");
        }
        if s.state != State::Faulty {
            let m = s.mapping;
            e = e.with_child(
                Element::new("map")
                    .with_attr("mono_ns", &m.mono_ns.to_string())
                    .with_attr("site_ns", &m.site_ns.to_string())
                    .with_attr("rate", &format!("{:.12}", m.rate)),
            );
        }
        e
    }

    /// From a `<clock>` element.
    pub fn from_element(e: &Element) -> ClockInfo {
        // Finite or 0: "NaN" and "inf" parse, and a NaN couldn't go out in JSON and back.
        let num = |k: &str| {
            e.attr(k)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
        };
        let mapping = e.children_named("map").next().and_then(|m| {
            Some(Mapping {
                mono_ns: m.attr("mono_ns")?.parse().ok()?,
                site_ns: m.attr("site_ns")?.parse().ok()?,
                rate: m
                    .attr("rate")?
                    .parse()
                    .ok()
                    .filter(|r: &f64| (0.99..1.01).contains(r))?,
            })
        });
        ClockInfo {
            state: e.attr("state").unwrap_or("").to_owned(),
            locked: e.attr("locked") == Some("true"),
            grandmaster: e.attr("gm").unwrap_or("").to_owned(),
            offset_ns: num("offset_ns"),
            delay_ns: num("delay_ns"),
            mapping,
        }
    }
}

/// The clock as last heard: the Node sends it at least every 10 s.
struct Heard {
    /// As the Node says it; `None` once the Node in this process has stopped.
    info: Option<ClockInfo>,
    used: Option<Used>,
    /// [`Numbers::turned`].
    turned: i64,
}

/// The clock programs go by: the last usable one the Node said. It is held, and runs on by
/// this machine's monotonic clock at the rate it had, while the Node looks for its clock
/// ([`runs_unlocked`]: it was started again, or lost its lock). The mapping it gives
/// meanwhile is not right yet and wanders; and without any, sound that plays would go to
/// another clock and back, and be silent in between. So too while the Node in this process
/// is stopped and started again, for [`LET_GO`].
#[derive(Debug, Clone, PartialEq)]
struct Used {
    mapping: Mapping,
    /// When the Node last said it as usable ([`mono_ns`]).
    at: i64,
    /// [`ClockInfo::site_usable`].
    ptp: bool,
    grandmaster: String,
    /// Not in force from then on ([`mono_ns`]): the Node has stopped. [`FOR_GOOD`]: no end.
    until: i64,
}

/// How long the last mapping is still good for without a Node: a part in a million off is
/// 0.6 ms by then.
pub const LET_GO: Duration = Duration::from_secs(600);

/// [`Used::until`] while there is a Node.
const FOR_GOOD: i64 = i64::MAX;

/// Whether what holds `until` then is over at `now`, which is asked for only where there is
/// an end.
fn over(until: i64, now: impl FnOnce() -> i64) -> bool {
    until != FOR_GOOD && now() >= until
}

impl Heard {
    /// `info`, heard at `at`, after what went before.
    fn after(before: Option<&mut Heard>, info: ClockInfo, at: i64) -> Heard {
        let was = (before.as_deref()).map_or_else(Numbers::default, Numbers::of);
        let used = match info.mapping.filter(|_| info.usable()) {
            Some(mapping) => Some(Used {
                mapping,
                at,
                ptp: info.site_usable(),
                grandmaster: info.grandmaster.clone(),
                until: FOR_GOOD,
            }),
            // (What a Node that stopped had left is this one's to hold, unless it was over.)
            None if runs_unlocked(&info.state, info.locked) => before
                .and_then(|b| b.used.take())
                .filter(|u| !over(u.until, || at))
                .map(|u| Used {
                    until: FOR_GOOD,
                    ..u
                }),
            // None to look for (switched off): nothing holds.
            None => None,
        };
        let mut heard = Heard {
            info: Some(info),
            used,
            turned: 0,
        };
        heard.turned = Numbers::of(&heard).turned_from(&was.in_force(|| at), at);
        heard
    }

    /// The Node stopped at `at`: it says nothing any more, and its last usable clock is in
    /// force for [`LET_GO`] from the first time it is told so (a Node that can't be started
    /// again doesn't make it longer each time).
    fn stopped(&mut self, at: i64) {
        self.info = None;
        if let Some(u) = &mut self.used {
            u.until = u.until.min(at.saturating_add(LET_GO.as_nanos() as i64));
        }
    }

    /// Which clock is gone by at `now` ([`in_use`]).
    fn in_use(&self, now: i64) -> InUse {
        let Some(used) = self.in_force(|| now) else {
            return InUse::None;
        };
        if !used.ptp {
            return InUse::Own;
        }
        let for_ns = now.saturating_sub(used.at);
        let said = self.info.as_ref().is_some_and(ClockInfo::usable) && for_ns < GONE_NS;
        match said {
            true => InUse::Site,
            false => InUse::Held { for_ns },
        }
    }

    /// The clock in force ([`Used`]).
    fn in_force(&self, now: impl FnOnce() -> i64) -> Option<&Used> {
        self.used.as_ref().filter(|u| !over(u.until, now))
    }
}

static HEARD: RwLock<Option<Heard>> = RwLock::new(None);

/// [`HEARD`]'s numbers for the sound's threads, which read them several times a block: a
/// read waits for nobody. (A writer waiting for one slow reader of the lock held up every
/// clock and playout behind it.) Written with `HEARD` held for writing.
static QUICK: Quick = Quick::new();

/// Two copies of the numbers, one read while the other is written.
struct Quick {
    /// The copy to read.
    at: AtomicUsize,
    copies: [Copied; 2],
}

struct Copied {
    /// Odd while it is written.
    turn: AtomicU64,
    words: [AtomicU64; WORDS],
}

const WORDS: usize = 9;

/// What [`Quick`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Numbers {
    /// The mapping programs go by ([`Used`]), if there is one.
    mapping: Option<Mapping>,
    /// When it was last heard as usable.
    at: i64,
    /// [`ClockInfo::site_usable`].
    ptp: bool,
    /// The grandmaster ([`gm_mark`]).
    gm: u64,
    /// [`Used::until`].
    until: i64,
    /// What the time read here jumped back by, in nanoseconds, all the times another clock
    /// took the place of the one before (or of none: this machine's steady clock): with it
    /// added, the time goes on as if there had been no other ([`turned_ns`]).
    turned: i64,
}

impl Numbers {
    fn of(h: &Heard) -> Numbers {
        let none = Numbers {
            turned: h.turned,
            ..Numbers::default()
        };
        h.used.as_ref().map_or(none, |u| Numbers {
            mapping: Some(u.mapping),
            at: u.at,
            ptp: u.ptp,
            gm: gm_mark(&u.grandmaster),
            until: u.until,
            turned: h.turned,
        })
    }

    /// These, or none once they are over.
    fn in_force(self, now: impl FnOnce() -> i64) -> Numbers {
        match self.mapping.is_some() && over(self.until, now) {
            true => {
                let none = Numbers::default();
                let turned = none.turned_from(&self, self.until);
                Numbers { turned, ..none }
            }
            false => self,
        }
    }

    /// The time these show at `mono`: without a mapping, this machine's steady clock's.
    fn time(&self, mono: i64) -> Ns {
        self.mapping.map_or(Ns::from(mono), |m| m.site(mono))
    }

    /// [`Numbers::turned`] for these, which take the place of `was` at `mono`: as it was
    /// where they are the same clock's.
    fn turned_from(&self, was: &Numbers, mono: i64) -> i64 {
        let name = |n: &Numbers| n.sound_clock().map(|c| c.clock);
        if name(self) == name(was) {
            return was.turned;
        }
        let turned = Ns::from(was.turned) + was.time(mono) - self.time(mono);
        turned.clamp(Ns::from(i64::MIN), Ns::from(i64::MAX)) as i64
    }

    /// The mapping and whose clock it is, both from this one copy.
    fn sound_clock(&self) -> Option<SoundClock> {
        self.mapping.map(|mapping| SoundClock {
            mapping,
            // (Usable and not the site's: the machine's own, state `machine`.)
            clock: if self.ptp {
                Clock::Site(self.gm)
            } else {
                Clock::Own(self.gm)
            },
        })
    }

    /// The clock's name for sound, when it is the site's and `gm` its grandmaster.
    fn site_clock_of(&self, gm: &str) -> Option<Clock> {
        (self.ptp && self.gm == gm_mark(gm)).then_some(Clock::Site(self.gm))
    }

    fn words(&self) -> [u64; WORDS] {
        let m = self.mapping.unwrap_or(Mapping {
            mono_ns: 0,
            site_ns: 0,
            rate: 1.0,
        });
        [
            u64::from(self.mapping.is_some()) | (u64::from(self.ptp) << 1),
            m.mono_ns as u64,
            m.site_ns as u64,
            (m.site_ns >> 64) as u64,
            m.rate.to_bits(),
            self.at as u64,
            self.gm,
            self.until as u64,
            self.turned as u64,
        ]
    }

    fn from_words(w: [u64; WORDS]) -> Numbers {
        Numbers {
            mapping: (w[0] & 1 != 0).then(|| Mapping {
                mono_ns: w[1] as i64,
                site_ns: ((w[3] as i64 as Ns) << 64) | w[2] as Ns,
                rate: f64::from_bits(w[4]),
            }),
            at: w[5] as i64,
            ptp: w[0] & 2 != 0,
            gm: w[6],
            until: w[7] as i64,
            turned: w[8] as i64,
        }
    }
}

impl Quick {
    const fn new() -> Quick {
        Quick {
            at: AtomicUsize::new(0),
            copies: [const {
                Copied {
                    turn: AtomicU64::new(0),
                    words: [const { AtomicU64::new(0) }; WORDS],
                }
            }; 2],
        }
    }

    /// One writer at a time (the caller holds [`HEARD`] for writing).
    fn put(&self, n: Numbers) {
        let next = 1 - self.at.load(Ordering::Relaxed);
        let c = &self.copies[next];
        let turn = c.turn.load(Ordering::Relaxed);
        c.turn.store(turn.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        for (to, w) in c.words.iter().zip(n.words()) {
            to.store(w, Ordering::Relaxed);
        }
        c.turn.store(turn.wrapping_add(2), Ordering::Release);
        self.at.store(next, Ordering::Release);
    }

    /// The numbers last put. (Read again only when one was put meanwhile: a writer
    /// stopped half-way holds up nobody, the other copy is whole.) Never older than what
    /// an earlier call gave: the copy read must still be the one to read afterwards. A
    /// copy written whole but not yet named as the one to read was given once, and the
    /// one before it by the next call.
    fn get(&self) -> Numbers {
        loop {
            let at = self.at.load(Ordering::Acquire);
            let c = &self.copies[at];
            let turn = c.turn.load(Ordering::Acquire);
            let mut w = [0; WORDS];
            for (to, from) in w.iter_mut().zip(&c.words) {
                *to = from.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            if turn.is_multiple_of(2)
                && self.at.load(Ordering::Acquire) == at
                && c.turn.load(Ordering::Relaxed) == turn
            {
                return Numbers::from_words(w);
            }
            std::hint::spin_loop();
        }
    }
}

/// A grandmaster's identity as a number, to compare without the lock or a copy (FNV-1a;
/// upper and lower case alike: an identity's hexadecimal digits).
pub(crate) fn gm_mark(gm: &str) -> u64 {
    gm.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x100_0000_01b3)
    })
}

/// The numbers in force now. (The time is looked at only once the Node has stopped.)
fn numbers() -> Numbers {
    QUICK.get().in_force(mono_ns)
}

/// The grandmaster's [`gm_mark`] when site time is usable.
pub(crate) fn usable_gm_mark() -> Option<u64> {
    let n = numbers();
    n.mapping.map(|_| n.gm)
}

/// Whether `gm` is the grandmaster this machine follows, by the site's PTP clock
/// ([`ptp_grandmaster`]): no copy and no wait, for a sound thread.
pub fn is_ptp_grandmaster(gm: &str) -> bool {
    site_clock_of(gm).is_some()
}

/// The site's clock as sound is counted by it ([`sound_clock`]), when `gm` is the
/// grandmaster this machine follows ([`is_ptp_grandmaster`]): both from one look, so
/// never another grandmaster's name. No copy and no wait, for a sound thread.
pub fn site_clock_of(gm: &str) -> Option<Clock> {
    numbers().site_clock_of(gm)
}

/// The clock not heard for this long (ns): the Node is gone (three of its 10 s sends
/// missed), not restarting, for [`site_usable_mapping`].
const GONE_NS: i64 = 30_000_000_000;

/// Takes a `<clock>` from the Node (at connection and at every change).
pub(crate) fn heard(e: &Element) {
    set_here(ClockInfo::from_element(e));
}

/// Takes the clock from the Node running in this very process (`idn_node::host::start`,
/// and the Node itself): its programs' senders and receivers here read site time as
/// those in other processes hear it.
///
/// One that is not usable leaves the last usable one in force while the Node looks for its
/// clock: a Node that is started again is heard as no change by what plays.
pub fn set_here(info: ClockInfo) {
    // (The one before freed with the lock let go.)
    let _was = {
        let mut h = HEARD.write_ok();
        let new = Heard::after(h.as_mut(), info, mono_ns());
        QUICK.put(Numbers::of(&new));
        h.replace(new)
    };
}

/// The Node running in this process stopped ([`set_here`]): [`status`] is `None`. The last
/// usable clock stays in force, by this machine's steady clock at the rate it had, so that
/// what plays goes on: until a Node started again here says a usable one or that it has none
/// (`off`), as while it looks for its clock; or, with no Node, for [`LET_GO`], and from then
/// on [`site_now`] is `None`.
pub fn clear_here() {
    if let Some(h) = HEARD.write_ok().as_mut() {
        h.stopped(mono_ns());
        QUICK.put(Numbers::of(h));
    }
}

/// Nothing heard and nothing in force, at once: for tests, which begin and end without a
/// clock.
#[doc(hidden)]
pub fn forget_here() {
    let _was = {
        let mut h = HEARD.write_ok();
        QUICK.put(Numbers::default());
        h.take()
    };
}

/// The clock as last heard from the Node, usable or not (what programs go by meanwhile may
/// be the one before: [`heard_mapping`]); `None` when this program doesn't use the Node, the
/// Node has no clock (an older one), or the Node in this process has stopped.
pub fn status() -> Option<ClockInfo> {
    HEARD.read_ok().as_ref()?.info.clone()
}

/// Which clock the time is read from in this program ([`in_use`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InUse {
    /// The site's, as the Node says it.
    Site,
    /// The site's as the Node last said it as usable, so long ago (ns), run on by this
    /// machine's steady clock: the Node looks for its clock, or hasn't been heard for 30 s.
    Held {
        /// How long ago it was last said as usable, in nanoseconds.
        for_ns: i64,
    },
    /// This machine's own, as the Node gives it (state `machine`).
    Own,
    /// None is known from a Node: this machine's steady clock, which is no other program's.
    None,
}

impl InUse {
    /// The name a state gives it: `site`, `held`, `own` or `none`.
    pub fn name(self) -> &'static str {
        match self {
            InUse::Site => "site",
            InUse::Held { .. } => "held",
            InUse::Own => "own",
            InUse::None => "none",
        }
    }

    /// For how long it has been held, in whole seconds, while it is.
    pub fn held_s(self) -> Option<u64> {
        match self {
            InUse::Held { for_ns } => Some(for_ns.max(0) as u64 / 1_000_000_000),
            _ => None,
        }
    }
}

/// Which clock the time is read from in this program now ([`sound_clock`]), for its state:
/// [`status`] says what the Node says, which may be another while one is held.
pub fn in_use() -> InUse {
    let h = HEARD.read_ok();
    h.as_ref().map_or(InUse::None, |h| h.in_use(mono_ns()))
}

/// A usable mapping of the clock with when it was heard ([`heard_mapping`]): each user
/// says how old a one it still takes ([`within`](Self::within)).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeardMapping {
    /// Monotonic time to site time.
    pub mapping: Mapping,
    /// When the Node last said it as usable ([`mono_ns`]).
    pub heard_at: i64,
    /// It is the site's PTP clock ([`ClockInfo::site_usable`]), not this machine's own
    /// clock given in its place.
    pub ptp: bool,
}

impl HeardMapping {
    /// How long before `now` ([`mono_ns`]) it was heard, ns.
    pub fn age_ns(&self, now: i64) -> i64 {
        now.saturating_sub(self.heard_at)
    }

    /// The mapping while it was heard less than `limit_ns` before `now`.
    pub fn within(&self, limit_ns: i64, now: i64) -> Option<Mapping> {
        (self.age_ns(now) < limit_ns).then_some(self.mapping)
    }
}

/// The mapping of the clock last heard as usable ([`ClockInfo::usable`]), however long ago
/// that was, and when: the one place every reader of the mapping goes through. It stays in
/// force while the Node is gone, and while it is back and looks for its clock (`listening`,
/// a `slave` that is not locked, `faulty`), until it says another usable one or that it has
/// none; and for [`LET_GO`] once the Node in this process has stopped. No allocation and no
/// lock, for clocks that look at it every block on a real-time thread.
pub fn heard_mapping() -> Option<HeardMapping> {
    let n = numbers();
    n.mapping.map(|mapping| HeardMapping {
        mapping,
        heard_at: n.at,
        ptp: n.ptp,
    })
}

/// The clock sound is counted by on this machine ([`sound_clock`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SoundClock {
    /// Monotonic time to the clock's time.
    pub mapping: Mapping,
    /// Whose clock it is: the site's, named by its grandmaster, or this machine's own.
    pub clock: Clock,
}

/// The mapping of [`heard_mapping`] and the clock it belongs to, read together: never one
/// clock's mapping with another's name. `None` while no usable mapping was heard. Of any
/// age, and held as that one is. No allocation and no lock: for sound threads, every block.
pub fn sound_clock() -> Option<SoundClock> {
    numbers().sound_clock()
}

/// [`sound_clock`] and, from the same look, [`turned_ns`].
pub fn sound_clock_turned() -> (Option<SoundClock>, i64) {
    let n = numbers();
    (n.sound_clock(), n.turned)
}

/// By how much the time that [`sound_clock`] gives (without one: this machine's steady
/// clock) has jumped back in this program so far, in nanoseconds, because another clock took
/// the place of the one before. Whoever adds what has come to this since some moment reads a
/// time that goes on from then without a jump, whatever clock is heard: for sound that plays
/// and belongs to none of them. The same for all threads, and as cheap as [`sound_clock`].
pub fn turned_ns() -> i64 {
    numbers().turned
}

/// [`heard_mapping`] of any age: once the Node is gone, its last mapping is kept (sound and
/// its stamps go on from it, without a step).
pub fn usable_mapping() -> Option<Mapping> {
    heard_mapping().map(|h| h.mapping)
}

/// [`heard_mapping`] while the clock is the site's PTP clock ([`ClockInfo::site_usable`])
/// and the Node is there: `None` on this machine's own clock (state `machine`), and once
/// the Node hasn't said a usable one for 30 s (gone, or without a lock: [`usable_mapping`]
/// keeps the last mapping, which then no longer follows the site). A Node restarting within
/// that is not a change.
/// Read as cheaply.
pub fn site_usable_mapping() -> Option<Mapping> {
    heard_mapping()
        .filter(|h| h.ptp)?
        .within(GONE_NS, mono_ns())
}

/// Site time now (TAI ns since the PTP epoch), by [`usable_mapping`]: once the machine's
/// Node was master or a locked slave. Cheap: no request to the Node.
pub fn site_now() -> Option<Ns> {
    usable_mapping().map(|m| m.site(mono_ns()))
}

/// The grandmaster's identity when site time is usable: senders put it in their
/// metadata (`<x_idn_clock gm="…"/>`) so receivers know two senders share a clock.
pub fn grandmaster() -> Option<String> {
    with_grandmaster(str::to_owned)
}

/// `f` of the grandmaster's identity when site time is usable: [`grandmaster`] without
/// copying it, for what looks at it every frame.
pub fn with_grandmaster<R>(f: impl FnOnce(&str) -> R) -> Option<R> {
    let h = HEARD.read_ok();
    let used = h.as_ref()?.in_force(mono_ns)?;
    Some(f(used.grandmaster.as_str()))
}

/// Whether a block's or frame's metadata says its timestamp is site time from the
/// grandmaster this machine follows, while site time is usable here
/// (`<x_idn_clock gm>`, idn-clock.md §C.3): then its timestamp and this machine's site
/// time are one clock.
pub fn on_our_clock(metadata: Option<&str>) -> bool {
    crate::ext::parse_clock_metadata(metadata)
        .is_some_and(|gm| usable_gm_mark() == Some(gm_mark(&gm)))
}

/// The clock a block's or frame's timestamp was taken on, as a number to hand on with the
/// timestamp (to another machine, which asks [`is_our_clock`]); `None` when its metadata
/// names no site clock.
pub fn clock_number(metadata: Option<&str>) -> Option<u64> {
    crate::ext::parse_clock_metadata(metadata).map(|gm| gm_mark(&gm))
}

/// Whether the clock numbered `clock` ([`clock_number`]) is the one this machine follows,
/// while site time is usable here: as [`on_our_clock`] says of metadata.
pub fn is_our_clock(clock: u64) -> bool {
    usable_gm_mark() == Some(clock)
}

/// A received block's or frame's site time: its timestamp (100 ns since 1970, UTC) as
/// site time, when its metadata says it was taken on the grandmaster this machine follows
/// (`<x_idn_clock gm>`, idn-clock.md §C.3); else `None`.
pub fn site_time(timestamp: i64, metadata: Option<&str>) -> Option<Ns> {
    on_our_clock(metadata)
        .then(|| timestamp as Ns * 100 + crate::ptp::UTC_OFFSET_S as Ns * 1_000_000_000)
}

/// How long ago the moment stamped `timestamp` was, a frame's age, while its clock is the
/// one followed here ([`site_time`]); zero for one a little ahead of this machine's clock.
/// `None` for one more than a minute old or a second ahead: a stamp that isn't the moment
/// the frame was made (a recording's own times).
pub fn stamped_ago(timestamp: i64, metadata: Option<&str>) -> Option<Duration> {
    ago(site_time(timestamp, metadata)?, site_now()?)
}

/// From `then` to `now`, as [`stamped_ago`] says it.
fn ago(then: Ns, now: Ns) -> Option<Duration> {
    const S: Ns = 1_000_000_000;
    let ns = now - then;
    (-S..=60 * S)
        .contains(&ns)
        .then(|| Duration::from_nanos(ns.max(0) as u64))
}

/// For tests: this machine's site clock usable, master on grandmaster `gm`, in step with
/// the system's clock (site time = system time + the UTC offset), so timestamps on either
/// clock agree.
#[cfg(test)]
pub(crate) fn set_test(gm: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_nanos() as Ns;
    set_here(ClockInfo {
        state: "master".into(),
        locked: true,
        grandmaster: gm.into(),
        offset_ns: 0.0,
        delay_ns: 0.0,
        mapping: Some(Mapping {
            mono_ns: mono_ns(),
            site_ns: now + crate::ptp::UTC_OFFSET_S as Ns * 1_000_000_000,
            rate: 1.0,
        }),
    });
}

/// [`grandmaster`] when it is a PTP clock's (not this machine's own clock, state
/// `machine`): what AES67 and other PTP equipment may be told (`ts-refclk:ptp=…`). While
/// the Node looks for its clock, the one before, for 30 s.
pub fn ptp_grandmaster() -> Option<String> {
    let h = HEARD.read_ok();
    ptp_leader(h.as_ref()?, mono_ns()).map(str::to_owned)
}

/// [`ptp_grandmaster`] of what was heard, at monotonic time `now`.
fn ptp_leader(h: &Heard, now: i64) -> Option<&str> {
    let used = h.in_force(|| now).filter(|u| u.ptp)?;
    let good =
        h.info.as_ref().is_some_and(ClockInfo::usable) || now.saturating_sub(used.at) < GONE_NS;
    good.then_some(used.grandmaster.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame's age: from its stamp; none for a stamp that isn't when it was made.
    #[test]
    fn a_stamps_age_is_told_within_reason() {
        const MS: Ns = 1_000_000;
        for (then, now, ms) in [
            (0, 40 * MS, Some(40)),
            (5 * MS, 0, Some(0)),
            (2_000 * MS, 0, None),
            (0, 61_000 * MS, None),
        ] {
            let want = ms.map(Duration::from_millis);
            assert_eq!(ago(then, now), want, "{then} to {now}");
        }
    }

    #[test]
    fn only_a_clock_that_has_one_to_follow_is_unlocked() {
        for state in ["slave", "listening", "faulty"] {
            assert!(runs_unlocked(state, false), "{state}");
            assert!(!runs_unlocked(state, true), "{state}");
        }
        for state in ["", "off", "error", "machine", "master"] {
            assert!(!runs_unlocked(state, false), "{state:?}");
        }
    }

    #[test]
    fn the_element_round_trips() {
        let s = Status {
            state: State::Slave { locked: true },
            grandmaster: [0, 0x1d, 0, 0, 0, 0, 0, 7],
            offset_ns: -120.0,
            delay_ns: 35_000.0,
            mapping: Mapping {
                mono_ns: 123_456_789,
                site_ns: 1_761_400_000_000_000_000,
                rate: 1.000_012,
            },
            two_domains: false,
            grandmaster_priority1: 248,
        };
        let e = ClockInfo::element(&s, 0, (319, 320));
        let back = ClockInfo::from_element(&crate::xml::parse(&e.to_xml()).unwrap());
        assert!(back.usable());
        assert_eq!(back.grandmaster, "00-1d-00-00-00-00-00-07");
        assert_eq!(back.mapping.unwrap().site_ns, s.mapping.site_ns);
        assert!((back.mapping.unwrap().rate - 1.000_012).abs() < 1e-12);
        // The rate as `idn-node status` and the panel give it: +12 ppm.
        assert!((back.rate_ppm().unwrap() - 12.0).abs() < 1e-6);
        let slow = ClockInfo {
            mapping: Some(Mapping {
                rate: 0.999_995_5,
                ..s.mapping
            }),
            ..back.clone()
        };
        assert!((slow.rate_ppm().unwrap() + 4.5).abs() < 1e-6);
        assert_eq!(
            ClockInfo {
                mapping: None,
                ..back.clone()
            }
            .rate_ppm(),
            None
        );
        heard(&e);
        let t = site_now().unwrap();
        assert!((t - s.mapping.site(mono_ns())).abs() < 1_000_000);
    }

    /// This machine's own clock (the Node's clock off) is usable for stamping, but isn't
    /// the site's; a locked slave and a master are, a slave not locked is neither.
    #[test]
    fn the_machine_s_own_clock_is_not_the_site_s() {
        let info = |state: &str, locked: bool| ClockInfo {
            state: state.into(),
            locked,
            grandmaster: "machine-0123456789abcdef".into(),
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: Some(Mapping {
                mono_ns: 0,
                site_ns: 1_761_400_000_000_000_000,
                rate: 1.0,
            }),
        };
        let machine = info("machine", true);
        assert!(machine.usable());
        assert!(!machine.site_usable());
        assert!(info("master", true).site_usable());
        assert!(info("slave", true).site_usable());
        assert!(!info("slave", false).site_usable());
        assert!(
            !ClockInfo {
                mapping: None,
                ..info("master", true)
            }
            .site_usable()
        );
    }

    /// A sound thread is told whose clock the mapping is of: the site's (a master, a locked
    /// slave) or the machine's own, by its grandmaster's mark; nothing without a mapping to
    /// use.
    #[test]
    fn a_sound_thread_is_told_whose_clock_it_reads() {
        let mapping = Mapping {
            mono_ns: 5,
            site_ns: 1_761_400_000_000_000_000,
            rate: 1.000_01,
        };
        let q = Quick::new();
        assert_eq!(q.get().sound_clock(), None, "none heard");
        let read = |state: &str, locked: bool, gm: &str, mapping: Option<Mapping>| {
            let info = ClockInfo {
                state: state.into(),
                locked,
                grandmaster: gm.into(),
                offset_ns: 0.0,
                delay_ns: 0.0,
                mapping,
            };
            q.put(Numbers::of(&Heard::after(None, info, 9)));
            q.get().sound_clock()
        };
        let (site, own) = ("00-1d-00-00-00-00-00-07", "machine-0123456789abcdef");
        let of = |clock| Some(SoundClock { mapping, clock });
        assert_eq!(
            read("master", true, site, Some(mapping)),
            of(Clock::Site(gm_mark(site)))
        );
        assert_eq!(
            read("slave", true, site, Some(mapping)),
            of(Clock::Site(gm_mark(site)))
        );
        // Asked for by its grandmaster it has the same name; another's has none.
        assert_eq!(
            q.get().site_clock_of(site),
            q.get().sound_clock().map(|c| c.clock)
        );
        assert_eq!(q.get().site_clock_of(own), None);
        assert_eq!(
            read("machine", true, own, Some(mapping)),
            of(Clock::Own(gm_mark(own)))
        );
        assert_eq!(q.get().site_clock_of(own), None, "not the site's");
        assert_eq!(read("slave", false, site, Some(mapping)), None);
        assert_eq!(read("listening", false, site, Some(mapping)), None);
        assert_eq!(read("master", true, site, None), None);
    }

    /// The Node is started again: gone, then listening by a clock of its own, then following
    /// with a mapping that wanders by milliseconds for ten seconds, then locked. What sound
    /// is counted by keeps its name all the while and never steps.
    #[test]
    fn a_node_that_is_started_again_changes_nothing_until_it_is_locked() {
        const S: i64 = 1_000_000_000;
        const SITE: Ns = 1_761_400_000_000_000_000;
        let (site, own) = ("00-1d-00-00-00-00-00-07", "00-1d-00-00-00-00-00-01");
        // The site's clock at `mono`, 10 parts in a million faster than this machine's, said
        // wrong by `by`.
        let said = |state: &str, locked: bool, gm: &str, mono: i64, by: Ns| ClockInfo {
            state: state.into(),
            locked,
            grandmaster: gm.into(),
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: Some(Mapping {
                mono_ns: mono,
                site_ns: SITE + Ns::from(mono) + Ns::from(mono / 100_000) + by,
                rate: 1.000_01,
            }),
        };
        let begun = 100 * S;
        let mut heard = Heard::after(None, said("slave", true, site, begun, 0), begun);
        for tenth in 1..200 {
            let now = begun + tenth * S / 10;
            let info = match tenth {
                // Nothing is heard for a second.
                ..=9 => None,
                10..=39 => Some(said("listening", false, own, now, -SITE / 40)),
                40..=139 => {
                    let wanders = Ns::from(tenth % 7 - 3) * 1_000_000;
                    Some(said("slave", false, site, now, wanders))
                }
                _ => Some(said("slave", true, site, now, 0)),
            };
            if let Some(info) = info {
                heard = Heard::after(Some(&mut heard), info, now);
            }
            let by = Numbers::of(&heard).sound_clock().expect("a clock");
            assert_eq!(by.clock, Clock::Site(gm_mark(site)), "{tenth}");
            let right = SITE + Ns::from(now) + Ns::from(now / 100_000);
            let off = by.mapping.site(now) - right;
            assert!(off.abs() < 1_000, "{tenth}: off by {off} ns");
            assert_eq!(ptp_leader(&heard, now), Some(site), "{tenth}");
            // What the Node says is told as it is.
            let usable = heard.info.as_ref().is_some_and(ClockInfo::usable);
            assert_eq!(usable, !(10..=139).contains(&tenth), "{tenth}");
        }
    }

    /// The Node in this process is stopped and started again: its last usable clock is in
    /// force all the while, under its name and without a step, though the Node says nothing;
    /// for ten minutes when none is started, counted from the first stop. One started after
    /// that has nothing to hold, and one that is switched off ends it.
    #[test]
    fn a_node_stopped_in_this_process_leaves_its_clock_for_a_while() {
        const S: i64 = 1_000_000_000;
        const SITE: Ns = 1_761_400_000_000_000_000;
        let (site, own) = ("00-1d-00-00-00-00-00-07", "00-1d-00-00-00-00-00-01");
        let said = |state: &str, locked: bool, gm: &str, mono: i64, by: Ns| ClockInfo {
            state: state.into(),
            locked,
            grandmaster: gm.into(),
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: (state != "off").then(|| Mapping {
                mono_ns: mono,
                site_ns: SITE + Ns::from(mono) + Ns::from(mono / 100_000) + by,
                rate: 1.000_01,
            }),
        };
        // What a sound thread reads at `now`, and that it is the site's time by its name.
        let reads = |h: &Heard, now: i64| Numbers::of(h).in_force(|| now).sound_clock();
        let goes_on = |h: &Heard, now: i64| {
            let by = reads(h, now).expect("a clock");
            assert_eq!(by.clock, Clock::Site(gm_mark(site)));
            let off = by.mapping.site(now) - SITE - Ns::from(now) - Ns::from(now / 100_000);
            assert!(off.abs() < 10_000, "{now}: off by {off} ns");
            assert!(h.in_force(|| now).is_some(), "the lock's readers too");
        };
        let locked = || Heard::after(None, said("slave", true, site, 100 * S, 0), 100 * S);
        let stopped = || {
            let mut h = locked();
            h.stopped(105 * S);
            h
        };

        // Stopped for four seconds, then started: listening, following, locked again.
        let mut heard = stopped();
        assert_eq!(heard.in_use(108 * S).held_s(), Some(8));
        assert_eq!(heard.info, None, "no Node says anything");
        for s in 105..109 {
            goes_on(&heard, s * S);
        }
        for s in 109..130 {
            let info = match s {
                ..112 => said("listening", false, own, s * S, -SITE / 40),
                112..122 => said("slave", false, site, s * S, Ns::from(s % 5) * 1_000_000),
                _ => said("slave", true, site, s * S, 0),
            };
            heard = Heard::after(Some(&mut heard), info, s * S);
            goes_on(&heard, s * S);
        }
        assert_eq!(heard.used.as_ref().map(|u| u.until), Some(FOR_GOOD));
        assert_eq!(heard.in_use(129 * S), InUse::Site);

        // No Node any more: over ten minutes after the first stop, also where one that
        // couldn't start was stopped once more meanwhile.
        let mut heard = stopped();
        goes_on(&heard, 704 * S);
        heard.stopped(400 * S);
        goes_on(&heard, 704 * S);
        assert_eq!(reads(&heard, 705 * S), None);
        assert!(heard.in_force(|| 705 * S).is_none());
        assert_eq!(heard.in_use(705 * S), InUse::None);
        // Other equipment is told its leader for 30 s, as while a Node looks for its clock.
        assert_eq!(ptp_leader(&heard, 129 * S), Some(site));
        assert_eq!(ptp_leader(&heard, 130 * S), None);

        // Started again within the ten minutes and never locked: held for as long as it
        // looks for its clock. After them there is nothing to hold.
        let looks = |at: i64| {
            let info = said("listening", false, own, at, 0);
            Heard::after(Some(&mut stopped()), info, at)
        };
        goes_on(&looks(700 * S), 2_000 * S);
        assert_eq!(reads(&looks(705 * S), 706 * S), None);

        // Another leader's takes its place at once, and a clock switched off ends it.
        let other = "00-1d-00-00-00-00-00-08";
        let info = said("slave", true, other, 110 * S, 0);
        let is = Heard::after(Some(&mut stopped()), info, 110 * S);
        let by = reads(&is, 110 * S).map(|c| c.clock);
        assert_eq!(by, Some(Clock::Site(gm_mark(other))));
        let info = said("off", false, "", 110 * S, 0);
        let is = Heard::after(Some(&mut stopped()), info, 110 * S);
        assert_eq!(reads(&is, 110 * S), None);

        // Stopped without ever having had one: none.
        let mut none = Heard::after(None, said("listening", false, own, S, 0), S);
        none.stopped(2 * S);
        assert_eq!(reads(&none, 2 * S), None);
    }

    /// The last usable clock is held only while the Node looks for one: another it has
    /// locked to, or its own, takes its place at once, one switched off ends it, and before
    /// any was usable there is none. Other equipment is told its leader for 30 s of it.
    #[test]
    fn a_clock_is_held_only_while_the_node_looks_for_one() {
        const S: i64 = 1_000_000_000;
        let (one, two) = ("00-1d-00-00-00-00-00-07", "00-1d-00-00-00-00-00-08");
        let said = |state: &str, locked: bool, gm: &str| ClockInfo {
            state: state.into(),
            locked,
            grandmaster: gm.into(),
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: (!matches!(state, "off" | "faulty")).then_some(Mapping {
                mono_ns: 0,
                site_ns: 1_761_400_000_000_000_000,
                rate: 1.0,
            }),
        };
        let clock = |h: &Heard| Numbers::of(h).sound_clock().map(|c| c.clock);
        let first = Heard::after(None, said("slave", false, one), 0);
        assert_eq!(clock(&first), None, "none was usable yet");
        for (state, locked, gm, then) in [
            ("listening", false, two, Some(Clock::Site(gm_mark(one)))),
            ("slave", false, two, Some(Clock::Site(gm_mark(one)))),
            ("faulty", false, two, Some(Clock::Site(gm_mark(one)))),
            ("slave", true, two, Some(Clock::Site(gm_mark(two)))),
            ("master", true, two, Some(Clock::Site(gm_mark(two)))),
            ("machine", true, two, Some(Clock::Own(gm_mark(two)))),
            ("off", false, "", None),
        ] {
            let mut was = Heard::after(None, said("slave", true, one), 0);
            let is = Heard::after(Some(&mut was), said(state, locked, gm), S);
            assert_eq!(clock(&is), then, "{state} {locked}");
        }
        let mut was = Heard::after(None, said("slave", true, one), 0);
        let is = Heard::after(Some(&mut was), said("slave", false, two), S);
        assert_eq!(ptp_leader(&is, 29 * S), Some(one));
        assert_eq!(ptp_leader(&is, 30 * S), None);
        assert_eq!(clock(&is), Some(Clock::Site(gm_mark(one))), "still held");
    }

    /// Another clock takes the place of none, of the one before and of one that is over: with
    /// what is said to have turned added, the time read goes on all the while.
    #[test]
    fn what_the_time_jumped_back_by_is_known() {
        const S: i64 = 1_000_000_000;
        const SITE: Ns = 1_761_400_000_000_000_000;
        let said = |state: &str, gm: &str, at: i64, by: Ns| ClockInfo {
            state: state.into(),
            locked: state == "slave",
            grandmaster: gm.into(),
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: Some(Mapping {
                mono_ns: at,
                site_ns: SITE + Ns::from(at) + by,
                rate: 1.0,
            }),
        };
        let (one, two) = ("00-1d-00-00-00-00-00-07", "00-1d-00-00-00-00-00-08");
        let goes_on = |h: &Heard, now: i64| {
            let n = Numbers::of(h).in_force(|| now);
            assert_eq!(n.time(now) + Ns::from(n.turned), Ns::from(now), "{now}");
        };
        let mut h = Heard::after(None, said("listening", two, 0, 0), 0);
        goes_on(&h, S);
        for (at, state, gm, by) in [
            (2, "slave", one, 0),
            (3, "listening", two, 7_000_000),
            (4, "slave", two, -3_600 * Ns::from(S)),
            (5, "slave", one, 0),
        ] {
            h = Heard::after(Some(&mut h), said(state, gm, at * S, by), at * S);
            goes_on(&h, at * S);
            goes_on(&h, at * S + S / 2);
        }
        // The Node stops, and is over after ten minutes; and another is started then.
        h.stopped(6 * S);
        goes_on(&h, 605 * S);
        goes_on(&h, 700 * S);
        h = Heard::after(Some(&mut h), said("slave", two, 701 * S, 5), 701 * S);
        goes_on(&h, 702 * S);
        // The same clock set right by a little is no other clock.
        let turned = h.turned;
        h = Heard::after(Some(&mut h), said("slave", two, 703 * S, 1_000), 703 * S);
        assert_eq!(h.turned, turned);
    }

    /// The state names the clock that is gone by, not the one the Node says: the site's,
    /// the site's as last heard and for how long (also of a Node that is gone, for as long
    /// as it is), this machine's own, or none.
    #[test]
    fn the_state_names_the_clock_in_use() {
        const S: i64 = 1_000_000_000;
        let said = |state: &str, locked: bool| ClockInfo {
            state: state.into(),
            locked,
            grandmaster: "00-1d-00-00-00-00-00-07".into(),
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: (state != "off").then_some(Mapping {
                mono_ns: 0,
                site_ns: 1_761_400_000_000_000_000,
                rate: 1.0,
            }),
        };
        let is = |h: &Heard, now: i64| (h.in_use(now).name(), h.in_use(now).held_s());
        let mut h = Heard::after(None, said("slave", false), 0);
        assert_eq!(is(&h, 0), ("none", None));
        h = Heard::after(Some(&mut h), said("slave", true), S);
        assert_eq!(is(&h, 30 * S), ("site", None));
        assert_eq!(is(&h, 31 * S), ("held", Some(30)));
        assert_eq!(is(&h, 100_000 * S), ("held", Some(99_999)));
        h = Heard::after(Some(&mut h), said("listening", false), 8 * S);
        assert_eq!(is(&h, 9 * S), ("held", Some(8)));
        h = Heard::after(Some(&mut h), said("machine", true), 10 * S);
        assert_eq!(is(&h, 11 * S), ("own", None));
        h = Heard::after(Some(&mut h), said("off", false), 12 * S);
        assert_eq!(is(&h, 12 * S), ("none", None));
    }

    /// The numbers the sound's threads read come out as they were put, and a read while they
    /// are written is never half of one and half of another.
    #[test]
    fn the_quick_numbers_are_whole() {
        let n = |k: i64| Numbers {
            mapping: Some(Mapping {
                mono_ns: -k,
                site_ns: (Ns::from(k) << 70) - 1 - Ns::from(k),
                rate: 1.0 + k as f64 * 1e-9,
            }),
            at: k,
            ptp: k % 2 == 0,
            gm: k as u64,
            until: k.wrapping_mul(-7),
            turned: k.wrapping_mul(-11),
        };
        let q = Quick::new();
        assert_eq!(q.get().mapping, None);
        q.put(n(1));
        assert_eq!(q.get(), n(1));
        q.put(Numbers::default());
        assert_eq!(q.get().mapping, None);
        q.put(n(0));
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    let mut last = 0;
                    while last < 20_000 {
                        let got = q.get();
                        assert_eq!(got, n(got.at));
                        assert!(got.at >= last, "never back");
                        last = got.at;
                    }
                });
            }
            for k in 1..=20_000 {
                q.put(n(k));
            }
        });
        assert_eq!(gm_mark("00-1D-aa"), gm_mark("00-1d-AA"));
        assert_ne!(gm_mark("00-1d-aa"), gm_mark("00-1d-ab"));
    }

    /// The Node sends its clock at least every 10 s: one not heard for 30 s is gone (a
    /// restart within that isn't), and one never heard isn't there.
    #[test]
    fn a_clock_not_heard_for_30_s_is_gone() {
        let now = 1_000_000_000_000;
        let mapping = Mapping {
            mono_ns: 0,
            site_ns: 1_761_400_000_000_000_000,
            rate: 1.0,
        };
        let at = |heard_at| HeardMapping {
            mapping,
            heard_at,
            ptp: true,
        };
        let s = 1_000_000_000;
        assert_eq!(at(now - 10 * s).age_ns(now), 10 * s);
        assert_eq!(at(now - 10 * s).within(GONE_NS, now), Some(mapping));
        assert_eq!(at(now - 29 * s).within(GONE_NS, now), Some(mapping));
        assert_eq!(at(now - 30 * s).within(GONE_NS, now), None);
        assert_eq!(at(i64::MIN).within(GONE_NS, now), None);
        // A user with a limit of its own.
        assert_eq!(at(now - 3 * s).within(2 * s, now), None);
    }
}
