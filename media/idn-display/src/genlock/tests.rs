//! The lock on pretend time: a screen with variable refresh, the site clock as the machine's
//! Node says it, and the loop that draws for each refresh.

use super::*;
use crate::timing::Queue;

const S: i64 = 1_000_000_000;
/// Where site time stands when the machine's clock is at 0.
const SITE: i128 = 1_790_000_000 * 1_000_000_000;
const NTSC: Rate = Rate::new(60_000, 1001);

fn clock(ahead_ns: i128, rate: f64) -> Mapping {
    Mapping {
        mono_ns: 0,
        site_ns: SITE + ahead_ns,
        rate,
    }
}

/// How far `t` lies from the grid of `rate` by the clock `by`, in nanoseconds.
fn off(rate: Rate, by: &Mapping, t: i64) -> f64 {
    wrapped(rate.after(by.site(t)), rate.period_ns())
}

/// A screen: it refreshes when the frame handed over is there, no sooner than its shortest
/// period after the last refresh and no later than its longest.
struct Screen {
    mhz: u32,
    /// Its own clock against this machine's: periods so much longer (of 1).
    slow: f64,
    /// Whether it waits for frames at all.
    waits: bool,
    /// A frame needs this long, and up to so much more.
    needs: f64,
    jitter: f64,
    last: i64,
    noise: u64,
}

impl Screen {
    fn new(mhz: u32) -> Screen {
        Screen {
            mhz,
            slow: 0.0,
            waits: true,
            needs: 700_000.0,
            jitter: 50_000.0,
            last: S,
            noise: 1,
        }
    }

    /// 0 to 1, the same in every run.
    fn some(&mut self) -> f64 {
        self.noise = (self.noise)
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.noise >> 33) as f64 / (1u64 << 31) as f64
    }

    fn refreshes(&mut self, handed: Option<i64>) -> i64 {
        let shortest = 1e12 / f64::from(self.mhz) * (1.0 + self.slow);
        let soonest = self.last + shortest as i64;
        self.last = match handed.filter(|_| self.waits) {
            Some(at) => {
                let there = at + (self.needs + self.some() * self.jitter) as i64;
                there.clamp(soonest, self.last + S / 47)
            }
            None => soonest,
        };
        self.last
    }
}

/// The lock of a screen at `mhz` that has variable refresh, switched on when asked for.
fn lock(mhz: u32) -> Lock {
    let mut l = Lock::default();
    l.screen(mhz);
    l.can_adapt(true);
    l
}

/// Runs `lock` on `screen` until `until`, the site clock as `heard` says it, a feed of `fps`
/// shown: each refresh with the time since the one before it.
fn run(
    lock: &mut Lock,
    screen: &mut Screen,
    fps: f64,
    until: i64,
    heard: impl Fn(i64) -> Option<Mapping>,
) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    while screen.last < until {
        let (before, now) = (screen.last, screen.last + 200_000);
        let set = lock.set;
        let want = lock.look(&set, heard(now), true, Some(fps), now);
        if want != lock.on {
            lock.switched(want);
        }
        let handed = lock.plan(now).map(|aim| {
            assert!(aim.draw <= aim.show && aim.show <= aim.at);
            let at = aim.show.max(now);
            lock.handed(&aim, at);
            at
        });
        let t = screen.refreshes(handed);
        lock.refreshed(t);
        out.push((t, t - before));
    }
    out
}

/// The furthest from the grid of `rate` any of `refreshes` was, by the clock `by`.
fn worst(refreshes: &[(i64, i64)], rate: Rate, by: &Mapping) -> f64 {
    refreshes
        .iter()
        .map(|(t, _)| off(rate, by, *t).abs())
        .fold(0.0, f64::max)
}

/// No refresh came sooner or later than the bound allows, and a frame's own jitter.
fn assert_even(refreshes: &[(i64, i64)], rate: Rate, screen: &Screen) {
    let p = rate.period_ns();
    let most = p * 2000e-6 + p * 100e-6 + 2.0 * screen.jitter;
    for (t, d) in refreshes {
        assert!((*d as f64 - p).abs() <= most, "{d} at {t}");
    }
}

/// Wherever between two of the site's moments a screen begins, and whether its clock is a
/// little fast or slow, it is locked within ten seconds, no period changed by more than the
/// bound, and stays within a tenth of a millisecond.
#[test]
fn it_comes_to_the_grid_from_anywhere() {
    for k in 0..16i32 {
        let mut screen = Screen::new(60_000);
        screen.slow = f64::from(k % 3 - 1) * 100e-6;
        let mut l = lock(60_000);
        let ahead = (NTSC.period_ns() * f64::from(k) / 16.0) as i128;
        let by = clock(ahead, 1.00002);
        let all = run(&mut l, &mut screen, 59.94, 11 * S, |_| Some(by));
        assert!(l.locked, "{k}: {:?}", l.told(screen.last));
        // (The first refreshes are the ones that show what a frame needs.)
        assert_even(&all[4..], NTSC, &screen);
        let on = run(&mut l, &mut screen, 59.94, 40 * S, |_| Some(by));
        assert!(worst(&on, NTSC, &by) < 100_000.0, "{k}");
        let told = l.told(screen.last);
        assert_eq!((told.state, told.hz), (GenlockState::Locked, 59.94));
        assert!(told.rate_ppm.unwrap().abs() < 30.0, "{told:?}");
        assert!(told.phase_ms.unwrap().abs() < 0.1, "{told:?}");
        assert!(told.for_s > 28.0 && told.reason.is_empty(), "{told:?}");
    }
}

/// Two screens on two machines, begun at different moments and with clocks of their own,
/// refresh together once both are locked; one with an offset, that much later.
#[test]
fn two_screens_refresh_at_the_same_moments() {
    let (a_by, b_by) = (clock(0, 1.00003), clock(5_000_000_000, 0.99998));
    let (mut a, mut b) = (Screen::new(60_000), Screen::new(60_000));
    (b.slow, b.last, b.noise) = (80e-6, S + 7_345_678, 9);
    b.needs = 1_900_000.0;
    let (mut la, mut lb) = (lock(60_000), lock(60_000));
    lb.set.offset_ms = 2.0;
    run(&mut la, &mut a, 59.94, 15 * S, |_| Some(a_by));
    run(&mut lb, &mut b, 59.94, 15 * S, |_| Some(b_by));
    assert!(la.locked && lb.locked);
    let at = |v: Vec<(i64, i64)>, by: Mapping| off(NTSC, &by, v[v.len() - 1].0);
    let a_at = at(run(&mut la, &mut a, 59.94, 20 * S, |_| Some(a_by)), a_by);
    let b_at = at(run(&mut lb, &mut b, 59.94, 20 * S, |_| Some(b_by)), b_by);
    assert!((b_at - a_at - 2e6).abs() < 150_000.0, "{a_at} {b_at}");
}

/// The screen's clock and the machine's both wander: the lock holds.
#[test]
fn it_holds_while_the_clocks_wander() {
    let mut screen = Screen::new(60_000);
    let mut l = lock(60_000);
    let mut by = clock(0, 1.0);
    run(&mut l, &mut screen, 59.94, 12 * S, |_| Some(by));
    assert!(l.locked);
    for k in 0..120i32 {
        // Once a second, as the Node says it: from where it was, at another rate.
        let now = screen.last;
        let rate = 1.0 + 50e-6 * (f64::from(k) / 10.0).sin();
        (by.site_ns, by.mono_ns, by.rate) = (by.site(now), now, rate);
        screen.slow = 90e-6 * (f64::from(k) / 17.0).cos();
        let on = run(&mut l, &mut screen, 59.94, now + S, |_| Some(by));
        assert!(worst(&on, NTSC, &by) < 150_000.0, "{k}");
        assert!(l.locked, "{k}");
    }
}

/// A site clock that steps isn't chased: the refreshes go on as they were until it has gone
/// on evenly for a while, then go over slowly. One that keeps stepping is never followed.
#[test]
fn a_stepping_clock_is_not_chased() {
    let mut screen = Screen::new(60_000);
    let mut l = lock(60_000);
    let (old, new) = (clock(0, 1.0), clock(7_000_000, 1.0));
    run(&mut l, &mut screen, 59.94, 20 * S, |_| Some(old));
    let step = screen.last;
    let on = run(&mut l, &mut screen, 59.94, step + 4 * S, |_| Some(new));
    assert!(worst(&on, NTSC, &old) < 100_000.0);
    let told = l.told(screen.last);
    assert_eq!((told.state, told.locked), (GenlockState::Holding, false));
    let over = run(&mut l, &mut screen, 59.94, step + 20 * S, |_| Some(new));
    assert_even(&over, NTSC, &screen);
    assert!(l.locked, "{:?}", l.told(screen.last));
    assert!(off(NTSC, &new, screen.last).abs() < 100_000.0);
    // To and fro, every second.
    let restless = |t: i64| Some(if (t / S) % 2 == 0 { old } else { new });
    let on = run(&mut l, &mut screen, 59.94, step + 40 * S, restless);
    assert!(worst(&on, NTSC, &new) < 100_000.0);
}

/// With the site clock gone the refreshes go on at the rate they had, for a minute without
/// leaving their place, and are locked again by themselves once it is back.
#[test]
fn it_runs_on_without_the_clock_and_locks_again() {
    let mut screen = Screen::new(60_000);
    let mut l = lock(60_000);
    let by = clock(0, 1.00003);
    run(&mut l, &mut screen, 59.94, 20 * S, |_| Some(by));
    assert!(l.locked);
    let alone = run(&mut l, &mut screen, 59.94, 80 * S, |_| None);
    assert!(worst(&alone, NTSC, &by) < 100_000.0);
    let told = l.told(screen.last);
    assert_eq!((told.state, told.locked), (GenlockState::Holding, false));
    assert!(!told.reason.is_empty());
    run(&mut l, &mut screen, 59.94, 84 * S, |_| Some(by));
    assert!(l.locked, "{:?}", l.told(screen.last));
}

/// A frame that comes late once costs the lock for some seconds where the screen has little
/// room to catch up, and it comes back by itself.
#[test]
fn a_late_frame_is_made_up_for() {
    let mut screen = Screen::new(60_000);
    let mut l = lock(60_000);
    let by = clock(0, 1.0);
    run(&mut l, &mut screen, 59.94, 20 * S, |_| Some(by));
    screen.needs = 6_700_000.0;
    let now = screen.last;
    run(&mut l, &mut screen, 59.94, now + 1, |_| Some(by));
    screen.needs = 700_000.0;
    run(&mut l, &mut screen, 59.94, now + 12 * S, |_| Some(by));
    assert!(l.locked, "{:?}", l.told(screen.last));
    assert!(off(NTSC, &by, screen.last).abs() < 100_000.0);
}

/// A screen that says it waits for its frames and doesn't is found out: never said to be
/// locked, left alone, and tried again only later or when its settings are changed.
#[test]
fn a_screen_that_does_not_follow_is_left_alone() {
    let mut screen = Screen::new(60_000);
    screen.waits = false;
    let mut l = lock(60_000);
    let by = clock(0, 1.0);
    let mut ever = false;
    for k in 2..60 {
        run(&mut l, &mut screen, 59.94, k * S, |_| Some(by));
        ever |= l.locked;
    }
    assert!(!ever);
    let told = l.told(screen.last);
    assert_eq!((told.state, l.on), (GenlockState::Unable, false));
    assert!(told.reason.contains("don't follow"), "{told:?}");
    // How it runs by itself is measured all the same.
    assert_eq!(told.hz, 60.0);
    assert!(told.rate_ppm.unwrap().abs() < 5.0, "{told:?}");
    let mut set = l.set;
    set.offset_ms = 1.0;
    assert!(l.look(&set, Some(by), true, Some(59.94), screen.last));
}

/// A screen that can't be steered is measured against its mode's own rate, and says why it
/// isn't locked.
#[test]
fn a_screen_without_variable_refresh_is_measured() {
    let mut screen = Screen::new(60_000);
    screen.slow = 40e-6;
    let mut l = lock(60_000);
    l.can_adapt(false);
    let by = clock(0, 1.0);
    run(&mut l, &mut screen, 59.94, 5 * S, |_| Some(by));
    let told = l.told(screen.last);
    assert_eq!((told.state, told.locked), (GenlockState::Unable, false));
    assert!(told.reason.contains("no variable refresh"), "{told:?}");
    assert!((told.rate_ppm.unwrap() + 40.0).abs() < 3.0, "{told:?}");
    assert!(told.phase_ms.is_some());
    assert!(l.plan(screen.last).is_none());
    // Nor is a window, or a screen with no feed or no site clock.
    assert!(!Lock::default().told(0).locked);
    let mut l = lock(60_000);
    let set = l.set;
    assert!(!l.look(&set, Some(by), false, None, S));
    assert_eq!(l.told(S).state, GenlockState::Waiting);
    let mut l = lock(60_000);
    assert!(!l.look(&set, None, true, Some(59.94), S));
    assert_eq!(l.told(S).reason, "no site clock");
}

/// The grid's rate: the most refreshes for each picture that the screen has room for.
#[test]
fn the_grid_is_a_multiple_of_the_feed() {
    let hz = |mode, feed| grid_for(mode, feed, 48.0).map(Rate::hz);
    let is = |mode, feed, want: f64| {
        let got = hz(mode, feed).unwrap();
        assert!((got - want).abs() < 1e-6, "{mode} {feed:?}: {got}");
    };
    let ntsc = 60_000.0 / 1001.0;
    is(60.0, Some(59.94), ntsc);
    is(60.0, Some(29.97), ntsc);
    is(60.0, Some(50.0), 50.0);
    is(60.0, Some(25.0), 50.0);
    is(60.0, Some(24.0), 48.0);
    is(60.0, Some(23.976), 48_000.0 / 1001.0);
    is(120.0, Some(60.0), 60.0);
    is(143.98, Some(60.0), 120.0);
    is(120.0, Some(59.94), 2.0 * ntsc);
    is(60.0, None, ntsc);
    // Sixty in sixty has no room: a screen a little slow could never keep up.
    for (mode, feed) in [(60.0, 60.0), (60.0, 30.0), (59.94, 59.94), (50.0, 50.0)] {
        assert!(
            matches!(hz(mode, Some(feed)), Err(Why::NoRoom { .. })),
            "{mode} {feed}"
        );
    }
}

/// A site time a whole number of periods from 1970 is on the grid, however long ago that is.
#[test]
fn the_grid_counts_from_1970() {
    for k in [0i128, 1, 1001, 107_292_707_292] {
        // (The refresh `k * 60000` is a whole number of nanoseconds.)
        assert_eq!(NTSC.after(k * 1001 * 1_000_000_000), 0.0);
        let next = k * 1001 * 1_000_000_000 + 16_683_333;
        assert!((NTSC.after(next) - 16_683_333.0).abs() < 1.0, "{k}");
    }
}

/// On a grid that stands still against the pictures, each has its own refresh, the nearest,
/// though their moments jitter to both sides of the middle between two.
#[test]
fn each_picture_has_its_refresh_on_a_still_grid() {
    let t0 = Instant::now();
    let p = Duration::from_nanos(16_683_350);
    for place in [0.0, 0.3, 0.47, 0.53, 0.7] {
        let mut screen = Screen::new(60_000);
        let (mut even, mut q) = (Even::default(), Queue::default());
        q.evened(true);
        let (mut shown, mut skipped) = (Vec::new(), 0);
        for k in 0..600u32 {
            let refresh = t0 + p * (k + 10);
            even.on(Some((refresh, p)));
            // The picture due about two refreshes on, up to 0.8 ms either way.
            let jitter = (screen.some() - 0.5) * 1.6e6;
            let at = shifted(refresh + p.mul_f64(1.0 + place), jitter as i128);
            q.push(even.moment(at), k);
            if k == 100 {
                shown.clear();
                skipped = q.skipped;
            }
            if let Some((_, n)) = q.take(refresh, p) {
                shown.push((k, n));
            }
        }
        assert_eq!(q.skipped, skipped, "{place}: none left out");
        assert_eq!(shown.len(), 500, "{place}: a new one at each refresh");
        let behind = if place < 0.5 { 1 } else { 2 };
        assert!(shown.iter().all(|(k, n)| k - n == behind), "{place}");
    }
    // Not steered: the moments as they come.
    let mut even = Even::default();
    assert_eq!(even.moment(t0), t0);
}
