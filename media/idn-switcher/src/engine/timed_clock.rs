//! The timeline the switcher's sound is mixed on, and the clocks it is
//! read from.
//!
//! The clock this machine is on can change (the site's clock has another master, or none any
//! more) or be set. Sound numbered by the one before would then lie at other moments than what
//! comes next. So the mixes have a timeline of their own, [`INNER`], that goes on evenly
//! whatever the clock does. It is the machine's clock less a fixed figure; with another clock
//! that figure is another ([`Era`]), and that is all that happens: what the rings hold stays
//! where it is, nothing is made anew, and no source is treated apart from the others.
//!
//! - The sound thread follows the clock ([`Follow`]) and tells everyone else ([`Shown`]): who
//!   reads it gets the time on the mixes' timeline and the last clocks' figures together
//!   ([`Moment`]).
//! - A source's numbers are brought to the timeline by the figure of the clock they name
//!   ([`super::timed_sound::SourceIn`]).
//! - What leaves is numbered by the machine's clock again ([`Moment::outer`]). There a change
//!   of the clock is a step in the numbers: one, at the same sample for all outputs.
//! - The machine's clock may be wrong by a millisecond or so for a second, after one bad
//!   measurement of its leader's. That is no change: the timeline goes on by the steady clock
//!   until it is right again. Who numbers sound by it meanwhile is told by how much
//!   ([`Kept::aside`]).

use super::timed_sound::TimedSettings;
use super::*;
use idn_sound::time::{Account, Clock as Counts, Ns, length_ns};
use std::sync::atomic::{AtomicUsize, fence};

/// The name of the mixes' own timeline. It never leaves this program.
pub(super) const INNER: Counts = Counts::Own(0);

/// How many clocks are known at a time: the one in force and those before it.
const ERAS: usize = 4;

/// The same clock, off by a little, is on its way back where it came nearer by more than one in
/// this many nanoseconds: a clock that is turned back goes twice as fast, and two machines'
/// steady clocks differ by less.
const COMES_BACK: i64 = 10_000;

/// A pair of readings taken further apart than this, in nanoseconds, is taken again.
const APART_NS: i64 = 50_000;

/// When the machine's clock has changed, and how sources get over it.
#[derive(Clone, Copy, Debug)]
pub(super) struct FollowSettings {
    /// A clock of the same name that is off by more than this against the machine's steady
    /// time has been set.
    pub(super) step_ns: i64,
    /// Another clock, or one that was set, is taken up once it has been so for this long: a
    /// single odd reading changes nothing.
    pub(super) lasts_ns: i64,
    /// The clock in force, off by less than this, may only have measured its leader badly once:
    /// it is given longer to come back.
    pub(super) small_ns: i64,
    /// It is taken up as it is once it has been off for this long and doesn't come nearer.
    /// Until then the timeline goes on by the steady clock. Not so long that the two come
    /// apart by [`step_ns`](Self::step_ns) meanwhile: the clock back in its place must be
    /// known for the same. (In 3 s that takes 333 millionths; real ones differ by less.)
    pub(super) small_lasts_ns: i64,
    /// How long a source is still placed by a clock that is no longer this machine's, or by
    /// its count of samples where its clock is not known here. After that it is a source on a
    /// clock of its own.
    pub(super) carry_ns: i64,
    /// The same where its clock is known here but its numbers don't go on from those before.
    pub(super) unlike_ns: i64,
    /// How long a source that is to be taken another way is taken both ways before the mixes
    /// change over: the longest delay a voice may have, and some more.
    pub(super) beside_ns: i64,
    /// How long the way before is kept up after that, for the crossfade.
    pub(super) leaving_ns: i64,
    /// Numbers go on from those before where they are this near the count of samples: two
    /// machines on one clock differ by less.
    pub(super) counts_on_ns: i64,
    /// A source's blocks are as old as before where their age changed by no more than this:
    /// the network's jitter is less.
    pub(super) as_old_ns: i64,
    /// A source whose next block comes later than this after it was due stood still: its
    /// numbers are not carried over to another clock.
    pub(super) stood_ns: i64,
}

impl Default for FollowSettings {
    fn default() -> Self {
        Self {
            step_ns: 1_000_000,
            lasts_ns: 20_000_000,
            small_ns: 5_000_000,
            small_lasts_ns: 3_000_000_000,
            carry_ns: 30_000_000_000,
            unlike_ns: 500_000_000,
            beside_ns: 3_000_000_000,
            leaving_ns: 500_000_000,
            counts_on_ns: 1_000_000,
            as_old_ns: 20_000_000,
            stood_ns: 200_000_000,
        }
    }
}

/// The time a clock was the machine's.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Era {
    clock: Counts,
    /// The clock's time less the mixes', in nanoseconds: whole samples of the program.
    shift_ns: i64,
    /// From when on, on the mixes' timeline.
    from: i64,
}

/// A length in nanoseconds as samples at `rate`, to the nearest.
fn nearest(ns: i64, rate: u32) -> i64 {
    const SECOND: i128 = 1_000_000_000;
    (i128::from(ns) * i128::from(rate) + SECOND / 2).div_euclid(SECOND) as i64
}

/// A moment on the mixes' timeline, and the clocks sound may be numbered by then.
#[derive(Clone, Copy, Debug)]
pub(super) struct Moment {
    pub(super) now: Ns,
    /// How long ago that was as this was asked, in nanoseconds ([`Shown::came`]).
    pub(super) held_ns: i64,
    /// The one in force first.
    eras: [Option<Era>; ERAS],
    /// As [`Kept::aside`].
    aside: Option<Era>,
}

impl Moment {
    /// `now` where the machine's clock is `clock` and always was.
    #[cfg(test)]
    pub(super) fn plain(now: Ns, clock: Counts) -> Moment {
        Moment {
            now,
            held_ns: 0,
            eras: Kept::first(0, now as i64, clock).eras,
            aside: None,
        }
    }

    /// What numbers of `clock` at `rate` are more than those of the mixes' timeline, in
    /// samples: for each time it was the machine's clock, the last first, and then for the
    /// time it was off for a moment. None: it is not known here.
    pub(super) fn shifts(&self, clock: Counts, rate: u32) -> impl Iterator<Item = i64> {
        self.eras
            .into_iter()
            .chain([self.aside])
            .flatten()
            .filter(move |e| e.clock.same_as(&clock))
            .map(move |e| nearest(e.shift_ns, rate))
    }

    /// The account of sound of the mixes' for whoever is outside: numbered by the clock that
    /// was the machine's at the moment the sound lies at. By that and not by when it is asked
    /// for, so that all outputs go over to another clock at the same sample.
    pub(super) fn outer(&self, inner: Account) -> Account {
        let at = inner.taken_at();
        let eras = || self.eras.iter().flatten();
        let era = eras()
            .find(|e| at >= Ns::from(e.from))
            .or_else(|| eras().next_back());
        let Some(era) = era else {
            return inner;
        };
        Account {
            first: inner.first + nearest(era.shift_ns, inner.rate),
            clock: era.clock,
            ..inner
        }
    }
}

/// What the sound thread knows of the clock.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Kept {
    /// The machine's steady time and the mixes', of one moment.
    mono: i64,
    inner: i64,
    eras: [Option<Era>; ERAS],
    /// The clock in force as it is, or was, off by a little without having been taken up;
    /// `from` is when it was last seen so. A source on this machine numbers its sound by it
    /// too, and that sound keeps its place.
    aside: Option<Era>,
    /// How often the clock was another, or was set, and by how much its time moved the last
    /// time, in nanoseconds.
    changes: u64,
    step_ns: i64,
}

const WORDS: usize = 4 + 4 * (ERAS + 1);

impl Kept {
    /// The clock first read: the mixes' numbers are its own.
    fn first(mono: i64, now: i64, clock: Counts) -> Kept {
        let mut eras = [None; ERAS];
        eras[0] = Some(Era {
            clock,
            shift_ns: 0,
            from: i64::MIN,
        });
        Kept {
            mono,
            inner: now,
            eras,
            aside: None,
            changes: 0,
            step_ns: 0,
        }
    }

    fn words(&self) -> [u64; WORDS] {
        let mut w = [0; WORDS];
        let (own, eras) = w.split_at_mut(4);
        own.copy_from_slice(&[
            self.mono as u64,
            self.inner as u64,
            self.changes,
            self.step_ns as u64,
        ]);
        let all = self.eras.iter().chain([&self.aside]);
        for (to, era) in eras.as_chunks_mut::<4>().0.iter_mut().zip(all) {
            if let Some(e) = era {
                let (kind, word) = match e.clock {
                    Counts::Unlocked => (1, 0),
                    Counts::Site(word) => (2, word),
                    Counts::Own(word) => (3, word),
                    Counts::Counted(word) => (4, word),
                };
                *to = [kind, word, e.shift_ns as u64, e.from as u64];
            }
        }
        w
    }

    fn from_words(w: &[u64; WORDS]) -> Kept {
        let (own, all) = w.split_at(4);
        let (mut eras, mut aside) = ([None; ERAS], None);
        let each = eras.iter_mut().chain([&mut aside]);
        for (era, &[kind, word, shift, from]) in each.zip(all.as_chunks::<4>().0) {
            let clock = match kind {
                0 => continue,
                1 => Counts::Unlocked,
                2 => Counts::Site(word),
                3 => Counts::Own(word),
                _ => Counts::Counted(word),
            };
            *era = Some(Era {
                clock,
                shift_ns: shift as i64,
                from: from as i64,
            });
        }
        Kept {
            mono: own[0] as i64,
            inner: own[1] as i64,
            changes: own[2],
            step_ns: own[3] as i64,
            eras,
            aside,
        }
    }
}

/// What the sound thread last said of the clock, for every other thread. Nobody waits: of two
/// copies one is read while the other is written.
pub(super) struct Shown {
    /// The copy to read.
    at: AtomicUsize,
    copies: [Copied; 2],
}

struct Copied {
    /// Odd while it is written.
    turn: AtomicU64,
    words: [AtomicU64; WORDS],
}

impl Shown {
    fn new(kept: &Kept) -> Shown {
        let shown = Shown {
            at: AtomicUsize::new(0),
            copies: [const {
                Copied {
                    turn: AtomicU64::new(0),
                    words: [const { AtomicU64::new(0) }; WORDS],
                }
            }; 2],
        };
        shown.put(kept);
        shown
    }

    /// (One writer: [`Follow`].)
    fn put(&self, kept: &Kept) {
        let next = 1 - self.at.load(Ordering::Relaxed);
        let copy = &self.copies[next];
        let turn = copy.turn.load(Ordering::Relaxed);
        copy.turn.store(turn.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        for (to, w) in copy.words.iter().zip(kept.words()) {
            to.store(w, Ordering::Relaxed);
        }
        copy.turn.store(turn.wrapping_add(2), Ordering::Release);
        self.at.store(next, Ordering::Release);
    }

    /// (Read again only where one was written meanwhile: a writer put aside half-way holds up
    /// nobody, the other copy is whole.)
    fn get(&self) -> Kept {
        loop {
            let copy = &self.copies[self.at.load(Ordering::Acquire)];
            let turn = copy.turn.load(Ordering::Acquire);
            let mut w = [0; WORDS];
            for (to, from) in w.iter_mut().zip(&copy.words) {
                *to = from.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            if turn.is_multiple_of(2) && copy.turn.load(Ordering::Relaxed) == turn {
                return Kept::from_words(&w);
            }
            std::hint::spin_loop();
        }
    }

    /// The moment the machine's steady clock showed `mono`. No lock and no memory taken.
    pub(super) fn at(&self, mono: i64) -> Moment {
        let kept = self.get();
        Moment {
            now: Ns::from(kept.inner) + Ns::from(mono) - Ns::from(kept.mono),
            held_ns: 0,
            eras: kept.eras,
            aside: kept.aside,
        }
    }

    pub(super) fn now(&self) -> Moment {
        self.at(idn_open_protocol::ptp::mono_ns())
    }

    /// The moment something came that is only looked at now.
    pub(super) fn came(&self, at: Instant) -> Moment {
        let now = idn_open_protocol::ptp::mono_ns();
        let came = mono_of(at).min(now);
        Moment {
            held_ns: now - came,
            ..self.at(came)
        }
    }

    /// For the state: whose clock the sound is numbered by, and how often that changed.
    pub(super) fn json(&self) -> Value {
        /// A step longer than this is none: the two clocks count from other beginnings.
        const HOUR: i64 = 3_600_000_000_000;
        let kept = self.get();
        let kind = match kept.eras[0].map(|e| e.clock) {
            Some(Counts::Site(_)) => "site",
            _ => "own",
        };
        let step = Some(kept.step_ns).filter(|s| kept.changes > 0 && s.abs() < HOUR);
        json!({
            "kind": kind, "changes": kept.changes,
            "step_ms": step.map(|ns| (ns as f64 / 10_000.0).round() / 100.0),
        })
    }
}

/// The machine's steady clock (`ptp::mono_ns`) at the moment `at`.
pub(super) fn mono_of(at: Instant) -> i64 {
    use idn_open_protocol::ptp::mono_ns;
    mono_by(at, || (mono_ns(), Instant::now(), mono_ns()))
}

/// The same with the clocks read by `read`: the steady clock, the other, and the steady clock
/// again. Read anew when the thread was put aside in between: the pair would be off by that.
fn mono_by(at: Instant, mut read: impl FnMut() -> (i64, Instant, i64)) -> i64 {
    let mut best = (i64::MAX, 0);
    for _ in 0..4 {
        let (before, here, after) = read();
        let since = match at.checked_duration_since(here) {
            Some(ahead) => ahead.as_nanos() as i64,
            None => -(here.duration_since(at).as_nanos() as i64),
        };
        let apart = after - before;
        if apart < best.0 {
            best = (apart, before + apart / 2 + since);
        }
        if apart < APART_NS {
            break;
        }
    }
    best.1
}

/// Another clock than the one in force, or that one set, as last read.
#[derive(Clone, Copy, Debug)]
struct Other {
    clock: Counts,
    /// Its time less the mixes', in nanoseconds.
    shift_ns: i64,
    /// Since when it has been so, on the steady clock.
    since: i64,
    /// Where it is the clock in force and off by a little: the wait for it to come back.
    small: Option<Small>,
}

/// The wait for a clock that is off by a little.
#[derive(Clone, Copy, Debug)]
struct Small {
    /// Since when, on the steady clock, and how far off the clock was then.
    from: i64,
    off_ns: i64,
}

impl Small {
    /// The wait as the clock is off by `off_ns` at `mono`. It goes on whatever the clock shows
    /// meanwhile. One that is over begins again where the clock has come nearer: it is turned
    /// back slowly. (Not for ever: each time it must be nearer still.)
    fn at(self, mono: i64, off_ns: i64, lasts_ns: i64) -> Small {
        let waited = mono - self.from;
        if waited >= lasts_ns && self.off_ns - off_ns > waited / COMES_BACK {
            return Small { from: mono, off_ns };
        }
        self
    }
}

/// The machine's clock as the sound thread follows it.
pub(super) struct Follow {
    rate: u32,
    settings: FollowSettings,
    kept: Kept,
    other: Option<Other>,
    shown: Arc<Shown>,
}

impl Follow {
    /// For a program at `rate`, the clock first read: the steady time, the clock's time then,
    /// and which clock it is.
    pub(super) fn new(
        rate: u32,
        settings: &TimedSettings,
        (mono, now, clock): (i64, Ns, Counts),
    ) -> Follow {
        let kept = Kept::first(mono, now as i64, clock);
        Follow {
            rate,
            settings: settings.follow,
            kept,
            other: None,
            shown: Arc::new(Shown::new(&kept)),
        }
    }

    pub(super) fn shown(&self) -> Arc<Shown> {
        self.shown.clone()
    }

    /// The clock read again, once a turn of the sound thread. Gives the time on the mixes'
    /// timeline, which goes on evenly also as the clock changes.
    pub(super) fn read(&mut self, (mono, now, clock): (i64, Ns, Counts)) -> Ns {
        let (s, now) = (self.settings, now as i64);
        let passed = (mono - self.kept.mono).max(0);
        // Where the timeline is by the steady clock alone.
        let on = self.kept.inner + passed;
        let shift = now.saturating_sub(on);
        // (The two clocks run a little unlike: after a long turn they are that much apart.)
        let near = s.step_ns + passed / 1_000;
        let same = |of: Counts, by: i64| of == clock && shift.saturating_sub(by).abs() <= near;
        self.kept.inner = on;
        match self.kept.eras[0] {
            Some(e) if same(e.clock, e.shift_ns) => {
                self.kept.inner = now - e.shift_ns;
                self.other = None;
            }
            era => {
                let before = self.other;
                let since = before
                    .filter(|o| same(o.clock, o.shift_ns))
                    .map_or(mono, |o| o.since);
                let small = era
                    .filter(|e| e.clock == clock)
                    .map(|e| shift.saturating_sub(e.shift_ns).saturating_abs())
                    .filter(|off| *off < s.small_ns)
                    .map(|off_ns| match before.and_then(|o| o.small) {
                        Some(wait) => wait.at(mono, off_ns, s.small_lasts_ns),
                        None => Small { from: mono, off_ns },
                    });
                self.other = Some(Other {
                    clock,
                    shift_ns: shift,
                    since,
                    small,
                });
                let lasted = mono - since >= s.lasts_ns;
                if let Some(wait) = small {
                    // (Its figure stays as it was first seen: sources go by it, and what the
                    // steady clock is off by after the wait is no part of the clock's step.)
                    let aside = match self.kept.aside {
                        Some(a) if same(a.clock, a.shift_ns) => a.shift_ns,
                        _ => length_ns(nearest(shift, self.rate), self.rate),
                    };
                    self.kept.aside = Some(Era {
                        clock,
                        shift_ns: aside,
                        from: on,
                    });
                    if lasted && mono - wait.from >= s.small_lasts_ns {
                        self.change(clock, aside);
                        self.kept.aside = None;
                    }
                } else if lasted {
                    self.change(clock, shift);
                }
            }
        }
        self.kept.mono = self.kept.mono.max(mono);
        // Clocks that are no longer the machine's for long enough are let go.
        for i in 1..ERAS {
            let ended = self.kept.eras[i - 1].map(|e| e.from);
            if ended.is_none_or(|at| self.kept.inner.saturating_sub(at) >= s.carry_ns) {
                self.kept.eras[i] = None;
            }
        }
        let inner = self.kept.inner;
        self.kept
            .aside
            .take_if(|a| inner.saturating_sub(a.from) >= s.carry_ns);
        self.shown.put(&self.kept);
        Ns::from(self.kept.inner)
    }

    /// The machine is on `clock` from now on, whose time is `shift` more than the mixes'.
    fn change(&mut self, clock: Counts, shift: i64) {
        // (Whole samples: a number of the one is a number of the other.)
        let shift_ns = length_ns(nearest(shift, self.rate), self.rate);
        let before = self.kept.eras[0].map_or(0, |e| e.shift_ns);
        self.kept.eras.rotate_right(1);
        self.kept.eras[0] = Some(Era {
            clock,
            shift_ns,
            from: self.kept.inner,
        });
        self.kept.changes += 1;
        self.kept.step_ns = shift_ns.saturating_sub(before);
        self.other = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound::time::{sample_at, start_of};

    const RATE: u32 = 48_000;
    const MS: i64 = 1_000_000;
    const ONE: Counts = Counts::Site(7);
    const TWO: Counts = Counts::Site(8);
    /// The first clock's time when the steady clock shows 0.
    const T0: i64 = 1_000_000 * MS;

    /// The clock read each millisecond of the steady clock from `from` to `to`, `of` saying
    /// which it is and what it is ahead of the first one's by then. Gives the last time.
    fn read(f: &mut Follow, (from, to): (i64, i64), of: impl Fn(i64) -> (Counts, i64)) -> Ns {
        let mut last = 0;
        for ms in from..=to {
            let (clock, ahead) = of(ms);
            last = f.read((ms * MS, Ns::from(T0 + ms * MS + ahead), clock));
            let even = Ns::from(T0 + ms * MS);
            assert!((last - even).abs() < 21_000, "uneven at {ms} ms: {last}");
        }
        last
    }

    fn follow() -> Follow {
        Follow::new(RATE, &TimedSettings::default(), (0, Ns::from(T0), ONE))
    }

    /// Another clock, by nothing, by 3 ms, by 2 s and by a time from another beginning, and
    /// the same clock set: the mixes' time goes on evenly, one change is counted, and numbers
    /// of both clocks lead to the same moment.
    #[test]
    fn the_timeline_goes_on_over_a_change_of_the_clock() {
        let far = 1_700_000_000_000 * MS;
        for (clock, ahead) in [
            (TWO, 0),
            (TWO, 3 * MS),
            (TWO, 2_000 * MS),
            (TWO, -2_000 * MS),
            (TWO, far),
            (ONE, 2_000 * MS),
            (ONE, -7 * MS),
        ] {
            let mut f = follow();
            read(&mut f, (1, 100), |_| (ONE, 0));
            read(&mut f, (101, 1_000), |_| (clock, ahead));
            let m = f.shown().at(1_000 * MS);
            assert_eq!(m.now, Ns::from(T0 + 1_000 * MS));
            let shifts: Vec<i64> = m.shifts(clock, RATE).collect();
            assert_eq!(shifts[0], ahead / MS * 48, "{clock:?} {ahead}");
            assert_eq!(m.shifts(ONE, RATE).last(), Some(0));
            assert_eq!(f.kept.changes, 1);
            assert_eq!(f.kept.step_ns, ahead);
        }
    }

    /// What leaves is numbered by the clock of the moment it lies at: one step, at the change,
    /// whenever it is asked for.
    #[test]
    fn what_leaves_has_one_step_in_its_numbers() {
        let mut f = follow();
        read(&mut f, (1, 100), |_| (ONE, 0));
        read(&mut f, (101, 200), |_| (TWO, 2_000 * MS));
        let m = f.shown().now();
        let from = f.kept.eras[0].expect("there").from;
        let first = sample_at(Ns::from(from), RATE);
        let outer = |n| m.outer(Account::taken(n, RATE, INNER).after(5));
        let before = outer(first - 1);
        assert_eq!((before.first, before.clock), (first - 1, ONE));
        let after = outer(first + 1);
        assert_eq!((after.first, after.clock), (first + 1 + 96_000, TWO));
        assert_eq!((after.rate, after.added_ns), (RATE, 5));
        assert!(start_of(first + 1, RATE) >= Ns::from(from));
    }

    /// A few odd readings (a clock that is being changed over) change nothing.
    #[test]
    fn a_short_flicker_is_no_change() {
        let mut f = follow();
        read(&mut f, (1, 500), |ms| match ms % 40 {
            0..10 => (TWO, 5_000 * MS),
            _ => (ONE, 0),
        });
        assert_eq!(f.kept.changes, 0);
        assert_eq!(f.shown().now().shifts(TWO, RATE).count(), 0);
    }

    /// The clock read each millisecond of the steady clock from `from` to `to`, being `ahead`
    /// nanoseconds ahead of the steady one's line by then. Gives the mixes' time at each.
    fn lines(
        f: &mut Follow,
        (from, to): (i64, i64),
        ahead: impl Fn(i64) -> i64,
    ) -> Vec<(i64, i64)> {
        (from..=to)
            .map(|ms| {
                let now = T0 + ms * MS + ahead(ms);
                (ms, f.read((ms * MS, Ns::from(now), ONE)) as i64)
            })
            .collect()
    }

    /// The clock is off by a little over a millisecond, for a second or nearly three, and back:
    /// one bad measurement. The mixes' time goes on by the steady clock to the nanosecond, then
    /// follows the clock again, and nothing has changed. So too where the two clocks come apart
    /// meanwhile, by 200 millionths.
    #[test]
    fn a_short_small_step_of_the_clock_is_no_change() {
        for (step, last, ppm) in [
            (1_200_000, 1_100, 0),
            (-1_190_000, 1_100, 0),
            (1_200_000, 3_000, 200),
            (-1_200_000, 3_000, -200),
        ] {
            let mut f = follow();
            let runs = |ms: i64| ms * ppm;
            lines(&mut f, (1, 100), runs);
            let was = T0 + 100 * MS + runs(100);
            for (ms, inner) in lines(&mut f, (101, last), |ms| runs(ms) + step) {
                assert_eq!(inner, was + (ms - 100) * MS, "{step}, {ppm}: at {ms} ms");
            }
            assert_eq!(f.shown.get(), f.kept);
            for (ms, inner) in lines(&mut f, (last + 1, 10_000), runs) {
                assert_eq!(inner, T0 + ms * MS + runs(ms), "{step}, {ppm}: at {ms} ms");
            }
            assert_eq!((f.kept.changes, f.kept.step_ns), (0, 0));
            assert_eq!(f.kept.eras.iter().flatten().count(), 1);
            assert!(f.other.is_none());
        }
    }

    /// A clock off by a little that stays so is taken up after the longer wait, once; one off
    /// by more, and another clock whatever its time, after the short one.
    #[test]
    fn how_long_a_step_must_last_goes_by_its_size() {
        for (clock, ahead, taken) in [
            (ONE, 1_200_000, 3_101),
            (ONE, -4_900_000, 3_101),
            (ONE, 6 * MS, 121),
            (TWO, 1_200_000, 121),
            (TWO, 0, 121),
        ] {
            let mut f = follow();
            read(&mut f, (1, 100), |_| (ONE, 0));
            read(&mut f, (101, taken - 1), |_| (clock, ahead));
            assert_eq!(f.kept.changes, 0, "{clock:?} {ahead}: too soon");
            read(&mut f, (taken, 10_000), |_| (clock, ahead));
            assert_eq!(f.kept.changes, 1, "{clock:?} {ahead}");
            let samples = nearest(ahead, RATE);
            let era = Era {
                clock,
                shift_ns: length_ns(samples, RATE),
                from: T0 + taken * MS,
            };
            assert_eq!(f.kept.eras[0], Some(era));
            assert_eq!(f.kept.step_ns, era.shift_ns);
            let m = f.shown().at(10_000 * MS);
            assert_eq!(m.shifts(clock, RATE).next(), Some(samples));
            assert_eq!(m.shifts(ONE, RATE).last(), Some(0));
        }
    }

    /// A clock that was put 2 ms off and is turned back at 200 millionths is on its way back
    /// for as long as that takes, and no change; the wait for it is not over in between.
    #[test]
    fn a_clock_on_its_way_back_is_waited_for() {
        let mut f = follow();
        lines(&mut f, (1, 100), |_| 0);
        let off = |ms: i64| (2 * MS - (ms - 101) * 200).max(0);
        let inner = lines(&mut f, (101, 12_000), off);
        assert_eq!((f.kept.changes, f.kept.step_ns), (0, 0));
        // By the steady clock until the clock is as near as one that is followed (5 s), then
        // with the clock.
        for (ms, inner) in inner {
            let even = T0 + ms * MS;
            let waits = off(ms) > f.settings.step_ns + MS / 1_000;
            assert_eq!(inner, even + if waits { 0 } else { off(ms) }, "at {ms} ms");
        }
    }

    /// A clock that is off by a little, each half second by another figure, is taken up after
    /// the wait all the same: that doesn't begin again with each.
    #[test]
    fn a_wait_is_not_begun_again_by_another_small_step() {
        let mut f = follow();
        lines(&mut f, (1, 100), |_| 0);
        let off = |ms: i64| [1_200_000, 3 * MS][((ms - 101) / 500 % 2) as usize];
        lines(&mut f, (101, 3_100), off);
        assert_eq!(f.kept.changes, 0);
        // (At the end of the wait it has just become another: that must last a little too.)
        lines(&mut f, (3_101, 3_121), off);
        assert_eq!(f.kept.changes, 1);
    }

    /// The time a clock showed while it was off is known to the sources for as long as they
    /// may still go by it, and then forgotten.
    #[test]
    fn what_a_clock_was_off_by_is_known_for_a_while() {
        let mut f = follow();
        lines(&mut f, (1, 100), |_| 0);
        lines(&mut f, (101, 1_100), |_| 3 * MS);
        let known = |f: &Follow| f.shown().now().shifts(ONE, RATE).collect::<Vec<_>>();
        assert_eq!(known(&f), [0, 144]);
        let carry = f.settings.carry_ns / MS;
        lines(&mut f, (1_101, 1_099 + carry), |_| 0);
        assert_eq!(known(&f), [0, 144]);
        lines(&mut f, (1_100 + carry, 1_100 + carry), |_| 0);
        assert_eq!(known(&f), [0]);
    }

    /// A clock that runs a little faster than the steady one is followed and is no change; the
    /// one before a change is forgotten after a while.
    #[test]
    fn a_clock_is_followed_and_an_old_one_forgotten() {
        let mut f = follow();
        // 100 millionths fast.
        read(&mut f, (1, 200), |ms| (ONE, ms * 100));
        assert_eq!(f.kept.changes, 0);
        assert_eq!(f.kept.inner, T0 + 200 * MS + 20_000);
        read(&mut f, (201, 300), |_| (TWO, 0));
        assert_eq!(f.kept.eras.iter().flatten().count(), 2);
        let carry = f.settings.carry_ns / MS;
        read(&mut f, (301, 300 + carry), |_| (TWO, 0));
        assert_eq!(f.kept.eras.iter().flatten().count(), 1);
        assert_eq!(f.shown().now().shifts(ONE, RATE).count(), 0);
    }

    /// What is told to the other threads is what the sound thread knows.
    #[test]
    fn everything_known_is_told() {
        let mut f = follow();
        read(&mut f, (1, 100), |_| (ONE, 0));
        read(&mut f, (101, 200), |_| (Counts::Own(u64::MAX), -7 * MS));
        read(&mut f, (201, 300), |_| (Counts::Unlocked, 0));
        assert_eq!(f.shown.get(), f.kept);
        let v = f.shown().json();
        assert_eq!(
            v,
            json!({"kind": "own", "changes": 2, "step_ms": 7.0}),
            "{v}"
        );
    }

    /// The steady time of a moment is right although the thread was put aside between two of
    /// the readings.
    #[test]
    fn a_pause_between_two_readings_shifts_nothing() {
        let base = Instant::now();
        let ms = Duration::from_millis;
        // The steady clock shows 1 s at `base`; the first two times the thread was put aside.
        let mut reads = [(0, 40, 40), (50, 50, 90), (100, 100, 100)].into_iter();
        let at = mono_by(base + ms(7), || {
            let (before, here, after) = reads.next().expect("no more are needed");
            let mono = |t: i64| (1_000 + t) * MS;
            (mono(before), base + ms(here), mono(after))
        });
        assert_eq!(at, 1_007 * MS);
        let early = mono_by(base, || (1_020 * MS, base + ms(20), 1_020 * MS));
        assert_eq!(early, 1_000 * MS);
    }
}
