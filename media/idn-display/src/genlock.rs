//! A screen's refreshes in step with the site clock (idn-display.md §D.8.7): every screen
//! of a site that can be steered refreshes at the same moments, those that lie on the site's
//! grid (site time a whole number of refresh periods, plus the screen's own offset), so that
//! a wall flips as one and a picture's refresh is not up to a period after the next screen's.
//!
//! What is steered is the moment of each refresh, on a screen that waits for its picture
//! (variable refresh): the next one is aimed at ([`Lock::plan`]), drawn a little before it
//! and handed over so that it falls there. A screen can only wait longer than its fastest
//! refresh, never less, so the grid's rate ([`grid_for`]) lies a little under the mode's.
//!
//! From one refresh to the next the period changes by [`Genlock::most_ppm`] at most, so
//! nobody sees the way to the grid. The site clock is not chased ([`Followed`]): where it
//! steps, or is gone, the refreshes go on at the rate they had, and find their place again
//! once it has stood for a while.
//!
//! A screen that can't be steered is measured all the same (its rate and its place against
//! the site clock), and says why it isn't locked. Its pictures are shown at the refresh
//! nearest their moment as before ([`crate::timing`]).
//!
//! Nothing here reads a clock but [`instant_at`] and [`mono_of`]: the time comes in as an
//! argument, in nanoseconds of the machine's steady clock (`ptp::mono_ns`).

// (Screens are driven directly on Linux only: elsewhere nothing is measured or steered.)
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use crate::timing::{ns_between, shifted};
use idn_display_proto::proto::{Genlock, GenlockMode, GenlockState, GenlockStats};
use idn_open_protocol::ptp::{Mapping, mono_ns};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// The grid's rate lies at least this far under the screen's fastest one: what two clocks
/// may be apart ([`APART`]) and room to come back in.
const ROOM: f64 = 500e-6;
/// How far a screen's clock and this machine's may run apart.
const APART: f64 = 200e-6;
/// The site clock is taken to run at most this much off this machine's.
const MOST_RATE: f64 = 500e-6;
/// Of the way to the grid, this part is made at each refresh (within the bound).
const GAIN: f64 = 0.1;
/// Refreshes this near the grid count as on it, and further off than the other as off it.
const ON_NS: f64 = 500_000.0;
const OFF_NS: f64 = 1_000_000.0;
/// So long on the grid before the screen counts as locked, and so long off it before it no
/// longer does.
const ON_FOR_NS: i64 = 2_000_000_000;
const OFF_FOR_NS: i64 = 1_000_000_000;
/// A site clock that moved by more than this between two looks has stepped, and one that
/// stepped is followed again once it has gone on evenly for so long.
const STEP_NS: u128 = 500_000;
const EVEN_FOR_NS: i64 = 5_000_000_000;
/// Without a refresh for this long, the screen has stopped.
const STOPPED_NS: i64 = 500_000_000;
/// So many refreshes in a row that miss their aim: they are aimed from where they are.
const MISSED: u32 = 3;
/// The longest a frame handed over is taken to need until its refresh.
const MOST_LEAD_NS: f64 = 5_000_000.0;
/// A frame is drawn this long before it is handed over (half a period, where that is less).
const DRAW_NS: i64 = 4_000_000;
/// A screen not locked this long after the longest way to the grid doesn't follow. It is
/// left alone then, and tried again after [`AGAIN_NS`].
const GIVE_UP_NS: i64 = 20_000_000_000;
const AGAIN_NS: i64 = 300_000_000_000;

/// The moment `mono` as this process tells time.
pub fn instant_at(mono: i64) -> Instant {
    shifted(Instant::now(), i128::from(mono - mono_ns()))
}

/// `t` on the machine's steady clock, in nanoseconds.
pub fn mono_of(t: Instant) -> i64 {
    mono_ns() + ns_between(Instant::now(), t) as i64
}

/// `d` brought into half a period either way.
fn wrapped(d: f64, period: f64) -> f64 {
    let d = d.rem_euclid(period);
    if d > period / 2.0 { d - period } else { d }
}

/// Refreshes or pictures a second, exactly: `num / den`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    num: u32,
    den: u32,
}

/// The rates a grid has when the feed says none, the fastest first.
const USUAL: [Rate; 12] = [
    Rate::new(240, 1),
    Rate::new(165, 1),
    Rate::new(144, 1),
    Rate::new(120, 1),
    Rate::new(120_000, 1001),
    Rate::new(100, 1),
    Rate::new(75, 1),
    Rate::new(72, 1),
    Rate::new(60, 1),
    Rate::new(60_000, 1001),
    Rate::new(50, 1),
    Rate::new(48, 1),
];

impl Rate {
    const fn new(num: u32, den: u32) -> Rate {
        Rate { num, den }
    }

    /// The whole rate, or the one a thousandth under it (59.94), that `hz` is meant for.
    fn of(hz: f64) -> Option<Rate> {
        let near = |r: Rate| r.num > 0 && (r.hz() / hz - 1.0).abs() < 200e-6;
        if !(1.0..=1000.0).contains(&hz) {
            return None;
        }
        let whole = Rate::new(hz.round() as u32, 1);
        let under = Rate::new((hz * 1.001).round() as u32 * 1000, 1001);
        [whole, under].into_iter().find(|r| near(*r))
    }

    /// The rate of a mode given in millihertz.
    fn of_mode(mhz: u32) -> Rate {
        Rate::of(f64::from(mhz) / 1000.0).unwrap_or(Rate::new(mhz.max(1), 1000))
    }

    fn times(self, n: u32) -> Rate {
        Rate::new(self.num * n, self.den)
    }

    pub fn hz(self) -> f64 {
        f64::from(self.num) / f64::from(self.den)
    }

    pub fn period_ns(self) -> f64 {
        1e9 * f64::from(self.den) / f64::from(self.num)
    }

    /// How long after the grid's moment before it `site` lies, in nanoseconds. (In whole
    /// numbers: site time counts from 1970, and a period of 59.94 Hz is no whole number.)
    fn after(self, site: i128) -> f64 {
        let turn = i128::from(self.den) * 1_000_000_000;
        (site * i128::from(self.num)).rem_euclid(turn) as f64 / f64::from(self.num)
    }
}

/// Why a screen isn't steered.
#[derive(Debug, Clone, PartialEq)]
pub enum Why {
    /// Switched off in its settings.
    Off,
    /// A desktop draws the screen: its refreshes are neither seen nor timed from here.
    Window,
    /// Its refreshes aren't read.
    Unread,
    /// The screen, its cable or its driver has no variable refresh.
    Fixed,
    /// The driver refused to switch it on.
    Refused(String),
    /// It was steered, and its refreshes didn't come where they were aimed.
    Astray,
    /// Nothing is shown by time.
    NoFeed,
    /// No site clock was heard yet.
    NoClock,
    /// No rate for these pictures that the screen could be held at.
    NoRoom {
        screen: f64,
        feed: Option<f64>,
        least: f64,
    },
}

impl Why {
    fn state(&self) -> GenlockState {
        match self {
            Why::Off => GenlockState::Off,
            Why::NoFeed | Why::NoClock => GenlockState::Waiting,
            _ => GenlockState::Unable,
        }
    }

    fn words(&self) -> String {
        match self {
            Why::Off => "switched off (genlock.lock)".into(),
            Why::Window => "in a desktop's window: the desktop times the screen".into(),
            Why::Unread => "the screen's refreshes aren't read".into(),
            Why::Fixed => "the screen or its driver has no variable refresh".into(),
            Why::Refused(e) => format!("the driver refused variable refresh: {e}"),
            Why::Astray => "the screen's refreshes don't follow".into(),
            Why::NoFeed => "nothing is shown yet".into(),
            Why::NoClock => "no site clock".into(),
            Why::NoRoom {
                screen,
                feed,
                least,
            } => {
                let feed = match feed {
                    Some(f) => format!(" for {f:.2} pictures a second"),
                    None => String::new(),
                };
                format!(
                    "no rate{feed} between {least:.0} Hz and just under the mode's \
                     {screen:.2} Hz: a faster mode is needed"
                )
            }
        }
    }
}

/// The grid's rate on a screen whose mode refreshes at `fastest` Hz: the highest multiple of
/// the feed's rate that leaves the screen [`ROOM`] and isn't under `least`, so that each
/// picture has its refresh; the highest usual rate for a feed that says none.
pub fn grid_for(fastest: f64, feed: Option<f64>, least: f64) -> Result<Rate, Why> {
    let top = fastest * (1.0 - ROOM);
    let best = match feed.and_then(Rate::of) {
        Some(f) => {
            let n = (top / f.hz()).floor() as u32;
            (n > 0).then(|| f.times(n))
        }
        None => USUAL.into_iter().find(|r| r.hz() <= top),
    };
    // (47.95 Hz is 48 to who sets it.)
    best.filter(|r| r.hz() >= least * 0.998).ok_or(Why::NoRoom {
        screen: fastest,
        feed,
        least,
    })
}

/// The site clock as the refreshes go by it: a step is waited out, and one that is gone is
/// run on at the rate it had.
#[derive(Debug, Default)]
struct Followed {
    by: Option<Mapping>,
    /// It stepped: the clock as heard now, and since when it has gone on evenly.
    trial: Option<(Mapping, i64)>,
    /// `by` is run on: the clock is gone, or on trial.
    held: bool,
}

impl Followed {
    /// What is heard of the site clock at `now`.
    fn hear(&mut self, heard: Option<Mapping>, now: i64) {
        let Some(m) = heard else {
            self.trial = None;
            self.held = self.by.is_some();
            return;
        };
        let near = |a: &Mapping| (m.site(now) - a.site(now)).unsigned_abs() <= STEP_NS;
        if self.by.as_ref().is_none_or(near) {
            *self = Followed {
                by: Some(m),
                ..Followed::default()
            };
            return;
        }
        let since = match &self.trial {
            Some((t, since)) if near(t) => *since,
            _ => now,
        };
        if now - since >= EVEN_FOR_NS {
            *self = Followed {
                by: Some(m),
                ..Followed::default()
            };
        } else {
            self.trial = Some((m, since));
            self.held = true;
        }
    }
}

/// Where a screen's refreshes lie against a grid, and how fast they move against it, evened
/// out: a straight line through the readings, the last second counting most.
#[derive(Debug)]
struct Phase {
    rate: Rate,
    /// How long after the grid the refreshes come, and by how much more each nanosecond.
    off: f64,
    drift: f64,
    last: Option<i128>,
    seen: u32,
    odd: u32,
}

impl Phase {
    /// Readings the line goes by at most, and how many make one.
    const MOST: u32 = 60;
    const ENOUGH: u32 = 30;

    fn new(rate: Rate) -> Phase {
        Phase {
            rate,
            off: 0.0,
            drift: 0.0,
            last: None,
            seen: 0,
            odd: 0,
        }
    }

    /// A refresh at `site`, the screen's offset taken off.
    fn refreshed(&mut self, site: i128) {
        let p = self.rate.period_ns();
        let here = wrapped(self.rate.after(site), p);
        let since = self.last.map(|l| (site - l) as f64);
        if since.is_some_and(|d| d >= 0.0 && d < p / 4.0) {
            // (The same refresh read twice.)
            return;
        }
        self.last = Some(site);
        let since = since.filter(|d| *d > 0.0 && *d < STOPPED_NS as f64);
        let Some(since) = since.filter(|_| self.seen > 0) else {
            (self.off, self.drift, self.seen, self.odd) = (here, 0.0, 1, 0);
            return;
        };
        let expected = self.off + self.drift * since;
        let d = wrapped(here - expected, p);
        if d.abs() > p / 8.0 {
            self.odd += 1;
            self.off = wrapped(expected, p);
            if self.odd >= MISSED {
                (self.off, self.drift, self.seen, self.odd) = (here, 0.0, 1, 0);
            }
            return;
        }
        self.odd = 0;
        self.seen = (self.seen + 1).min(Self::MOST);
        let n = f64::from(self.seen);
        let (a, b) = (
            2.0 * (2.0 * n - 1.0) / (n * (n + 1.0)),
            6.0 / (n * (n + 1.0)),
        );
        self.off = wrapped(expected + a * d, p);
        self.drift += b * d / since;
    }

    fn known(&self) -> bool {
        self.seen >= Self::ENOUGH
    }

    /// How much faster than the grid the screen refreshes, in parts per million.
    fn ppm(&self) -> f64 {
        -self.drift * 1e6
    }
}

/// The way from one refresh to the next.
#[derive(Debug, Clone, Copy)]
struct Way {
    rate: Rate,
    by: Mapping,
    offset: i128,
    /// How much shorter and longer than the grid's a period may be (of 1).
    shorter: f64,
    longer: f64,
}

impl Way {
    /// The refresh after the one at `t`: a period on, and a little nearer the grid, by
    /// whichever way round is the quicker.
    fn after(&self, t: i64) -> i64 {
        let p = self.rate.period_ns();
        let rate = self.by.rate.clamp(1.0 - MOST_RATE, 1.0 + MOST_RATE);
        let next = t + (p / rate).round() as i64;
        let back = self.rate.after(self.by.site(next) - self.offset);
        let on = p - back;
        let want = if back * self.longer < on * self.shorter {
            -back
        } else {
            on
        };
        let step = (want * GAIN).clamp(-self.shorter * p, self.longer * p);
        next + step.round() as i64
    }
}

/// The refreshes as they are steered.
#[derive(Debug)]
struct Steer {
    rate: Rate,
    /// The refresh to draw for next.
    aim: i64,
    /// The frame last handed over: when, and for which refresh.
    handed: Option<(i64, i64)>,
    /// How long a frame needs from there to its refresh, and how many said so.
    lead: f64,
    seen: u32,
    missed: u32,
}

impl Steer {
    /// A refresh at `t`, the one before it at `before`, on a screen whose shortest period is
    /// `shortest`.
    fn refreshed(&mut self, t: i64, before: Option<i64>, shortest: f64, way: &Way) {
        let Some((handed, aim)) = self.handed.filter(|(h, _)| t > *h) else {
            return;
        };
        self.handed = None;
        // (One that had to wait for the shortest period to be over says nothing of what a
        // frame needs: handed over sooner, it would only wait longer.)
        if before.is_none_or(|b| (t - b) as f64 > shortest * 1.0001) {
            self.seen = (self.seen + 1).min(10);
            let took = ((t - handed) as f64).min(MOST_LEAD_NS);
            self.lead += (took - self.lead) / f64::from(self.seen);
        }
        if ((t - aim) as f64).abs() <= OFF_NS {
            self.missed = 0;
            return;
        }
        self.missed += 1;
        if self.missed >= MISSED {
            self.missed = 0;
            self.aim = way.after(t);
        }
    }
}

/// The next refresh to draw for, in nanoseconds of the machine's steady clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aim {
    /// When it is to be, and the period.
    pub at: i64,
    pub period: Duration,
    /// When its frame is to be drawn, and when to be handed over.
    pub draw: i64,
    pub show: i64,
}

/// Where the screen is, as far as steering goes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    Window,
    Unread,
    /// Driven directly, at a mode of so many millihertz; whether it has variable refresh.
    Driven {
        mhz: u32,
        adaptive: bool,
    },
}

/// One screen's lock to the site clock.
#[derive(Debug)]
pub struct Lock {
    set: Genlock,
    place: Place,
    clock: Followed,
    /// The grid's rate, or why there is none.
    grid: Result<Rate, Why>,
    /// Why it isn't to be steered though it could be, until when.
    refused: Option<(Why, i64)>,
    /// Variable refresh is switched on.
    on: bool,
    phase: Option<Phase>,
    steer: Option<Steer>,
    /// The last refresh.
    last: Option<i64>,
    /// Locked or not, since when, and since when the refreshes say otherwise.
    locked: bool,
    since: Option<i64>,
    other: Option<i64>,
    /// Since when it is steered without being locked.
    astray: Option<i64>,
}

impl Default for Lock {
    /// A screen in a desktop's window.
    fn default() -> Self {
        Lock {
            set: Genlock::default(),
            place: Place::Window,
            clock: Followed::default(),
            grid: Err(Why::Window),
            refused: None,
            on: false,
            phase: None,
            steer: None,
            last: None,
            locked: false,
            since: None,
            other: None,
            astray: None,
        }
    }
}

impl Lock {
    /// A screen driven directly whose refreshes can't be read.
    pub fn unread(&mut self) {
        (self.place, self.grid) = (Place::Unread, Err(Why::Unread));
    }

    /// A screen driven directly, set up at a mode of `mhz` millihertz.
    pub fn screen(&mut self, mhz: u32) {
        *self = Lock {
            set: self.set,
            place: Place::Driven {
                mhz,
                adaptive: false,
            },
            clock: std::mem::take(&mut self.clock),
            grid: Err(Why::NoFeed),
            ..Lock::default()
        };
    }

    /// Whether the screen set up has variable refresh.
    pub fn can_adapt(&mut self, can: bool) {
        if let Place::Driven { adaptive, .. } = &mut self.place {
            *adaptive = can;
        }
    }

    /// Variable refresh was switched on or off.
    pub fn switched(&mut self, on: bool) {
        self.on = on;
        self.steer = None;
    }

    /// The driver refused to switch it.
    pub fn refuse(&mut self, why: String) {
        self.switched(false);
        self.refused = Some((Why::Refused(why), i64::MAX));
    }

    /// The period the screen is expected to refresh at: the grid's while it is steered, else
    /// its mode's.
    pub fn period(&self) -> Option<Duration> {
        let Place::Driven { mhz, .. } = self.place else {
            return None;
        };
        match &self.grid {
            Ok(r) if self.on => Some(Duration::from_nanos(r.period_ns().round() as u64)),
            _ => (mhz > 0).then(|| Duration::from_secs_f64(1000.0 / f64::from(mhz))),
        }
    }

    /// The grid's rate for what is shown now, or why there is none.
    fn choose(&self, shown: bool, feed: Option<f64>) -> Result<Rate, Why> {
        let (mhz, adaptive) = match self.place {
            Place::Window => return Err(Why::Window),
            Place::Unread => return Err(Why::Unread),
            Place::Driven { mhz, adaptive } => (mhz, adaptive),
        };
        if self.set.lock == GenlockMode::Off {
            return Err(Why::Off);
        }
        if let Some((why, _)) = &self.refused {
            return Err(why.clone());
        }
        if !adaptive {
            return Err(Why::Fixed);
        }
        if !shown {
            return Err(Why::NoFeed);
        }
        if self.clock.by.is_none() {
            return Err(Why::NoClock);
        }
        grid_for(f64::from(mhz) / 1000.0, feed, self.set.min_hz)
    }

    /// How things stand at `now`: the settings, the site clock as heard (`None`: none that
    /// is believed), whether pictures are shown by time and how many a second the feed says
    /// it has. Gives whether variable refresh is wanted.
    pub fn look(
        &mut self,
        set: &Genlock,
        heard: Option<Mapping>,
        shown: bool,
        feed: Option<f64>,
        now: i64,
    ) -> bool {
        if self.set != *set {
            self.set = *set;
            // (Settings changed by hand: tried again at once.)
            self.refused = None;
        }
        self.clock.hear(heard, now);
        if self
            .refused
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.refused = None;
        }
        self.grid = self.choose(shown, feed);
        if let (Ok(rate), false, false) = (&self.grid, self.locked, self.clock.held) {
            let way_there = 2.0 * rate.period_ns() * 1e6 / f64::from(self.set.most_ppm.max(1));
            let since = *self.astray.get_or_insert(now);
            if now - since > GIVE_UP_NS + way_there as i64 {
                self.refused = Some((Why::Astray, now.saturating_add(AGAIN_NS)));
                self.grid = Err(Why::Astray);
            }
        } else {
            self.astray = None;
        }
        // Measured against the grid, or against the mode's own rate where there is none.
        let rate = match (&self.grid, self.place) {
            (Ok(r), _) => Some(*r),
            (Err(_), Place::Driven { mhz, .. }) => Some(Rate::of_mode(mhz)),
            _ => None,
        };
        if self.phase.as_ref().map(|p| p.rate) != rate {
            self.phase = rate.map(Phase::new);
        }
        let stopped = self.last.is_none_or(|l| now - l > STOPPED_NS);
        let same = |s: &Steer| self.grid.as_ref() == Ok(&s.rate);
        if stopped || !self.steer.as_ref().is_some_and(same) {
            self.steer = None;
        }
        if self.steer.is_none() || self.clock.held {
            self.set_locked(false, now);
        }
        self.grid.is_ok()
    }

    fn set_locked(&mut self, locked: bool, at: i64) {
        self.other = None;
        if self.locked != locked || self.since.is_none() {
            (self.locked, self.since) = (locked, Some(at));
        }
    }

    fn offset(&self) -> i128 {
        (self.set.offset_ms * 1e6) as i128
    }

    /// The shortest period of the screen's mode, in nanoseconds.
    fn shortest(&self) -> f64 {
        match self.place {
            Place::Driven { mhz, .. } => 1e12 / f64::from(mhz.max(1)),
            _ => 0.0,
        }
    }

    /// The way the refreshes are to go, while they can be steered.
    fn way(&self) -> Option<Way> {
        let (Ok(rate), Some(by), true) = (&self.grid, self.clock.by, self.on) else {
            return None;
        };
        let most = f64::from(self.set.most_ppm) * 1e-6;
        let room = rate.period_ns() / self.shortest() - 1.0 - APART;
        Some(Way {
            rate: *rate,
            by,
            offset: self.offset(),
            shorter: most.min(room.max(50e-6)),
            longer: most,
        })
    }

    /// The screen refreshed at `t`.
    pub fn refreshed(&mut self, t: i64) {
        let before = self.last.replace(t);
        let offset = self.offset();
        if let (Some(by), Some(phase)) = (&self.clock.by, &mut self.phase) {
            phase.refreshed(by.site(t) - offset);
        }
        let shortest = self.shortest();
        if let Some(way) = self.way() {
            match &mut self.steer {
                Some(s) => s.refreshed(t, before, shortest, &way),
                // From where the screen is: its next refresh, a little nearer the grid.
                None => {
                    self.steer = Some(Steer {
                        rate: way.rate,
                        aim: way.after(t),
                        handed: None,
                        // (None yet: the first one is late by what it needs, and says so.)
                        lead: 0.0,
                        seen: 0,
                        missed: 0,
                    });
                }
            }
        }
        self.judge(t);
    }

    /// Whether it is locked, by where its refreshes are found.
    fn judge(&mut self, t: i64) {
        let Some(phase) = self.phase.as_ref().filter(|p| p.known()) else {
            return;
        };
        if self.steer.is_none() || self.clock.held {
            return;
        }
        let off = phase.off.abs();
        let (otherwise, long) = match self.locked {
            true => (off > OFF_NS, OFF_FOR_NS),
            false => (off <= ON_NS, ON_FOR_NS),
        };
        if !otherwise {
            self.other = None;
        } else if t - *self.other.get_or_insert(t) >= long {
            self.set_locked(!self.locked, t);
        }
    }

    /// The refresh to draw for next, while the screen is steered.
    pub fn plan(&mut self, now: i64) -> Option<Aim> {
        let way = self.way()?;
        let steer = self.steer.as_mut()?;
        if now - steer.aim > STOPPED_NS {
            // (Nothing was drawn for long: begun again at the next refresh.)
            self.steer = None;
            return None;
        }
        while steer.aim <= now {
            steer.aim = way.after(steer.aim);
        }
        let period = way.rate.period_ns();
        let show = steer.aim - steer.lead.min(period / 2.0) as i64;
        Some(Aim {
            at: steer.aim,
            period: Duration::from_nanos(period.round() as u64),
            draw: show - DRAW_NS.min(period as i64 / 2),
            show,
        })
    }

    /// The frame for `aim` was handed over at `at`.
    pub fn handed(&mut self, aim: &Aim, at: i64) {
        let Some(way) = self.way() else { return };
        if let Some(steer) = &mut self.steer {
            steer.handed = Some((at, aim.at));
            steer.aim = way.after(aim.at);
        }
    }

    /// For the screen's state at `now`.
    pub fn told(&self, now: i64) -> GenlockStats {
        let phase = (self.phase.as_ref()).filter(|p| p.known() && self.clock.by.is_some());
        let off_ms = phase.map(|p| (p.off / 1e3).round() / 1e3);
        let (state, reason) = match &self.grid {
            Err(why) => (why.state(), why.words()),
            Ok(_) if self.clock.held => (
                GenlockState::Holding,
                "the site clock stepped or is gone: run on at the last rate".into(),
            ),
            Ok(_) if self.locked => (GenlockState::Locked, String::new()),
            Ok(_) => (
                GenlockState::Pulling,
                "on its way to the site's moments".into(),
            ),
        };
        GenlockStats {
            state,
            locked: self.locked,
            reason,
            hz: (self.phase.as_ref()).map_or(0.0, |p| (p.rate.hz() * 1e3).round() / 1e3),
            rate_ppm: phase.map(|p| (p.ppm() * 10.0).round() / 10.0),
            phase_ms: off_ms,
            for_s: (self.since).map_or(0.0, |s| ((now - s).max(0) as f64 / 1e8).round() / 10.0),
        }
    }
}

/// The pictures' places between two of a steered screen's refreshes, evened out. On a grid
/// that stands still against them, pictures whose moments lie half-way between two refreshes
/// would go now to the one and now to the other by a hair of jitter, for as long as the feed
/// is on: one shown twice, one left out. Placed by where they lie on average they go to the
/// same one each time, and on every screen of a wall, which all have the same pictures.
#[derive(Debug, Default)]
pub struct Even {
    /// A refresh of the grid, and its period.
    grid: Option<(Instant, Duration)>,
    /// How long after a refresh the pictures lie, by how many of them, and how many in a
    /// row lay elsewhere.
    place: Option<f64>,
    seen: u32,
    odd: u32,
}

impl Even {
    /// Pictures the place goes by, and how many elsewhere in a row make another place.
    const OVER: u32 = 32;
    const ELSEWHERE: u32 = 4;

    /// The screen's refreshes now; `None`: not steered, and nothing is evened out.
    pub fn on(&mut self, grid: Option<(Instant, Duration)>) {
        if self.grid.map(|g| g.1) != grid.map(|g| g.1) {
            (self.place, self.odd) = (None, 0);
        }
        self.grid = grid;
    }

    /// The moment a picture meant for `at` is placed by.
    pub fn moment(&mut self, at: Instant) -> Instant {
        let Some((refresh, period)) = self.grid.filter(|g| !g.1.is_zero()) else {
            return at;
        };
        let p = period.as_nanos() as f64;
        let here = (ns_between(refresh, at) as f64).rem_euclid(p);
        let Some(place) = self.place else {
            (self.place, self.seen) = (Some(here), 1);
            return at;
        };
        let off = wrapped(here - place, p);
        if off.abs() > p / 4.0 {
            self.odd += 1;
            if self.odd >= Self::ELSEWHERE {
                (self.place, self.seen, self.odd) = (Some(here), 1, 0);
            }
            return at;
        }
        self.odd = 0;
        self.seen = (self.seen + 1).min(Self::OVER);
        let moved = off / f64::from(self.seen);
        self.place = Some((place + moved).rem_euclid(p));
        shifted(at, (moved - off).round() as i128)
    }
}
