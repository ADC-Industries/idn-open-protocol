use super::*;

#[test]
fn device_periods_are_powers_of_two() {
    for (block, want) in [
        (960, 1024),
        (480, 512),
        (96, 128),
        (882, 1024),
        (720, 512),
        (10, 32),
    ] {
        assert_eq!(nearest_pow2(block), want, "block {block}");
    }
}

/// The samples pass through exactly when the device has the rate sent and nothing is
/// corrected, whatever is captured.
#[test]
fn samples_pass_through_when_nothing_changes_them() {
    for (dev, out, ppm, through) in [
        (48_000, 48_000, 0.0, true),
        (48_000, 48_000, 1000.0, false),
        (44_100, 48_000, 0.0, false),
        (44_100, 48_000, 1000.0, false),
    ] {
        let cfg = CaptureConfig {
            max_correction_ppm: ppm,
            ..Default::default()
        };
        let r = chain(&cfg, dev, out, 2, 480).unwrap();
        assert_eq!(r.is_through(), through, "{dev} {out} {ppm}");
    }
}

/// The judgement of a device's rate, in the capture's stats and health while it lasts.
#[test]
fn a_rate_judged_is_the_captures_problem() {
    let state = State {
        health: Default::default(),
        live: Default::default(),
        stats: Mutex::new(CaptureStats {
            device: "null".into(),
            device_rate: 48_000,
            ..Default::default()
        }),
    };
    let line = state.rate_judged(Verdict::Fast(2.0), true);
    assert_eq!(state.stats().problem.as_deref(), Some(line.as_str()));
    let st = status_of(&state);
    assert_eq!(st.state, crate::DeviceState::Failing);
    assert_eq!(st.text, line);
    let line = state.rate_judged(Verdict::Back, true);
    assert!(line.contains("at its rate again"), "{line}");
    assert_eq!(state.stats().problem, None);
    assert_eq!(status_of(&state).state, crate::DeviceState::Running);
}

/// On the sound engine's ends, with no card: what the capture is fed leaves numbered
/// without a break, and what arrives so is played.
#[test]
fn a_capture_on_the_sound_engine_is_numbered_and_played_by_its_numbers() {
    use std::time::Instant;
    // A slow card, so that a build without optimisation keeps its pace.
    const RATE: u32 = 12_000;
    const BLOCK: usize = 16;
    let state = Arc::new(State {
        health: Default::default(),
        live: Default::default(),
        stats: Mutex::new(CaptureStats::default()),
    });
    let rate = chain(&CaptureConfig::default(), RATE, RATE, 2, 480).unwrap();
    let mut work = Work::new(
        rate,
        Servo::new(0.0),
        2,
        2,
        RATE,
        Box::new(|_, _, _| {}),
        state.clone(),
    );
    let shared = Arc::new(crate::timed::Shared::default());
    let mut arrivals = crate::timed::TimedIn::new(shared.clone(), RATE, 2);
    // The blocks sent, the samples in them, the last block that did not begin where the
    // one before it ended, and where the next should begin.
    let sent = Arc::new(Mutex::new((0u64, 0u64, 0u64, None::<i64>)));
    let noted = sent.clone();
    work.timed(
        RATE,
        Box::new(move |block, account, _| {
            let channels: Vec<Vec<f32>> = block.channels.iter().map(|c| c.to_vec()).collect();
            let mut n = noted.lock_ok();
            n.0 += 1;
            n.1 += channels[0].len() as u64;
            if n.3.is_some_and(|next| next != account.first) {
                n.2 = n.0;
            }
            n.3 = Some(account.first + channels[0].len() as i64);
            assert_eq!((account.rate, channels.len()), (RATE, 2));
            arrivals.arrived(&account, &channels);
        }),
    )
    .unwrap();
    let mut out = crate::timed::TimedOut::new(shared.clone());
    let (start, mut heard) = (Instant::now(), Vec::new());
    let blocks = 1_500;
    for k in 0..blocks {
        let block: Vec<f32> = (0..BLOCK)
            .flat_map(|i| {
                let t = (k * BLOCK + i) as f64 / f64::from(RATE);
                let x = (0.5 * (std::f64::consts::TAU * 440.0 * t).sin()) as f32;
                [x, x]
            })
            .collect();
        work.feed(&block);
        let mut mix = vec![0.0f32; 2 * BLOCK];
        out.add(&mut mix, 2, 1_333_333);
        heard.extend(mix.iter().step_by(2).copied());
        // A card's pace.
        let due = start + Duration::from_nanos((k as u64 + 1) * 1_333_333);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    let (sent_blocks, samples, last_break, _) = *sent.lock_ok();
    assert!(sent_blocks > 1_300, "{sent_blocks} blocks");
    // (This test's own start may be rough: its first calls come when the machine lets
    // them.)
    assert!(last_break < 200, "the numbers broke at block {last_break}");
    // As many samples as frames, but for the first twentieth of a second (which only
    // tells the card's time), what the converter still holds and what the clock of this
    // test is off.
    let frames = (blocks * BLOCK) as f64 - f64::from(RATE) / 20.0;
    assert!((samples as f64 - frames).abs() < 0.02 * frames, "{samples}");
    // The tone is heard at the other end.
    let tail = &heard[heard.len() - RATE as usize / 2..];
    let rms = (tail.iter().map(|x| x * x).sum::<f32>() / tail.len() as f32).sqrt();
    assert!(rms > 0.2, "rms {rms}");
    let line = shared.line().expect("something plays");
    assert!(line.starts_with("sound engine: "), "{line}");
}
