use super::*;
use idn_common::sync::LockOk as _;
use std::sync::Mutex;

/// A reference whose reading the test sets: (frames, when).
fn settable(t0: i64, frames: u64) -> (Arc<Mutex<(u64, i64)>>, ClockRef) {
    let state = Arc::new(Mutex::new((frames, t0)));
    let s2 = state.clone();
    let clock: ClockRef = Arc::new(move || {
        let (f, at) = *s2.lock_ok();
        Some((f, at, 48_000))
    });
    (state, clock)
}

/// The card read at `at` (as if 100 ms passed since its last reading).
fn read_card_at(p: &mut Pacer, at: i64) {
    let m = p.card.as_mut().expect("a card");
    m.last_reading = 0;
    m.read(at);
}

fn card_period(p: &Pacer) -> Option<f64> {
    p.card.as_ref().and_then(|m| m.period(p.block_ns))
}

/// A card 100 ppm fast: once measured, the desk's blocks come 100 ppm sooner.
#[test]
fn the_desk_follows_a_card_s_rate() {
    let t0 = mono_ns();
    let (state, card) = settable(t0, 0);
    let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
    // Readings over 6 s of the card's time, fed as if 100 ms passed between them.
    for i in 0..=60u64 {
        let at = t0 + (i as i64) * 100_000_000;
        *state.lock_ok() = ((i as f64 * 4800.0 * 1.0001) as u64, at);
        read_card_at(&mut p, at);
    }
    let period = card_period(&p).expect("measured");
    let ppm = (p.block_ns / period - 1.0) * 1e6;
    assert!((ppm - 100.0).abs() < 1.0, "{ppm} ppm");
}

#[test]
fn a_card_that_runs_is_followed_at_once() {
    let (_state, card) = settable(mono_ns(), 960);
    let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
    read_card_at(&mut p, mono_ns());
    assert_eq!(
        p.choose(mono_ns(), site_mapping().is_some()),
        Source::Reference,
        "followed as it runs, not 5 s later"
    );
    assert!(
        card_period(&p).is_none(),
        "at its label's rate until measured"
    );
    let k = 10;
    let at = p.due(k);
    assert_eq!(p.source(), Source::Reference);
    assert!(
        (p.due(k + 1) - at - 2_000_000).abs() <= 1,
        "a block at the label's rate"
    );
}

#[test]
fn a_card_that_starts_again_is_measured_afresh() {
    let t0 = mono_ns();
    let (state, card) = settable(t0, 0);
    let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
    let feed = |p: &mut Pacer, from: u64, to: u64, base: u64| {
        for i in from..=to {
            let at = t0 + (i as i64) * 100_000_000;
            *state.lock_ok() = (base + (i - from) * 4800, at);
            read_card_at(p, at);
        }
    };
    feed(&mut p, 0, 60, 1_000_000);
    assert!(card_period(&p).is_some());
    // Started again: its count from 0. Only the new readings count.
    feed(&mut p, 61, 61, 0);
    assert_eq!(p.card.as_ref().unwrap().readings.len(), 1);
    feed(&mut p, 62, 125, 4800);
    let period = card_period(&p).expect("measured again");
    assert!((period - p.block_ns).abs() < 1.0, "{period}");
}

/// No card and no site clock: its own 2 ms.
#[test]
fn without_a_card_or_site_clock_it_keeps_its_own_time() {
    let mut p = Pacer::new("test", "card", 96, 48_000, None);
    let a = p.due(0);
    let b = p.due(500);
    assert_eq!(p.source(), Source::Own);
    assert!(((b - a) as f64 - 500.0 * p.block_ns).abs() < 1e3);
}

/// A card's count that steps 50 ms (frames it lost and didn't count) halfway: its rate
/// isn't biased by it (fitted across, it grew towards 1000 ppm), the rate from before
/// held while it is measured afresh.
#[test]
fn a_step_in_a_card_s_count_keeps_its_rate() {
    let t0 = mono_ns();
    let (state, card) = settable(t0, 0);
    let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
    for i in 0..=400u64 {
        let at = t0 + (i as i64) * 100_000_000;
        let lost = if i > 200 { 2400 } else { 0 };
        *state.lock_ok() = ((i as f64 * 4800.0 * 1.0001) as u64 - lost, at);
        read_card_at(&mut p, at);
        if let Some(period) = card_period(&p) {
            let ppm = (p.block_ns / period - 1.0) * 1e6;
            assert!((ppm - 100.0).abs() < 3.0, "{ppm} ppm at reading {i}");
        }
    }
    assert_eq!(
        p.card.as_ref().unwrap().readings.len(),
        200,
        "afresh from the step"
    );
}

/// A reference's readings never grow their room on the clock's thread: made for all
/// of them at the start, the same after 40 s of readings and a step.
#[test]
fn a_reference_s_readings_never_grow_their_room() {
    let t0 = mono_ns();
    let (state, card) = settable(t0, 0);
    let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
    let room = p.card.as_ref().unwrap().readings.capacity();
    assert!(room >= CARD_SAMPLES, "{room}");
    for i in 0..=400u64 {
        let at = t0 + (i as i64) * 100_000_000;
        let lost = if i > 200 { 2400 } else { 0 };
        *state.lock_ok() = ((i as f64 * 4800.0 * 1.0001) as u64 - lost, at);
        read_card_at(&mut p, at);
        assert_eq!(
            p.card.as_ref().unwrap().readings.capacity(),
            room,
            "reading {i}"
        );
    }
}

/// One reading off the fit (a callback late) is jitter, not a step: set aside, the
/// readings kept.
#[test]
fn a_card_s_late_reading_is_not_a_step() {
    let t0 = mono_ns();
    let (state, card) = settable(t0, 0);
    let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
    for i in 0..=100u64 {
        let at = t0 + (i as i64) * 100_000_000;
        let late = if i == 50 { 960 } else { 0 };
        *state.lock_ok() = ((i as f64 * 4800.0 * 1.0001) as u64 - late, at);
        read_card_at(&mut p, at);
    }
    assert_eq!(
        p.card.as_ref().unwrap().readings.len(),
        100,
        "one set aside"
    );
    let ppm = (p.block_ns / card_period(&p).expect("measured") - 1.0) * 1e6;
    assert!((ppm - 100.0).abs() < 3.0, "{ppm} ppm");
}

/// A reference of 1 s blocks runs between its blocks (a reading a second, not 500 ms).
#[test]
fn a_reference_of_long_blocks_runs_between_them() {
    let t0 = mono_ns();
    let (state, clock) = settable(t0, 48_000);
    let mut m = Meter::new(clock);
    m.read(t0);
    *state.lock_ok() = (96_000, t0 + 1_000_000_000);
    m.last_reading = 0;
    m.read(t0 + 1_000_000_000);
    assert!(m.runs(t0 + 2_500_000_000));
    assert!(!m.runs(t0 + 4_500_000_000));
}

/// On site time, blocks sit on an exact grid of site time in frames: 375 blocks of 128
/// at 48 kHz are exactly 1 s, and two pacers anchored apart share their edges.
#[test]
fn site_block_edges_are_an_exact_grid() {
    let m = Mapping {
        mono_ns: 0,
        site_ns: 1_761_400_000_123_456_789,
        rate: 1.0,
    };
    let on_site = |at: f64| {
        let mut p = Pacer::new("test", "card", 128, 48_000, None);
        p.mapping = Some(m);
        p.source = Source::Site;
        p.anchor_at(0, at);
        p
    };
    let p = on_site(12_345.0);
    assert_eq!(p.site_anchor % 128, 0);
    let edge = p.site_ns(p.site_anchor);
    assert!(edge >= m.site(12_345) && edge < m.site(12_345) + 2_666_667);
    assert_eq!(p.site_ns(p.site_frames(375)) - edge, 1_000_000_000);
    let q = on_site(12_345.0 + 1000.4 * p.block_ns);
    let apart = q.site_anchor - p.site_anchor;
    assert_eq!(apart % 128, 0);
    assert_eq!(p.at((apart / 128) as u64), q.at(0), "the same edge");
}

/// A video frame is a block too (the switcher's frame clock): `den` at a rate of `num`.
/// At 60000/1001 a second, 60,000 frames are exactly 1001 s of site time, and two
/// clocks started apart make their frames at the same moments.
#[test]
fn video_frames_sit_on_the_sites_grid() {
    let m = Mapping {
        mono_ns: 0,
        site_ns: 1_761_400_000_123_456_789,
        rate: 1.0,
    };
    let on_site = |at: f64| {
        let mut p = Pacer::new("test", "card", 1001, 60_000, None);
        p.mapping = Some(m);
        p.source = Source::Site;
        p.anchor_at(0, at);
        p
    };
    let p = on_site(12_345.0);
    assert!((p.block_ns - 16_683_333.33).abs() < 1.0, "{}", p.block_ns);
    let edge = p.site_ns(p.site_anchor);
    assert_eq!(p.site_ns(p.site_frames(60_000)) - edge, 1_001_000_000_000);
    let q = on_site(12_345.0 + 777.3 * p.block_ns);
    let apart = q.site_anchor - p.site_anchor;
    assert_eq!(apart % 1001, 0);
    assert_eq!(p.at((apart / 1001) as u64), q.at(0), "the same frame edge");
}

/// Site time stepping forward goes on from now (said once by `stepped`), not a skip of
/// its blocks read as falling behind; a mapping no longer heard is kept.
#[test]
fn a_forward_step_of_site_time_goes_on_from_now() {
    let now = mono_ns();
    let m = Mapping {
        mono_ns: now,
        site_ns: 1_761_400_000_000_000_000,
        rate: 1.0,
    };
    let mut p = Pacer::new("test", "card", 128, 48_000, None);
    p.mapping = Some(m);
    p.source = Source::Site;
    p.anchor_at(0, now as f64);
    // A small move of the mapping: no step.
    let nudged = Mapping {
        site_ns: m.site_ns + 1_000,
        ..m
    };
    p.heard(Some(nudged), 10, now);
    assert!(!p.stepped());
    // 200 ms forward: block 10 would be long past.
    let stepped = Mapping {
        site_ns: m.site_ns + 200_000_000,
        ..m
    };
    p.heard(Some(stepped), 10, now);
    assert!(p.stepped());
    assert!(!p.stepped(), "said once");
    let at = p.at(10);
    assert!(
        at >= now as f64 - 1.0 && at < now as f64 + p.block_ns + 1.0,
        "{at}"
    );
    // No mapping heard: the last one kept.
    p.heard(None, 11, now);
    assert_eq!(p.mapping, Some(stepped));
}

/// Site time followed before its first mapping was kept: the mapping, once heard,
/// anchors the blocks near when they were due, not at site time's start (decades ago).
#[test]
fn site_time_followed_without_a_mapping_is_anchored_by_the_first_one() {
    let now = mono_ns();
    let mut p = Pacer::new("test", "card", 128, 48_000, None);
    p.switch(Source::Site, 10, now as f64);
    assert_eq!(p.mapping, None);
    let m = Mapping {
        mono_ns: now,
        site_ns: 1_761_400_000_000_000_000,
        rate: 1.0,
    };
    p.heard(Some(m), 11, now);
    let at = p.at(11);
    let near = now as f64 + p.block_ns;
    assert!((at - near).abs() < 2.0 * p.block_ns, "{at} against {near}");
    assert!(!p.stepped());
}

/// A frame clock at 30 a second on site time, the site clock taken away (the Node's
/// clock off, or the Node gone) and brought back: on its own clock within a second of
/// losing it, on site time within a second of having it again; never a frame early,
/// and at most one frame's wait at each change; back on site time, every frame on a
/// whole frame of site time.
#[test]
fn site_time_taken_away_and_back_changes_without_a_jump() {
    let t0 = mono_ns() + 2_000_000_000;
    let mut p = Pacer::new("test", "card", 1, 30, None);
    p.set_site_only(true);
    p.anchor = (0, t0 as f64);
    let m = Mapping {
        mono_ns: t0,
        site_ns: 1_761_400_000_123_456_789,
        rate: 1.0,
    };
    let period = 1e9 / 30.0;
    let mut k = 0u64;
    let mut last = p.due_at(k, t0, Some(m));
    assert_eq!(p.source(), Source::Site);
    // Each frame looked at when the one before was due.
    let mut run = |p: &mut Pacer, frames: u64, site: Option<Mapping>| -> Vec<f64> {
        (0..frames)
            .map(|_| {
                k += 1;
                let at = p.due_at(k, last, site);
                let gap = (at - last) as f64;
                last = at;
                gap
            })
            .collect()
    };
    let on_site = run(&mut p, 30, Some(m));
    assert!(
        on_site.iter().all(|g| (g - period).abs() < 2.0),
        "{on_site:?}"
    );
    // Taken away: its own clock within a second, the frames as they were.
    let away = run(&mut p, 40, None);
    assert_eq!(p.source(), Source::Own);
    assert_eq!(p.source_name(), "own");
    assert!(away.iter().all(|g| (g - period).abs() < 2.0), "{away:?}");
    // Back: site time within a second; at most a frame's wait at the change.
    let back = run(&mut p, 40, Some(m));
    assert_eq!(p.source(), Source::Site);
    assert!(
        back.iter()
            .all(|g| *g > period - 2.0 && *g < 2.0 * period + 2.0),
        "{back:?}"
    );
    assert!(back.iter().filter(|g| (*g - period).abs() >= 2.0).count() <= 1);
    // On the site's grid again: a whole frame of site time.
    let site = m.site(last) * 30;
    let off = site.rem_euclid(1_000_000_000);
    assert!(off.min(1_000_000_000 - off) <= 60, "{off}");
}

use crate::ptp::Ns;

/// A site clock's mapping running `ppm` fast from site time `site_ns` at monotonic 0.
fn mapping_at(site_ns: Ns, ppm: f64) -> Mapping {
    Mapping {
        mono_ns: 0,
        site_ns,
        rate: 1.0 + ppm * 1e-6,
    }
}

const TEN_MS: i64 = 10_000_000;

/// A stopwatch looked at every 10 ms from `from` for `looks` looks, with the mapping
/// `mapping(i)` heard at look `i`: each look's step of its time (ns).
fn run_site_rate(
    s: &mut SiteRate,
    from: i64,
    looks: i64,
    mapping: impl Fn(i64) -> Option<Mapping>,
) -> Vec<i64> {
    let mut steps = Vec::new();
    let mut was = s.paced;
    for i in 1..=looks {
        s.elapsed_at(from + i * TEN_MS, mapping(i));
        steps.push(s.paced - was);
        was = s.paced;
    }
    steps
}

/// No site clock: its time is this machine's, and a wait is the same on both.
#[test]
fn site_rate_without_a_site_clock_runs_at_its_own_rate() {
    let mut s = SiteRate::new_at(5_000);
    assert_eq!(
        s.elapsed_at(5_000 + 1_000_000_000, None),
        std::time::Duration::from_secs(1)
    );
    assert_eq!(
        s.elapsed_at(5_000 + 3_000_000_000, None),
        std::time::Duration::from_secs(3)
    );
    assert_eq!(s.source_name(), "own");
    let wait = s.until_at(
        5_000 + 3_000_000_000,
        None,
        std::time::Duration::from_millis(3_020),
    );
    assert_eq!(wait, std::time::Duration::from_millis(20));
    let past = s.until_at(
        5_000 + 3_000_000_000,
        None,
        std::time::Duration::from_secs(2),
    );
    assert!(past.is_zero());
}

/// A site clock 100 ppm fast: its time runs 100 ppm fast, and a wait in its time is
/// 100 ppm shorter on this machine's clock.
#[test]
fn site_rate_follows_the_site_clock_s_rate() {
    let m = mapping_at(1_761_400_000_000_000_000, 100.0);
    let mut s = SiteRate::new_at(0);
    s.elapsed_at(0, Some(m));
    run_site_rate(&mut s, 0, 1000, |_| Some(m));
    assert_eq!(s.source_name(), "site");
    let want = 10_000_000_000.0 * 1.0001;
    assert!((s.paced as f64 - want).abs() < 2.0, "{}", s.paced);
    let now = std::time::Duration::from_nanos(s.paced as u64);
    let wait = s.until_at(
        1000 * TEN_MS,
        Some(m),
        now + std::time::Duration::from_nanos(100_010_000),
    );
    assert!((wait.as_nanos() as i64 - 100_000_000).abs() < 2, "{wait:?}");
}

/// The site clock lost (its own rate meanwhile) and heard again, from another mapping:
/// its time goes on without a jump.
#[test]
fn site_rate_lost_and_regained_does_not_jump() {
    let m = mapping_at(1_761_400_000_000_000_000, 100.0);
    // Heard again 3 s off the first (a new grandmaster).
    let again = mapping_at(1_761_400_003_000_000_000, 100.0);
    let mut s = SiteRate::new_at(0);
    let steps = run_site_rate(&mut s, 0, 300, |i| match i {
        1..=100 => Some(m),
        101..=200 => None,
        _ => Some(again),
    });
    for (i, step) in steps.iter().enumerate() {
        assert!((*step - TEN_MS).abs() <= 1_001, "look {}: {step} ns", i + 1);
    }
    // 100 looks lost and the first of each run on its own rate: 102 at its own rate,
    // 198 at the site's.
    let want = 102.0 * TEN_MS as f64 + 198.0 * TEN_MS as f64 * 1.0001;
    assert!(
        (s.paced as f64 - want).abs() < 200.0,
        "{} vs {want}",
        s.paced
    );
}

/// Site time stepping a second forward, then back: neither counted, its time never
/// jumps nor goes back.
#[test]
fn site_rate_ignores_a_step_of_site_time() {
    let m = mapping_at(1_761_400_000_000_000_000, 0.0);
    let ahead = mapping_at(1_761_400_001_000_000_000, 0.0);
    let mut s = SiteRate::new_at(0);
    s.elapsed_at(0, Some(m));
    let steps = run_site_rate(&mut s, 0, 300, |i| match i {
        1..=100 => Some(m),
        101..=200 => Some(ahead),
        _ => Some(m),
    });
    assert!(steps.iter().all(|&d| d == TEN_MS), "{steps:?}");
    assert_eq!(s.source_name(), "site");
    assert_eq!(s.paced, 300 * TEN_MS);
}
