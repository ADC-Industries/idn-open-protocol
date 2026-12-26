use super::*;
use std::sync::mpsc;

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

/// `Work` fed straight (no device): the sink's blocks joined back together must be
/// the input, sample for sample after the filter's delay, whatever size the device
/// delivers in, and the timecodes must count samples exactly.
fn run(calls: &[usize]) -> (Vec<f32>, Vec<(i64, usize)>, Vec<f32>) {
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(State {
        health: Default::default(),
        live: Default::default(),
        stats: Mutex::new(CaptureStats::default()),
    });
    let mut w = Work::new(
        Rate::new(48000, 48000, 1, 960, 0.002).unwrap(),
        Servo::new(0.0), // no clock in a test: no correction
        2,
        1,
        48000,
        Box::new(move |b: &mut AudioBlock, tc: i64, _| {
            tx.send((tc, b.channels[0].clone())).unwrap()
        }),
        state.clone(),
    );
    let mut input = Vec::new();
    let mut t = 0usize;
    for &n in calls {
        let data: Vec<f32> = (0..n)
            .flat_map(|i| {
                let v = ((t + i) as f32 * 2.0 * std::f32::consts::PI * 997.0 / 48000.0).sin();
                [v, -v]
            })
            .collect();
        t += n;
        input.extend((0..n).map(|i| data[2 * i]));
        w.feed(&data);
    }
    let mut out = Vec::new();
    let mut tcs = Vec::new();
    while let Ok((tc, b)) = rx.try_recv() {
        tcs.push((tc, b.len()));
        out.extend(b.iter().copied());
    }
    // The counters the audio thread keeps without a lock, as read back.
    let st = state.stats();
    assert_eq!((st.frames_in, st.blocks_out), (t as u64, tcs.len() as u64));
    (input, tcs, out)
}

fn check(calls: &[usize]) {
    let (input, tcs, out) = run(calls);
    let total: usize = calls.iter().sum();
    assert!(out.len() >= total - 960, "{} of {total}", out.len());
    // The best lag is the filter delay; at it, no sample may be off (a lost frame
    // shows as a phase jump of a whole sample: error ~0.13 at 997 Hz).
    let err_at = |d: usize| {
        (d + 2000..out.len())
            .map(|i| (out[i] - input[i - d]).abs())
            .fold(0.0f32, f32::max)
    };
    let (d, err) = (0..400usize)
        .map(|d| (d, err_at(d)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    assert!(err < 0.02, "{calls:?}: max error {err} at lag {d}");
    // Timecodes: each block starts where the previous ended, to the sample.
    let mut expect = tcs[0].0;
    for (tc, n) in &tcs {
        assert!((tc - expect).abs() <= 1, "timecode {tc} expected {expect}");
        expect = tc + (*n as i64 * 10_000_000 / 48000);
    }
}

/// Input lost for 200 ms (a stalled device): the timecodes after it move on by that
/// much, so they stay with the clock (200 ms behind from then on).
#[test]
fn timecodes_move_on_by_lost_input() {
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(State {
        health: Default::default(),
        live: Default::default(),
        stats: Mutex::new(CaptureStats::default()),
    });
    let mut w = Work::new(
        Rate::new(48000, 48000, 1, 960, 0.002).unwrap(),
        Servo::new(0.0),
        1,
        1,
        48000,
        Box::new(move |b: &mut AudioBlock, tc: i64, _| tx.send((tc, b.channels[0].len())).unwrap()),
        state.clone(),
    );
    let data = vec![0.25f32; 960];
    let ms = |m: u64| m as f64 / 1000.0;
    // 20 ms a call: 4 s, then 200 ms with nothing, then 1 s more.
    for k in 0..200 {
        w.feed_at(&data, ms(20 * k));
    }
    for k in 0..50 {
        w.feed_at(&data, ms(4_200 + 20 * k));
    }
    let tcs: Vec<(i64, usize)> = rx.try_iter().collect();
    let frames: usize = tcs.iter().map(|t| t.1).sum();
    let (first, last) = (tcs[0], tcs[tcs.len() - 1]);
    let end = last.0 + (last.1 as i64 * 10_000_000 / 48000);
    // How far the timecodes moved beyond the samples counted, in ms.
    let moved = (end - first.0 - (frames as i64 * 10_000_000 / 48000)) as f64 / 10_000.0;
    assert!((moved - 200.0).abs() < 25.0, "moved {moved} ms");
    assert_eq!(state.stats().resyncs, 1);
}

/// The device starts to deliver 2.4 ms later (its blocks the same, nothing lost):
/// each block's first sample is still said to be taken when it was, by the count
/// of samples, not 2.4 ms later (a receiver playing by time would move its sound
/// by that, and back again while the servo takes the lead back).
#[test]
fn a_blocks_time_stays_with_its_samples_when_delivery_moves() {
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(State {
        health: Default::default(),
        live: Default::default(),
        stats: Mutex::new(CaptureStats::default()),
    });
    let now = Arc::new(Mutex::new(0.0f64));
    let at = now.clone();
    let mut w = Work::new(
        Rate::new(48000, 48000, 1, 96, 0.002).unwrap(),
        Servo::new(0.0),
        1,
        1,
        48000,
        Box::new(move |_: &mut AudioBlock, tc: i64, age: Duration| {
            tx.send((tc, *at.lock().unwrap() - age.as_secs_f64()))
                .unwrap()
        }),
        state.clone(),
    );
    let data = vec![0.25f32; 96];
    let feed = |w: &mut Work, t: f64| {
        *now.lock().unwrap() = t;
        w.feed_at(&data, t);
    };
    // 2 ms a call for 6 s; then every call 2.4 ms later, for 2 s.
    for k in 0..3000 {
        feed(&mut w, k as f64 * 0.002);
    }
    for k in 3000..4000 {
        feed(&mut w, k as f64 * 0.002 + 0.0024);
    }
    // When each block was taken against its timecode (the count of samples): the
    // same before and after, within what the servo stretched in those 2 s.
    let v: Vec<(i64, f64)> = rx.try_iter().collect();
    let off = |(tc, taken): (i64, f64)| (taken - (tc - v[0].0) as f64 / 1e7) * 1000.0;
    let mean = |s: &[(i64, f64)]| s.iter().map(|&x| off(x)).sum::<f64>() / s.len() as f64;
    let n = v.len();
    let before = mean(&v[n * 5 / 8..n * 6 / 8 - 10]);
    let after = mean(&v[n * 6 / 8 + 10..]);
    assert!((after - before).abs() < 0.3, "moved {} ms", after - before);
    assert_eq!(state.stats().resyncs, 0);
}

/// A device that delivers 512 frames at a time, sent on in blocks of 480: what
/// waits for the next block goes up and down, and every block's first sample is
/// still said to be at least the block's length old (it was said about half a
/// block younger, by the mean: a receiver playing by time kept that much less).
#[test]
fn a_blocks_first_sample_is_at_least_a_block_old() {
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(State {
        health: Default::default(),
        live: Default::default(),
        stats: Mutex::new(CaptureStats::default()),
    });
    let mut w = Work::new(
        Rate::new(48000, 48000, 1, 480, 0.002).unwrap(),
        Servo::new(0.0),
        1,
        1,
        48000,
        Box::new(move |_: &mut AudioBlock, _: i64, age: Duration| {
            tx.send(age.as_secs_f64() * 1000.0).unwrap()
        }),
        state.clone(),
    );
    let data = vec![0.25f32; 512];
    for k in 0..800 {
        w.feed_at(&data, k as f64 * 512.0 / 48000.0);
    }
    let ages: Vec<f64> = rx.try_iter().collect();
    let late = &ages[ages.len() / 2..];
    let (least, most) = late
        .iter()
        .fold((f64::MAX, 0.0f64), |(a, b), &x| (a.min(x), b.max(x)));
    assert!(least > 9.5, "least {least} ms");
    assert!(most < 23.0, "most {most} ms");
}

/// A device with no clock (ALSA's `null`: a block costs it 1/37 of its length) is
/// found too fast after its first two windows, said with how much, and from then on held
/// to its rate, nothing dropped; back at its rate (a clock, its blocks a little early
/// and late), it is said to be back within two windows.
#[test]
fn a_device_with_no_clock_is_found_out_and_paced() {
    let (rate, frames) = (48_000u32, 128usize);
    let len = frames as f64 / rate as f64;
    let mut p = Pacer::new(rate);
    let (mut now, mut sent) = (0.0f64, 0u64);
    let mut fast_at = None;
    while now < 20.0 {
        now += len / 37.0;
        let (wait, v) = p.block(frames, now);
        sent += frames as u64;
        now += wait;
        if let Some(v) = v {
            assert!(fast_at.is_none(), "said once: {v:?}");
            let Verdict::Fast(r) = v else { panic!("{v:?}") };
            assert!((30.0..45.0).contains(&r), "ratio {r}");
            fast_at = Some((now, sent));
        }
    }
    let (at, sent_then) = fast_at.expect("found too fast");
    assert!(
        (FAST_SETTLE_S + 2.0 * FAST_WINDOW_S..FAST_SETTLE_S + 2.0 * FAST_WINDOW_S + 0.1)
            .contains(&at),
        "found at {at} s"
    );
    // Before: at most MAX_AHEAD_S ahead of real time; after: at the rate exactly.
    assert!(sent_then as f64 / rate as f64 <= at + MAX_AHEAD_S + 2.0 * len);
    let paced = (sent - sent_then) as f64 / rate as f64 / (now - at);
    assert!((paced - 1.0).abs() < 0.001, "paced at {paced} of the rate");
    // Back at its rate, with jitter: said within two windows, no waits from then.
    let start = now;
    let mut back_at = None;
    for k in 0..1_000_000u64 {
        let j = [0.0003, -0.0002, 0.0002, -0.0003][(k % 4) as usize];
        let t = start + (k + 1) as f64 * len + j;
        let (wait, v) = p.block(frames, t);
        if let Some(v) = v {
            assert_eq!(v, Verdict::Back);
            back_at = Some(t);
        }
        if back_at.is_some_and(|b| t > b + 1.0) {
            assert_eq!(wait, 0.0, "waited at {t}");
        }
        if t > start + 3.0 * FAST_WINDOW_S {
            break;
        }
    }
    let b = back_at.expect("said to be back");
    assert!(
        b - start <= 2.0 * FAST_WINDOW_S + 0.1,
        "back after {} s",
        b - start
    );
}

/// A card with a clock (500 ppm fast, its blocks jittering, a burst of buffered sound
/// at the start) for an hour: never waited for, never said.
#[test]
fn a_card_with_a_clock_is_left_alone() {
    let (rate, frames) = (48_000u32, 1024usize);
    let len = frames as f64 / rate as f64;
    let mut p = Pacer::new(rate);
    // The burst: 0.3 s at once.
    for _ in 0..14 {
        assert_eq!(p.block(frames, 0.0), (0.0, None));
    }
    let mut k = 0u64;
    loop {
        k += 1;
        let j = [0.002, -0.001, 0.0, -0.002, 0.001][(k % 5) as usize];
        let t = k as f64 * len / 1.0005 + j;
        assert_eq!(p.block(frames, t), (0.0, None), "at {t} s");
        if t > 3600.0 {
            break;
        }
    }
    // 3% fast: found, said as 3%.
    let mut p = Pacer::new(rate);
    let mut said = None;
    for k in 0..400u64 {
        let (_, v) = p.block(frames, k as f64 * len / 1.03);
        said = said.or(v);
    }
    let Some(Verdict::Fast(r)) = said else {
        panic!("{said:?}")
    };
    assert_eq!(faster(r), "3%");
    // A rate of 0 (not known): nothing done.
    assert_eq!(Pacer::new(0).block(frames, 0.0), (0.0, None));
}

/// A card that stalls for 100 ms and then brings what it kept is not taken for one with no
/// clock, wherever in a window the stall falls. (Its burst at a window's start was over the
/// limit for that window.)
#[test]
fn a_stall_is_not_a_missing_clock() {
    let (rate, frames) = (48_000u32, 512usize);
    let len = frames as f64 / rate as f64;
    for at in 0..700u64 {
        let mut p = Pacer::new(rate);
        let began = FAST_SETTLE_S + at as f64 * len;
        for k in 0..1_200u64 {
            let t = k as f64 * len;
            let t = if (began..began + 0.1).contains(&t) {
                began + 0.1
            } else {
                t
            };
            assert_eq!(p.block(frames, t), (0.0, None), "stalled at {began}, {t} s");
        }
    }
}

/// A device whose own clock calls: found too fast and said, never waited for.
#[test]
fn a_devices_own_clock_is_never_held_up() {
    let (rate, frames) = (44_100u32, 256usize);
    let mut p = Pacer::new(rate);
    p.waits = false;
    let mut said = Vec::new();
    for k in 0..2_000u64 {
        let (wait, v) = p.block(frames, k as f64 * frames as f64 / 48_000.0);
        assert_eq!(wait, 0.0);
        said.extend(v);
    }
    assert!(
        matches!(said[..], [Verdict::Fast(r)] if (r - 48.0 / 44.1).abs() < 0.001),
        "{said:?}"
    );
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

#[test]
fn too_fast_said_plainly() {
    assert_eq!(
        too_fast_text("null", 37.2, 48000, true),
        "the device 'null' delivers sound 37 times faster than its rate (no clock?): paced to 48000 Hz here"
    );
    assert_eq!(
        too_fast_text("Card", 1.088, 44100, false),
        "the device 'Card' delivers sound 9% faster than its rate of 44100 Hz: open it again at the rate it has"
    );
    assert_eq!(faster(1.034), "3%");
    assert_eq!(faster(2.0), "2 times");
}

#[test]
fn blocks_of_any_device_size_are_continuous() {
    check(&[960; 60]);
    check(&[480; 120]);
    check(&[16384; 4]); // a device with a huge buffer, delivering in bursts
    check(&[1000, 24, 960, 3000, 1, 960, 960, 7000]);
}
