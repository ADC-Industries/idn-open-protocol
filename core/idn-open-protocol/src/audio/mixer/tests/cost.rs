//! What a lane costs ([`LaneCost`]): counted with the work, nothing for no work, the two
//! states apart, and the smoothed figures.

use super::*;

/// A lane that was never pushed costs nothing, however often the consumer pulls; nor
/// does a block it refuses.
#[test]
fn a_lane_that_did_nothing_costs_nothing() {
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig::default());
    for _ in 0..10 {
        mixer.fill(&mut [0f32; 256]);
    }
    lane.push_all(7_999, &[vec![0.1f32; 480]]);
    lane.push_all(48_000, &[Vec::<f32>::new()]);
    assert_eq!(lane.stats().errors, 1, "the rate refused");
    let c = lane.stats().cost;
    assert_eq!(c, LaneCost::default());
    let j = c.json();
    assert_eq!(j["push_ns"], 0);
    assert_eq!(j["pull_calls"], 0);
    assert_eq!(j["pct"], 0.0);
}

/// The figures rise with the work done: every block taken in is counted (correcting:
/// this lane never passes through), with the sound it held; every call that played.
#[test]
fn a_lanes_cost_rises_with_its_work() {
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 20,
        ..Default::default()
    });
    let block = vec![0.1f32; 480];
    let push = |n: usize| {
        for _ in 0..n {
            lane.push_all(48000, &[block.clone(), block.clone()]);
        }
    };
    let pull = |n: usize| {
        for _ in 0..n {
            mixer.fill(&mut [0f32; 256 * 2]);
        }
    };
    // 100 ms in, ~80 ms of it waiting after the start; 53 ms taken.
    push(10);
    pull(10);
    let a = lane.stats().cost;
    assert_eq!((a.correcting_blocks, a.through_blocks), (10, 0), "{a:?}");
    assert_eq!(a.correcting_sound_ns, 10 * 10_000_000);
    assert!(a.correcting_ns > 0, "{a:?}");
    assert_eq!(a.through_ns, 0);
    assert_eq!(a.pull_calls, 10, "{a:?}");
    assert_eq!(a.pull_sound_ns, 10 * 256 * 1_000_000_000 / 48_000);
    assert!(a.pull_ns > 0, "{a:?}");
    push(10);
    pull(10);
    let b = lane.stats().cost;
    assert_eq!(b.correcting_blocks, 20);
    assert!(b.correcting_ns > a.correcting_ns, "{a:?} {b:?}");
    assert_eq!(b.pull_calls, 20, "{b:?}");
    assert!(b.pull_ns > a.pull_ns, "{a:?} {b:?}");
    assert_eq!(b.push_blocks(), 20);
    assert_eq!(b.push_ns(), b.correcting_ns);
    let j = b.json();
    assert_eq!(j["correcting_blocks"], 20);
    assert_eq!(j["through_blocks"], 0);
    assert_eq!(j["pull_calls"], 20);
}

/// Blocks taken in while the samples pass through are counted apart from those
/// corrected.
#[test]
fn passing_through_is_counted_apart() {
    let (mut shared, mut inner, cfg, stats) = rig(20);
    shared.through = true;
    let block = vec![0.1f32; 480];
    let cfg = PushCfg::of(&cfg);
    let push = |inner: &mut Inner| {
        push_inner(
            &shared,
            inner,
            &cfg,
            &stats,
            48000,
            &[block.clone(), block.clone()],
            None,
            None,
        );
    };
    push(&mut inner);
    // (No callback takes from it, so the servo never looks, and it stays so.)
    inner.rate.as_mut().expect("made").2.set_through(true);
    for _ in 0..5 {
        push(&mut inner);
    }
    assert!(stats.lock_ok().through);
    let c = shared.cost.read(48000);
    assert_eq!((c.correcting_blocks, c.through_blocks), (1, 5), "{c:?}");
    assert_eq!(c.through_sound_ns, 5 * 10_000_000);
    assert!(c.correcting_ns > 0 && c.through_ns > 0, "{c:?}");
    assert_eq!(c.pull_calls, 0);
}

/// The smoothed figures: a reading once a second of what was spent per second of sound,
/// the first taken as it is, the next ones folded in; and the totals' means.
#[test]
fn the_smoothed_cost_follows_each_second() {
    let m = CostMeter::default();
    let mut w = CostWindow::default();
    let t0 = Instant::now();
    assert_eq!(w.step(t0, &m, 48000), None, "the first only marks");
    // 2 ms on a second of sound pushed, 0.5 ms on a second played.
    m.pushed(false, 2_000_000, 1_000_000_000);
    m.pulled(500_000, 48_000);
    assert_eq!(w.step(t0 + Duration::from_millis(500), &m, 48000), None);
    let (p, q) = w
        .step(t0 + Duration::from_secs(1), &m, 48000)
        .expect("a second");
    assert!(
        (p - 2000.0).abs() < 1e-6 && (q - 500.0).abs() < 1e-6,
        "{p} {q}"
    );
    // A second with four times the work: the figures move a part of the way.
    m.pushed(true, 8_000_000, 1_000_000_000);
    m.pulled(2_000_000, 48_000);
    let (p, q) = w
        .step(t0 + Duration::from_secs(2), &m, 48000)
        .expect("a second");
    assert!(
        (p - 3800.0).abs() < 1e-6 && (q - 950.0).abs() < 1e-6,
        "{p} {q}"
    );
    let mut c = m.read(48000);
    assert_eq!((c.push_ns(), c.push_blocks()), (10_000_000, 2));
    assert!((c.correcting_us_per_s() - 2000.0).abs() < 1e-6);
    assert!((c.through_us_per_s() - 8000.0).abs() < 1e-6);
    assert_eq!(c.pull_sound_ns, 2_000_000_000);
    assert!((c.pull_mean_us_per_s() - 1250.0).abs() < 1e-6);
    (c.push_us_per_s, c.pull_us_per_s) = (p, q);
    assert!((c.pct() - 0.475).abs() < 1e-9, "{}", c.pct());
    let j = c.json();
    assert_eq!(j["push_us_per_s"], 3800.0);
    assert_eq!(j["pct"], 0.475);
    assert_eq!(j["through_us_per_s"], 8000.0);
}
