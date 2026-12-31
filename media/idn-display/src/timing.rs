//! Pictures by time (idn-display.md §D.8.7): a wall's pictures each shown at the refresh
//! nearest its moment, not at the first refresh after it is handed over.
//!
//! A synced input hands its pictures over a refresh and a little early
//! ([`ScreenClock::lead`]); they wait in a [`Queue`] (three at most, by moment), and at each
//! refresh [`choose`] picks the newest one due by the next refresh plus half a period. The
//! next refresh comes from a [`RefreshClock`] fed with the times refreshes happened (the
//! vertical blanks of a screen driven directly). Until it has enough of them, or when they
//! stop, pictures are shown when their moment has come, as before.

// (The refreshes are read on Linux only, through KMS: elsewhere the clock is never fed.)
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use idn_common::sync::LockOk as _;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// Pictures waiting for their refresh, at most.
pub const QUEUE: usize = 3;

/// Refresh times kept, and how many are needed before they are trusted.
const READINGS: usize = 16;
const MIN_READINGS: usize = 8;

/// Refresh times older than this (the newest), or a gap this long between two: not used
/// (the screen stopped, or nothing synced was shown meanwhile).
const STALE: Duration = Duration::from_millis(500);

/// A picture handed over a refresh plus this early: its time from the input to the queue
/// (the GPU's reconstruction, a tone map) with room to spare.
pub(crate) const LEAD_SLACK: Duration = Duration::from_millis(5);

/// A draw this close to the next refresh is not made for it (it would miss it and show
/// a refresh later): the refresh's own wake draws for the one after. At most half the
/// period ([`present_margin`]).
const PRESENT_MARGIN: Duration = Duration::from_millis(4);

/// [`PRESENT_MARGIN`] on a screen refreshing every `period`: half of it where that is less
/// (from 125 Hz up), or no draw would ever be early enough on a 250 Hz screen.
fn present_margin(period: Duration) -> Duration {
    PRESENT_MARGIN.min(period / 2)
}

/// The index of the picture to show at `refresh` among pictures whose moments are
/// `moments` (oldest first; `None`: a picture with no moment, due at once): the newest
/// one due by `refresh` plus half of `period`, so none is ever shown more than half a
/// refresh before its moment. `None`: none is due (what is on the screen stays). With no
/// moments at all, the newest.
pub fn choose(
    moments: impl IntoIterator<Item = Option<Instant>>,
    refresh: Instant,
    period: Duration,
) -> Option<usize> {
    let by = refresh + period / 2;
    let mut out = None;
    for (k, m) in moments.into_iter().enumerate() {
        if m.is_none_or(|at| at <= by) {
            out = Some(k);
        }
    }
    out
}

/// A synced input's pictures waiting for their refresh, by moment: at most [`QUEUE`], the
/// one with the earliest moment dropped when another comes.
pub struct Queue<T> {
    items: VecDeque<(Instant, T)>,
    /// Pictures never shown: dropped when the queue was full, or passed over for a newer
    /// one due by the same refresh.
    pub skipped: u64,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Queue {
            items: VecDeque::with_capacity(QUEUE + 1),
            skipped: 0,
        }
    }
}

impl<T> Queue<T> {
    /// Adds `item`, to be shown at about `at`, in its place by moment.
    pub fn push(&mut self, at: Instant, item: T) {
        let k = self.items.partition_point(|(a, _)| *a <= at);
        self.items.insert(k, (at, item));
        while self.items.len() > QUEUE {
            self.items.pop_front();
            self.skipped += 1;
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The earliest moment waiting.
    pub fn first(&self) -> Option<Instant> {
        self.items.front().map(|(a, _)| *a)
    }

    /// The picture [`choose`] gives for `refresh`, with its moment; the older ones are
    /// dropped (they would never be shown now).
    pub fn take(&mut self, refresh: Instant, period: Duration) -> Option<(Instant, T)> {
        let k = choose(self.items.iter().map(|(a, _)| Some(*a)), refresh, period)?;
        self.skipped += k as u64;
        self.items.drain(..k);
        self.items.pop_front()
    }
}

/// `b - a` in nanoseconds, signed.
pub(crate) fn ns_between(a: Instant, b: Instant) -> i128 {
    if b >= a {
        b.duration_since(a).as_nanos() as i128
    } else {
        -(a.duration_since(b).as_nanos() as i128)
    }
}

/// `t` moved by `ns` nanoseconds (either way).
pub(crate) fn shifted(t: Instant, ns: i128) -> Instant {
    let d = Duration::from_nanos(ns.unsigned_abs().min(u64::MAX as u128) as u64);
    if ns >= 0 {
        t.checked_add(d).unwrap_or(t)
    } else {
        t.checked_sub(d).unwrap_or(t)
    }
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

/// When a screen refreshes, from the times refreshes happened: the period, and the next
/// refresh after a given time. A missed reading (a gap of two periods or more) counts as
/// that many periods; a reading off by jitter is outvoted (medians over the last
/// [`READINGS`]).
#[derive(Debug, Clone, Default)]
pub struct RefreshClock {
    seen: VecDeque<Instant>,
    /// The period the screen's mode gives, when known: what a gap is counted in.
    nominal: Option<Duration>,
}

impl RefreshClock {
    pub fn new(nominal: Option<Duration>) -> RefreshClock {
        RefreshClock {
            seen: VecDeque::with_capacity(READINGS + 1),
            nominal: nominal.filter(|p| !p.is_zero()),
        }
    }

    /// A refresh happened at `t`. One no later than the newest is ignored; one after a
    /// long gap starts again.
    pub fn push(&mut self, t: Instant) {
        if let Some(&last) = self.seen.back() {
            if t <= last {
                return;
            }
            if t.duration_since(last) > STALE {
                self.seen.clear();
            }
        }
        self.seen.push_back(t);
        while self.seen.len() > READINGS {
            self.seen.pop_front();
        }
    }

    /// The refreshes' grid: the first reading, the grid's offset from it and the period
    /// (ns). Each reading is given its refresh's number, counted from the first (a gap of
    /// two periods: two); the period is the median slope over pairs at least half the
    /// readings' span apart (Theil–Sen), the offset the median of every reading's distance
    /// from the grid. `None` with fewer than [`MIN_READINGS`] readings, or a period no
    /// screen has (outside 2–100 ms).
    fn fit(&self) -> Option<(Instant, f64, f64)> {
        if self.seen.len() < MIN_READINGS {
            return None;
        }
        let base = *self.seen.front()?;
        let xs: Vec<f64> = self
            .seen
            .iter()
            .map(|&t| t.duration_since(base).as_nanos() as f64)
            .collect();
        let unit = match self.nominal {
            Some(p) => p.as_nanos() as f64,
            None => median(xs.windows(2).map(|w| w[1] - w[0]).collect())?,
        };
        if unit <= 0.0 {
            return None;
        }
        // (Number, time) of each reading; one less than half a period after the one
        // before is the same refresh read twice: left out.
        let mut pts = vec![(0.0f64, 0.0f64)];
        let (mut n, mut prev) = (0.0, 0.0);
        for &x in &xs[1..] {
            let k = ((x - prev) / unit).round();
            if k < 1.0 {
                continue;
            }
            n += k;
            prev = x;
            pts.push((n, x));
        }
        if pts.len() < MIN_READINGS {
            return None;
        }
        let mut slopes = Vec::new();
        for (i, a) in pts.iter().enumerate() {
            for b in &pts[i + 1..] {
                let dn = b.0 - a.0;
                if dn * 2.0 >= n {
                    slopes.push((b.1 - a.1) / dn);
                }
            }
        }
        let p = median(slopes)?;
        if !(2e6..=1e8).contains(&p) {
            return None;
        }
        let offset = median(pts.iter().map(|(k, x)| x - k * p).collect())?;
        Some((base, offset, p))
    }

    /// The refresh period, once known ([`RefreshClock::fit`]).
    pub fn period(&self) -> Option<Duration> {
        self.fit()
            .map(|(_, _, p)| Duration::from_nanos(p.round() as u64))
    }

    /// The next refresh after `t` (one within a microsecond after `t` counts as `t`'s
    /// own: the one after it); `None` until the clock is known, or when its newest
    /// reading is older than [`STALE`] at `t`.
    pub fn next_after(&self, t: Instant) -> Option<Instant> {
        let last = *self.seen.back()?;
        if t.saturating_duration_since(last) > STALE {
            return None;
        }
        let (base, offset, p) = self.fit()?;
        let d = ns_between(base, t) as f64 - offset;
        let n = ((d + 1000.0) / p).floor() + 1.0;
        Some(shifted(base, (offset + n * p).round() as i128))
    }
}

/// What a screen showing pictures by time draws now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The refreshes aren't known (yet, or any more): the pictures whose moment has come
    /// by this time, shown at the next refresh, as before.
    Now(Instant),
    /// The picture due by this refresh (the next one), refreshes `period` apart.
    Refresh(Instant, Duration),
    /// Too close to the next refresh to draw for it: nothing now; the refresh's wake
    /// draws for the one after.
    Wait,
}

/// What `clock` says to draw at `now`.
pub fn target(clock: &RefreshClock, now: Instant) -> Target {
    match (clock.next_after(now), clock.period()) {
        (Some(next), Some(p)) if next.duration_since(now) >= present_margin(p) => {
            Target::Refresh(next, p)
        }
        (Some(_), Some(_)) => Target::Wait,
        _ => Target::Now(now),
    }
}

/// The refresh a picture meant for `refresh` reaches when its draw was handed to the GPU
/// at `submitted`: that one, or (handed over after it) the first after.
pub fn shown_at(refresh: Instant, period: Duration, submitted: Instant) -> Instant {
    if submitted <= refresh || period.is_zero() {
        return refresh;
    }
    let pn = period.as_nanos() as i128;
    let n = ns_between(refresh, submitted).div_euclid(pn) + 1;
    shifted(refresh, n * pn)
}

/// How pictures shown by time met their moments: counts and the distance, ms.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Timing {
    pub early: u64,
    pub on_time: u64,
    pub late: u64,
    sum_ms: f64,
    pub worst_ms: f64,
}

impl Timing {
    /// A picture shown `off_ms` after its moment (negative: before) on a screen
    /// refreshing every `period_ms`.
    pub fn record(&mut self, off_ms: f64, period_ms: f64) {
        // (A hair of rounding over half a refresh is still on time.)
        let half = period_ms / 2.0 + 0.05;
        if off_ms < -half {
            self.early += 1;
        } else if off_ms > half {
            self.late += 1;
        } else {
            self.on_time += 1;
        }
        self.sum_ms += off_ms;
        if off_ms.abs() > self.worst_ms.abs() {
            self.worst_ms = off_ms;
        }
    }

    /// The pictures counted.
    pub fn count(&self) -> u64 {
        self.early + self.on_time + self.late
    }

    pub fn mean_ms(&self) -> f64 {
        match self.count() {
            0 => 0.0,
            n => self.sum_ms / n as f64,
        }
    }
}

/// `b - a`, ms.
pub fn ms_between(a: Instant, b: Instant) -> f64 {
    ns_between(a, b) as f64 / 1e6
}

/// A screen's refreshes as its loop and its refresh reader share them, and whether the
/// reader is wanted (a synced feed is shown: else it reads nothing and wakes no one).
pub struct ScreenClock {
    clock: Mutex<RefreshClock>,
    pub wanted: AtomicBool,
}

impl ScreenClock {
    /// For a screen whose mode refreshes every `nominal`.
    pub fn new(nominal: Duration) -> ScreenClock {
        ScreenClock {
            clock: Mutex::new(RefreshClock::new(Some(nominal))),
            wanted: AtomicBool::new(false),
        }
    }

    /// A new mode: its period, the readings of the old one dropped.
    pub fn set_nominal(&self, nominal: Duration) {
        *self.clock.lock_ok() = RefreshClock::new(Some(nominal));
    }

    /// How early a synced input hands its pictures over: a refresh (the mode's) and a
    /// little more.
    pub fn lead(&self) -> Duration {
        self.clock.lock_ok().nominal.unwrap_or(Duration::ZERO) + LEAD_SLACK
    }

    /// A refresh happened at `t`.
    pub fn reading(&self, t: Instant) {
        self.clock.lock_ok().push(t);
    }

    /// What to draw at `now` ([`target`]).
    pub fn target(&self, now: Instant) -> Target {
        target(&self.clock.lock_ok(), now)
    }

    /// The measured period, once known and fresh.
    pub fn period(&self, now: Instant) -> Option<Duration> {
        let c = self.clock.lock_ok();
        c.next_after(now).and(c.period())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P60: Duration = Duration::from_nanos(16_683_350);

    fn ms(x: f64) -> Duration {
        Duration::from_secs_f64(x / 1000.0)
    }

    #[test]
    fn a_picture_is_never_shown_more_than_half_a_refresh_early() {
        let t0 = Instant::now();
        let r = t0 + ms(100.0);
        // Its moment 8 ms after the refresh (under half of 16.7): shown at it.
        assert_eq!(choose([Some(r + ms(8.0))], r, P60), Some(0));
        // 9 ms after (over half): not yet.
        assert_eq!(choose([Some(r + ms(9.0))], r, P60), None);
        // Of several due, the newest; one not yet due is left.
        let m = [Some(r - ms(20.0)), Some(r + ms(1.0)), Some(r + ms(17.0))];
        assert_eq!(choose(m, r, P60), Some(1));
        // Nothing waiting: nothing.
        assert_eq!(choose(std::iter::empty(), r, P60), None);
        // No moments at all (an unsynced input): the newest, as before.
        assert_eq!(choose([None, None, None], r, P60), Some(2));
    }

    #[test]
    fn the_queue_keeps_three_by_moment_and_never_shows_one_twice() {
        let t0 = Instant::now();
        let mut q = Queue::default();
        // Out of order: kept by moment.
        q.push(t0 + ms(40.0), "c");
        q.push(t0 + ms(20.0), "b");
        q.push(t0 + ms(60.0), "d");
        assert_eq!(q.first(), Some(t0 + ms(20.0)));
        // A fourth: the earliest dropped.
        q.push(t0, "a");
        assert_eq!(q.len(), 3);
        assert_eq!(q.skipped, 1);
        assert_eq!(q.first(), Some(t0 + ms(20.0)));
        // At a refresh 41 ms in: "c" (due by 49.3), "b" passed over, "d" left.
        let r = t0 + ms(41.0);
        assert_eq!(q.take(r, P60), Some((t0 + ms(40.0), "c")));
        assert_eq!(q.skipped, 2);
        // The same refresh again: nothing new (the one shown stays).
        assert_eq!(q.take(r, P60), None);
        // The next refresh: "d".
        assert_eq!(q.take(r + P60, P60).map(|x| x.1), Some("d"));
        assert!(q.is_empty());
    }

    /// Readings every `p` from `t0`, `n` of them, each moved by `jitter(k)` ms, those in
    /// `missed` left out.
    fn fed(
        t0: Instant,
        p: Duration,
        n: u32,
        jitter: impl Fn(u32) -> f64,
        missed: &[u32],
    ) -> RefreshClock {
        let mut c = RefreshClock::new(Some(Duration::from_micros(16_667)));
        for k in 0..n {
            if missed.contains(&k) {
                continue;
            }
            let j = jitter(k);
            let t = t0 + p * k;
            c.push(if j >= 0.0 { t + ms(j) } else { t - ms(-j) });
        }
        c
    }

    #[test]
    fn the_clock_waits_for_enough_readings_and_goes_stale() {
        let t0 = Instant::now();
        let c = fed(t0, P60, 5, |_| 0.0, &[]);
        assert_eq!(c.period(), None);
        assert_eq!(target(&c, t0 + ms(70.0)), Target::Now(t0 + ms(70.0)));
        let c = fed(t0, P60, 16, |_| 0.0, &[]);
        let last = t0 + P60 * 15;
        assert!(c.next_after(last + ms(1.0)).is_some());
        // Nothing read for over half a second: as before.
        assert_eq!(c.next_after(last + ms(600.0)), None);
        // A long gap starts the readings again.
        let mut c = c;
        c.push(last + ms(900.0));
        assert_eq!(c.period(), None);
    }

    #[test]
    fn the_period_and_the_next_refresh_survive_a_missed_refresh() {
        let t0 = Instant::now();
        // 59.94 Hz, readings 3 and 9 missed (gaps of two periods).
        let c = fed(t0, P60, 18, |_| 0.0, &[3, 9]);
        let p = c.period().expect("enough readings");
        assert!(ns_between(t0, t0 + p).abs_diff(P60.as_nanos() as i128) < 1_000);
        // The next refresh after a time between two: on the grid.
        let at = t0 + P60 * 17 + ms(5.0);
        let next = c.next_after(at).unwrap();
        assert!(ms_between(t0 + P60 * 18, next).abs() < 0.01, "{next:?}");
        // Exactly on a refresh: the one after.
        let next = c.next_after(t0 + P60 * 17).unwrap();
        assert!(ms_between(t0 + P60 * 18, next).abs() < 0.01);
    }

    #[test]
    fn jitter_is_outvoted() {
        let t0 = Instant::now();
        // ±1.5 ms of jitter on most readings (a desktop's), one 4 ms off.
        let jitter = |k: u32| match k {
            11 => 4.0,
            k => [0.0, 1.5, -1.0, 0.5, -1.5, 1.0, -0.5][k as usize % 7],
        };
        let c = fed(t0, P60, 16, jitter, &[]);
        let p = c.period().unwrap();
        assert!(
            (p.as_secs_f64() - P60.as_secs_f64()).abs() < 0.000_15,
            "{p:?}"
        );
        // The next refresh within a tenth of one.
        let next = c.next_after(t0 + P60 * 15 + ms(2.0)).unwrap();
        assert!(ms_between(t0 + P60 * 16, next).abs() < 1.6, "{next:?}");
    }

    #[test]
    fn a_draw_too_close_to_the_refresh_waits_for_it() {
        let t0 = Instant::now();
        let c = fed(t0, P60, 16, |_| 0.0, &[]);
        let last = t0 + P60 * 15;
        // Just after a refresh: for the next.
        match target(&c, last + ms(1.0)) {
            Target::Refresh(r, p) => {
                assert!(ms_between(last + P60, r).abs() < 0.01);
                assert!(ms_between(t0 + P60, t0 + p).abs() < 0.01);
            }
            other => panic!("{other:?}"),
        }
        // 2 ms before the next: not for it.
        assert_eq!(target(&c, last + P60 - ms(2.0)), Target::Wait);
    }

    /// On a fast screen a draw just after a refresh is made for the next one (with 4 ms
    /// asked of a 4 ms period, none ever was).
    #[test]
    fn a_fast_screen_is_drawn_for_its_next_refresh() {
        let t0 = Instant::now();
        for hz in [240.0, 250.0, 360.0] {
            let p = Duration::from_secs_f64(1.0 / hz);
            let mut c = RefreshClock::new(Some(p));
            for k in 0..16 {
                c.push(t0 + p * k);
            }
            let last = t0 + p * 15;
            assert!(
                matches!(target(&c, last + ms(0.5)), Target::Refresh(..)),
                "{hz} Hz"
            );
            assert_eq!(target(&c, last + p - ms(0.5)), Target::Wait, "{hz} Hz");
        }
    }

    #[test]
    fn a_late_draw_reaches_the_refresh_after() {
        let t0 = Instant::now();
        let r = t0 + ms(50.0);
        assert_eq!(shown_at(r, P60, r - ms(3.0)), r);
        assert_eq!(shown_at(r, P60, r + ms(1.0)), r + P60);
        assert_eq!(shown_at(r, P60, r + P60 + ms(1.0)), r + P60 * 2);
    }

    #[test]
    fn timing_counts_against_half_a_refresh() {
        let mut t = Timing::default();
        let p = 16.68;
        t.record(-8.3, p);
        t.record(2.0, p);
        t.record(12.0, p);
        t.record(-9.0, p);
        assert_eq!((t.early, t.on_time, t.late), (1, 2, 1));
        assert_eq!(t.count(), 4);
        assert_eq!(t.worst_ms, 12.0);
        assert!((t.mean_ms() - (-8.3 + 2.0 + 12.0 - 9.0) / 4.0).abs() < 1e-9);
    }
}
