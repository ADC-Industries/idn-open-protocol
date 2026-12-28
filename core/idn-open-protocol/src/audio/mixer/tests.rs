//! Tests of the mixer's lanes, by topic; the rigs they share are here.

use super::*;

mod cost;
mod latency;
mod play;
mod ring;
mod timed;
/// Taken by the real-time tests that load the CPU (a lane playing for seconds) and
/// those whose timing that load upsets (the backlog's recovery): one at a time.
static REAL_TIME: Mutex<()> = Mutex::new(());

fn rig(latency_ms: u32) -> (Shared, Inner, LaneConfig, Mutex<LaneStats>) {
    let cfg = LaneConfig {
        latency_ms,
        max_correction_ppm: 1000.0,
        ..Default::default()
    };
    let shared = Shared {
        ring: Mutex::new(Ring::new(0)),
        spare: Mutex::default(),
        ready: AtomicBool::new(false),
        fill_sum: AtomicU64::new(0),
        fill_n: AtomicU64::new(0),
        block: Arc::new(AtomicU32::new(0)),
        card: Arc::default(),
        underruns: AtomicU64::new(0),
        pauses: AtomicU64::new(0),
        jitter_underruns: AtomicU64::new(0),
        held_silent: AtomicU64::new(0),
        errors: Arc::new(AtomicU64::new(0)),
        dev_ch: 2,
        dev_rate: 48000,
        cb_mono: Arc::new(AtomicI64::new(0)),
        out_delay_ns: Arc::new(AtomicI64::new(0)),
        looked_mono: AtomicI64::new(0),
        through: false,
        between: false,
        made_mono: AtomicI64::new(0),
        made_block: AtomicU32::new(0),
        site_paced: Arc::new(AtomicBool::new(false)),
        ending: AtomicBool::new(false),
        sync: Arc::default(),
        sync_id: 1,
        start_ns: AtomicI64::new(0),
        pushed_mono: AtomicI64::new(0),
        cost: CostMeter::default(),
    };
    let inner = Inner {
        rate: None,
        needed: needed::Needed::default(),
        made: Default::default(),
        servo: Servo::with_gains(10.0, 0.08, 0.0, 1000.0),
        last: None,
        hold_until: None,
        underruns_seen: 0,
        servo_at: None,
        last_trim: None,
        growth: Vec::new(),
        channels_seen: 0,
        margin_ms: 0.0,
        margin_at: None,
        margin_floor: 0.0,
        timed: false,
        paced: false,
        too_old: None,
        age_floor: 0.0,
        block_age: None,
        start_age_ms: None,
        out_delay_ms: 0.0,
        late_sum: 0.0,
        late_n: 0,
        drift_ppm: 0.0,
        applied_ppm: 0.0,
        prev_late: None,
        map: None,
        starting: false,
        relevel: None,
        quiet_looked: None,
        fresh_buf: Vec::new(),
        mapped: Vec::new(),
        scratch: PushScratch::default(),
        cut_asked: false,
        watch: Watch::new(),
        kept_at: None,
        dry: None,
        spike_at: None,
        fade_left: None,
        heard_ms: 0.0,
        ever_ready: false,
        heard_from: None,
        restarted: false,
        heard_n: 0,
        jitter: Default::default(),
        auto_ms: 0.0,
        auto_at: None,
        underrun_at: None,
        raised_ms: 0.0,
        underran_n: 0,
        resumed_at: None,
        measured: false,
        settled_from: None,
        published: (None, 0.0),
        others_ms: None,
        group_ms: 0.0,
        ramp: Ramp::default(),
        cost_window: CostWindow::default(),
        card_need: Default::default(),
    };
    (shared, inner, cfg, Mutex::new(LaneStats::default()))
}

/// Plays `block`-frame blocks every `block_us` µs, each 0–`jitter_100us` × 100 µs late
/// (repeatably, never early), through a lane with a `target_ms` target into a
/// `dev_block`-frame device, for 6 s in real time on this thread: (underruns after
/// the first second, mean fill ms, the level held ms, dropped ms).
fn play_steadily(
    target_ms: u32,
    block: usize,
    block_us: u64,
    jitter_100us: u64,
    dev_block: usize,
) -> (u64, f64, f64, f64) {
    // (A lane playing in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    let (shared, mut inner, cfg, stats) = rig(target_ms);
    let start = Instant::now();
    let (mut next_push, mut next_pull) = (start, start);
    let (mut pushed, mut t) = (0u64, 0usize);
    let mut underruns_at_1s = None;
    let jitter = |n: u64| Duration::from_micros((n * 7919 % (jitter_100us + 1)) * 100);
    while start.elapsed() < Duration::from_secs(6) {
        let now = Instant::now();
        if now >= next_push + jitter(pushed) {
            let ch: Vec<f32> = (0..block)
                .map(|i| {
                    0.25 * ((t + i) as f32 * 2.0 * std::f32::consts::PI * 997.0 / 48000.0).sin()
                })
                .collect();
            t += block;
            push_inner(
                &shared,
                &mut inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                None,
            );
            pushed += 1;
            next_push += Duration::from_micros(block_us);
        }
        if now >= next_pull {
            let mut buf = vec![0f32; dev_block * 2];
            shared.fill(&mut buf);
            next_pull += Duration::from_micros(dev_block as u64 * 1_000_000 / 48_000);
        }
        if underruns_at_1s.is_none() && start.elapsed() >= Duration::from_secs(1) {
            underruns_at_1s = Some(shared.underruns.load(Ordering::Relaxed));
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    // Underruns after the first second: starting may refill once or twice before
    // the jitter's size is in the buffer, which nobody hears.
    let underruns = shared.underruns.load(Ordering::Relaxed) - underruns_at_1s.unwrap();
    let st = stats.lock_ok();
    (underruns, st.fill_ms, st.hold_ms, st.dropped_ms)
}
/// Edges in a 997 Hz tone: samples where the second difference leaves what a sine
/// of that frequency can produce (a cut, a dropout, a repeat).
fn edges(out: &[f32], from: usize) -> Vec<(usize, f32)> {
    let w = 2.0 * std::f32::consts::PI * 997.0 / 48000.0;
    let k = 2.0 * w.cos();
    (from.max(2)..out.len())
        .filter_map(|i| {
            let r = out[i] - k * out[i - 1] + out[i - 2];
            (r.abs() > 0.0125).then_some((i, r))
        })
        .collect()
}

/// Summed per channel (`fill_planar`) is what summed interleaved and split gives: a lane
/// of all the channels, a routed lane's few (one past the consumer's), with a fade, the
/// ring in two halves.
#[test]
fn planar_mixing_matches_interleaved() {
    let dev_ch = 4;
    let have = 6;
    let lanes = [
        (vec![0, 1, 2, 3], 0),
        (vec![0, 1, 2, 3], 3),
        (vec![2, 0, 9], 2),
        // Two columns into one channel, one alone, all of it faded.
        (vec![1, 1], 0),
        (vec![3], 6),
    ];
    // (Wherever the ring's halves part, in the middle of a frame too.)
    for (cols, fade, part) in lanes
        .into_iter()
        .flat_map(|(cols, fade)| (0..=have * cols.len()).map(move |p| (cols.clone(), fade, p)))
    {
        let w = cols.len();
        let samples: Vec<f32> = (0..have * w).map(|i| i as f32 * 0.01 - 0.1).collect();
        let (a, b) = samples.split_at(part);
        let mut inter = vec![0.5f32; have * dev_ch];
        add_frames(
            &mut Mix::Interleaved(&mut inter),
            a,
            b,
            &cols,
            dev_ch,
            have,
            fade,
        );
        let mut planes = vec![vec![0.5f32; have]; dev_ch];
        add_frames(
            &mut Mix::Planar(&mut planes),
            a,
            b,
            &cols,
            dev_ch,
            have,
            fade,
        );
        for (c, plane) in planes.iter().enumerate() {
            for (f, v) in plane.iter().enumerate() {
                assert_eq!(
                    *v,
                    inter[f * dev_ch + c],
                    "cols {cols:?} fade {fade} parted at {part}: ({f}, {c})"
                );
            }
        }
    }
}

/// A lane's lock in words (`LaneStats::lock_state`): locked with what was adjusted, else the
/// drift corrected (the calm drift when measured, else the correction in use), and why
/// passing through last stopped.
#[test]
fn a_lanes_lock_in_plain_words() {
    let through = LaneStats {
        through: true,
        through_fixed_ms: 2.6,
        calm_drift_ppm: 3.2,
        through_ended: "pause",
        ..Default::default()
    };
    let l = through.lock_state();
    assert_eq!(l.state(), "locked");
    assert_eq!(l.detail(), "passing through untouched; 3 ms adjusted");
    assert_eq!(l.why_stopped(), "the source paused");
    let calm = LaneStats {
        calm_drift_ppm: -12.4,
        correction_ppm: 40.0,
        through_ended: "drift",
        ..Default::default()
    };
    assert_eq!(calm.lock_state().state(), "correcting -12 ppm");
    assert_eq!(calm.lock_state().why_stopped(), "the clocks drifted");
    let now = LaneStats {
        correction_ppm: 4.26,
        ..Default::default()
    };
    assert_eq!(now.lock_state().state(), "correcting 4.3 ppm");
    // Never locked: said, not left empty.
    assert_eq!(now.lock_state().why_stopped(), "it has not been locked yet");
    assert_eq!(
        LaneStats::default().lock_state().state(),
        "correcting 0.0 ppm"
    );
    let tiny = LaneStats {
        correction_ppm: -0.01,
        ..Default::default()
    };
    assert_eq!(tiny.lock_state().state(), "correcting 0.0 ppm");
    for (name, words) in [
        ("jump", "a jump in time"),
        ("measure", "the site clock came or went"),
        ("level", "the latency held changed"),
        ("offset", "the sound moved against the clock"),
        ("other", "it has not been locked yet"),
    ] {
        let l = LaneLock {
            ended: LaneLock::ended_name(name),
            ..Default::default()
        };
        assert_eq!(l.why_stopped(), words);
    }
    let j = through.lock_state().json();
    assert_eq!(j["state"], "locked");
    assert_eq!(j["why_stopped"], "the source paused");
    assert_eq!(
        LaneStats::default().lock_state().json()["why_stopped"],
        "it has not been locked yet"
    );
    // Locked and never stopped: no reason to give.
    let first = LaneStats {
        through: true,
        ..Default::default()
    };
    assert_eq!(first.lock_state().why_stopped(), "");
    assert!(first.lock_state().json()["why_stopped"].is_null());
}

/// Passing through as status lines say it (`LaneStats::through_line`): a lane by time that
/// never passed through says so, one not by time has nothing to say.
#[test]
fn a_lane_that_never_passed_through_says_so() {
    let st = |by_time, through, drift, ended| LaneStats {
        by_time,
        through,
        calm_drift_ppm: drift,
        through_ended: ended,
        ..Default::default()
    };
    assert_eq!(st(false, false, 0.0, "").through_line(), "");
    assert_eq!(
        st(true, false, 0.0, "").through_line(),
        "filtering (not passed through yet)"
    );
    assert_eq!(
        st(true, false, 12.0, "").through_line(),
        "filtering (drift 12.0 ppm, not passed through yet)"
    );
    assert_eq!(
        st(true, false, 12.0, "drift").through_line(),
        "filtering (drift 12.0 ppm, through ended: drift)"
    );
    assert_eq!(
        st(true, true, 0.0, "").through_line(),
        "through, fixed 0 ms"
    );
}

/// A lane says whether it plays: not while it fills, from then on until it runs dry.
#[test]
fn a_lane_says_whether_it_plays() {
    let mixer = Mixer::new(48_000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 10,
        ..Default::default()
    });
    assert!(!lane.is_playing());
    let block = vec![vec![0.5f32; 480]; 2];
    lane.push_all(48_000, &block);
    assert!(!lane.is_playing(), "still filling");
    for _ in 0..10 {
        lane.push_all(48_000, &block);
    }
    assert!(lane.is_playing());
    mixer.fill(&mut vec![0.0; 48_000 * 2]);
    assert!(!lane.is_playing(), "run dry");
}
