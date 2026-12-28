//! By site time and on the device's own clock.

use super::*;

/// R33-A (2026-11-16): a source whose sound is 6 ms old when it gets here (a
/// network-audio device's blocks, stamped with their time on its network), by site time
/// at a 2 ms target, 1 ms blocks. It never started: every block was "too old" and
/// dropped, with nothing counted. Now, after 200 ms of that, the target takes the age in
/// and the lane plays; adapting, it doesn't come back down under it.
fn an_old_source_by_time(adaptive: bool) -> (bool, LaneStats, u64) {
    let _turn = REAL_TIME.lock_ok();
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let (shared, mut inner, mut cfg, stats) = rig(2);
    if adaptive {
        cfg.adaptive = true;
        cfg.min_ms = 1;
    }
    let start = Instant::now();
    // Each block's time: 6 ms before it is pushed.
    let t0 = crate::ptp::mono_ns() as Ns - 6_000_000;
    let (mut pushed, mut next_push, mut next_pull) = (0u64, start, start);
    let (mut heard_late, mut underruns_at_3s) = (false, 0);
    let mut out = [0f32; 128];
    while start.elapsed() < Duration::from_secs(8) {
        let now = Instant::now();
        if now >= next_push {
            let ch = vec![0.25f32; 48];
            push_inner(
                &shared,
                &mut inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                Some((t0 + pushed as Ns * 1_000_000, map)),
            );
            pushed += 1;
            next_push += Duration::from_micros(1000);
        }
        if now >= next_pull {
            out.fill(0.0);
            shared.fill(&mut out);
            // Sound in the last three seconds: it plays, and went on playing.
            if start.elapsed() >= Duration::from_secs(5) && out.iter().any(|x| x.abs() > 0.2) {
                heard_late = true;
            }
            next_pull += Duration::from_micros(64 * 1_000_000 / 48_000);
        }
        if underruns_at_3s == 0 && start.elapsed() >= Duration::from_secs(3) {
            underruns_at_3s = shared.underruns.load(Ordering::Relaxed).max(1);
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let late_underruns = shared.underruns.load(Ordering::Relaxed).max(1) - underruns_at_3s;
    let st = stats.lock_ok().clone();
    (heard_late, st, late_underruns)
}

#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn an_old_source_by_time_plays_at_a_set_latency() {
    let (heard, st, late_underruns) = an_old_source_by_time(false);
    assert!(st.by_time);
    assert!(
        heard,
        "silent: margin {} ms, late {} ms",
        st.margin_ms, st.late_ms
    );
    // The 2 ms set and at least the 4 ms more the source's age needs.
    assert!(st.margin_ms >= 4.0, "margin {} ms", st.margin_ms);
    assert!(late_underruns < 5, "{late_underruns} underruns after 3 s");
}

#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn an_old_source_by_time_plays_adapting() {
    let (heard, st, late_underruns) = an_old_source_by_time(true);
    assert!(st.by_time && st.adaptive);
    assert!(
        heard,
        "silent: target {} ms, late {} ms",
        st.target_ms, st.late_ms
    );
    // Not back under the source's age once settled.
    assert!(st.target_ms >= 6, "target {} ms", st.target_ms);
    assert!(late_underruns < 5, "{late_underruns} underruns after 3 s");
}

#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_small_target_by_time_settles() {
    // (A lane playing in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    // By site time at a 10 ms target, 2 ms blocks up to 1 ms late, a
    // device taking 128 frames: about 100 underruns a second before. Now a few at
    // the start at most, then none.
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let (shared, mut inner, cfg, stats) = rig(10);
    let start = Instant::now();
    let t0 = crate::ptp::mono_ns() as Ns;
    let (mut pushed, mut next_push, mut next_pull) = (0u64, start, start);
    let jitter = |n: u64| Duration::from_micros((n * 7919 % 11) * 100);
    let mut at_3s = None;
    while start.elapsed() < Duration::from_secs(6) {
        let now = Instant::now();
        if now >= next_push + jitter(pushed) {
            let ch = vec![0.1f32; 96];
            push_inner(
                &shared,
                &mut inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                Some((t0 + pushed as Ns * 2_000_000, map)),
            );
            pushed += 1;
            next_push += Duration::from_micros(2000);
        }
        if now >= next_pull {
            shared.fill(&mut [0f32; 256]);
            next_pull += Duration::from_micros(128 * 1_000_000 / 48_000);
        }
        if at_3s.is_none() && start.elapsed() >= Duration::from_secs(3) {
            at_3s = Some(shared.underruns.load(Ordering::Relaxed));
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let (total, late) = (
        shared.underruns.load(Ordering::Relaxed),
        shared.underruns.load(Ordering::Relaxed) - at_3s.unwrap(),
    );
    let st = stats.lock_ok();
    assert!(st.by_time);
    assert_eq!(
        late, 0,
        "underruns after 3 s ({total} in all), margin {} ms",
        st.margin_ms
    );
    assert!(total < 10, "{total} underruns at the start");
}
/// A lane on the device's own clock (exactly 48 kHz both sides) for `secs`, by site time
/// if `timed` (else held by its fill, as a program and the desk on one machine are),
/// samples passing through from 2 s on (settled) if `force`, else when it decides to;
/// `paced`: the source and the consumer both say they are paced by the site clock. When
/// it started passing through (from the start), the blocks after that were exactly the
/// input, the underruns after 2 s, and its stats at the end.
fn on_the_device_clock(
    force: bool,
    timed: bool,
    paced: bool,
    secs: u64,
) -> (Option<Duration>, u32, u64, LaneStats) {
    let _turn = REAL_TIME.lock_ok();
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let (mut shared, mut inner, cfg, stats) = rig(20);
    shared.through = true;
    // (As `Lane::push_timed_paced` and `Mixer::set_site_paced` set them.)
    inner.paced = paced && timed;
    shared.site_paced.store(paced, Ordering::Relaxed);
    let start = Instant::now();
    let t0 = crate::ptp::mono_ns() as Ns;
    let (mut pushed, mut pulled, mut next_push, mut next_pull) = (0u64, 0u64, start, start);
    let mut at_2s = None;
    let mut through_at = None;
    let mut out = [0f32; 256];
    let mut exact = 0;
    while start.elapsed() < Duration::from_secs(secs) {
        let now = Instant::now();
        if now >= next_push {
            let ch = vec![0.25f32; 96];
            push_inner(
                &shared,
                &mut inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                timed.then_some((t0 + pushed as Ns * 2_000_000, map)),
            );
            if force && pushed == 1000 {
                inner.rate.as_mut().unwrap().2.set_through(true);
                inner.watch.timed = timed;
                inner.watch.moved = 0.0;
            }
            pushed += 1;
            next_push += Duration::from_micros(2000);
        }
        if now >= next_pull {
            shared.fill(&mut out);
            // Exactly 48 kHz (2666 µs a block would be 250 ppm fast).
            pulled += 1;
            next_pull = start + Duration::from_nanos(pulled * 128 * 1_000_000_000 / 48_000);
            if through_at.is_some_and(|t: Instant| now.duration_since(t).as_millis() > 100) {
                // The filter's ripple is gone: the samples themselves.
                exact += out.iter().all(|&v| v == 0.25) as u32;
            }
        }
        if at_2s.is_none() && start.elapsed() >= Duration::from_secs(2) {
            at_2s = Some(shared.underruns.load(Ordering::Relaxed));
        }
        if through_at.is_none() && stats.lock_ok().through {
            through_at = Some(now);
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let late = shared.underruns.load(Ordering::Relaxed) - at_2s.unwrap();
    let st = stats.lock_ok().clone();
    (through_at.map(|t| t.duration_since(start)), exact, late, st)
}

/// Passing through on the device's clock: the samples themselves, played on without
/// a gap, and still passing through at the end (what offset there was set right by a
/// cut or a pad, not by leaving).
#[test]
fn passing_through_plays_the_samples_themselves() {
    for timed in [true, false] {
        let (through_at, exact, late, st) = on_the_device_clock(true, timed, false, 9);
        assert!(through_at.is_some());
        assert!(
            st.through,
            "timed {timed}: left passing through ({}), late {} ms, fill {} against {} ms",
            st.through_ended, st.late_ms, st.fill_ms, st.hold_ms
        );
        assert!(
            exact > 1000,
            "timed {timed}: {exact} blocks exactly the input"
        );
        assert_eq!(late, 0, "timed {timed}: underruns after 2 s");
    }
}

/// The same, deciding by itself: steady for the calm time with no drift measured, the
/// samples pass through. Real time: a 3 s window (30 s outside tests) under a loaded
/// test run measures up to tens of ppm.
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_lane_on_the_device_clock_passes_through() {
    for timed in [true, false] {
        let (through_at, exact, late, st) = on_the_device_clock(false, timed, false, 20);
        assert!(
            through_at.is_some(),
            "timed {timed}: never passed through: drift {} ppm, late {} ms, fill {} \
                 against {} ms, correction {} ppm",
            st.calm_drift_ppm,
            st.late_ms,
            st.fill_ms,
            st.hold_ms,
            st.correction_ppm
        );
        assert!(st.through, "timed {timed}: left passing through");
        assert!(
            exact > 100,
            "timed {timed}: {exact} blocks exactly the input"
        );
        assert_eq!(late, 0, "timed {timed}: underruns after 2 s");
    }
}

/// The same with the source and the consumer both paced by the site clock (F2,
/// idn-clock.md §C.4): passing through once it plays steadily, without the calm's
/// seconds of measuring, and still passing through at the end (proven as ever).
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_site_paced_lane_passes_through_at_once() {
    let (paced_at, exact, late, st) = on_the_device_clock(false, true, true, 10);
    let paced_at = paced_at.unwrap_or_else(|| {
        panic!(
            "never passed through: late {} ms, correction {} ppm, ended {:?}",
            st.late_ms, st.correction_ppm, st.through_ended
        )
    });
    assert!(st.through, "left passing through ({})", st.through_ended);
    assert!(exact > 100, "{exact} blocks exactly the input");
    assert_eq!(late, 0, "underruns after 2 s");
    // Not paced: the calm's 3 s (in tests) of measuring first, so at least a second later.
    let (calm_at, ..) = on_the_device_clock(false, true, false, 10);
    if let Some(calm_at) = calm_at {
        assert!(
            paced_at + Duration::from_secs(1) <= calm_at,
            "paced: through at {paced_at:?}; not paced: at {calm_at:?}"
        );
    }
}

/// Trusted (the source and the consumer paced by the site clock), the samples pass
/// through at the second steady reading within a millisecond; passing through is proven
/// as ever (a second fix within 5 minutes ends it), and after that end only the measured
/// calm decides, at its doubled length. Not trusted, or at another rate, the calm as
/// before.
#[test]
fn trusted_passing_through_starts_at_once_and_is_still_proven() {
    let s = {
        let t0 = Instant::now();
        move |secs: u64| t0 + Duration::from_secs(secs)
    };
    let same_rate = || {
        let mut r = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
        r.allow_through(true);
        r
    };
    // Not trusted: two steady readings are not the calm.
    let (mut rate, mut w) = (same_rate(), Watch::new());
    for n in 0..2 {
        assert_eq!(w.watch(&mut rate, true, 0.0, 0.2, s(n), true, false), None);
    }
    assert!(!rate.is_through());
    // Trusted: not on one reading, nor more than a millisecond off; then at once.
    let (mut rate, mut w) = (same_rate(), Watch::new());
    w.watch(&mut rate, true, 0.0, 1.5, s(0), true, true);
    assert!(!rate.is_through(), "one reading");
    w.watch(&mut rate, true, 0.0, 1.2, s(1), true, true);
    assert!(!rate.is_through(), "over a millisecond off");
    w.watch(&mut rate, true, 0.0, 0.4, s(2), true, true);
    assert!(
        rate.is_through(),
        "steady and within a millisecond: through"
    );
    assert!(w.timed && w.calm.is_none() && w.fix.is_none());
    // Proven as ever: the third fix the same way, each within 5 minutes of the last,
    // ends it, for drift. One the other way (a source's sound wandering about its
    // stamps) starts the count again.
    let mut relevel: Relevel = None;
    stands_still(&mut w, &mut rate, 1.5, 10, &mut relevel);
    assert!(relevel.is_some() && rate.is_through(), "the first fix");
    relevel = None;
    stands_still(&mut w, &mut rate, -1.5, 20, &mut relevel);
    assert!(relevel.is_some() && rate.is_through(), "one the other way");
    relevel = None;
    stands_still(&mut w, &mut rate, -1.5, 30, &mut relevel);
    assert!(
        relevel.is_some() && rate.is_through(),
        "a second the same way"
    );
    relevel = None;
    stands_still(&mut w, &mut rate, 1.2, 40, &mut relevel);
    assert!(
        relevel.is_some() && rate.is_through(),
        "the other way again"
    );
    relevel = None;
    stands_still(&mut w, &mut rate, 1.2, 100, &mut relevel);
    assert!(relevel.is_some() && rate.is_through(), "a second that way");
    relevel = None;
    stands_still(&mut w, &mut rate, 1.2, 450, &mut relevel);
    assert!(
        rate.is_through(),
        "over 5 minutes after the last: the first again"
    );
    relevel = None;
    stands_still(&mut w, &mut rate, 1.2, 500, &mut relevel);
    assert!(relevel.is_some() && rate.is_through());
    relevel = None;
    stands_still(&mut w, &mut rate, 1.2, 550, &mut relevel);
    assert!(!rate.is_through(), "the third the same way");
    assert_eq!(w.ended, "drift");
    assert!(w.doubted);
    // From then on the calm decides, at its doubled length, trusted or not.
    let calm = w.calm_for.as_secs();
    for n in 21..21 + calm {
        assert_eq!(w.watch(&mut rate, true, 0.0, 0.25, s(n), true, true), None);
        assert!(
            !rate.is_through(),
            "trusted again {} s after the drift",
            n - 20
        );
    }
    let drift = w.watch(&mut rate, true, 0.0, 0.25, s(21 + calm), true, true);
    assert!(drift.is_some_and(|d| d.abs() < 1e-6), "{drift:?}");
    assert!(rate.is_through(), "the calm measured: through");
    // At another rate nothing passes through: the calm goes on measuring the drift.
    let mut other = Rate::new(44100, 48000, 2, 96, 0.003).unwrap();
    other.allow_through(true);
    let mut w = Watch::new();
    let mut measured = None;
    for n in 0..=w.calm_for.as_secs() {
        measured = w.watch(&mut other, true, 0.0, 0.25, s(n), true, true);
    }
    assert!(measured.is_some_and(|d| d.abs() < 1e-6), "{measured:?}");
    assert!(!other.is_through());
}
/// A lower latency by site time (idn-routing.md §A.12): the surplus is
/// cut within a second or two, not slewed off at 1000 ppm (60 ms to 2 took a minute),
/// and the margin underruns added to the old latency is gone.
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_lower_latency_by_time_is_cut_at_once() {
    // (A lane playing in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 60,
        max_correction_ppm: 1000.0,
        ..Default::default()
    });
    lane.inner.lock_ok().margin_ms = 6.0;
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let start = Instant::now();
    let t0 = crate::ptp::mono_ns() as Ns;
    let (mut pushed, mut next_push, mut next_pull) = (0u64, start, start);
    let mut changed: Option<(Instant, f64)> = None;
    let mut settled_after = None;
    while start.elapsed() < Duration::from_secs(9) {
        let now = Instant::now();
        if now >= next_push {
            let ch = vec![0.1f32; 96];
            let at = t0 + pushed as Ns * 2_000_000;
            let cfg = lane.cfg.lock_ok().clone();
            push_inner(
                &lane.shared,
                &mut lane.inner.lock_ok(),
                &PushCfg::of(&cfg),
                &lane.stats,
                48000,
                &[ch.clone(), ch],
                None,
                Some((at, map)),
            );
            pushed += 1;
            next_push += Duration::from_micros(2000);
        }
        if now >= next_pull {
            let mut buf = vec![0f32; 128 * 2];
            mixer.fill(&mut buf);
            next_pull += Duration::from_micros(128 * 1_000_000 / 48_000);
        }
        if changed.is_none() && start.elapsed() >= Duration::from_secs(4) {
            let held = lane.stats().fill_ms;
            lane.set_latency(2);
            assert_eq!(
                lane.inner.lock_ok().margin_ms,
                0.0,
                "the old latency's margin gone"
            );
            changed = Some((now, held));
        }
        if let Some((t, _)) = changed
            && settled_after.is_none()
            && now.duration_since(t) > Duration::from_millis(200)
            && lane.stats().fill_ms < 12.0
        {
            settled_after = Some(now.duration_since(t));
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let st = lane.stats();
    let (_, held_before) = changed.unwrap();
    assert!(held_before > 50.0, "60 ms held before: {held_before:.1}");
    let took = settled_after.expect("never down to the new latency");
    assert!(took < Duration::from_secs(3), "took {took:?}");
    assert!(
        st.dropped_ms > 40.0,
        "the surplus cut: {:.1} ms",
        st.dropped_ms
    );
    // (Underruns at 2 ms in a test thread may grow it again, a step of 1 ms each.)
    eprintln!(
        "took {took:?}, dropped {:.1} ms, margin now {:.1} ms",
        st.dropped_ms, st.margin_ms
    );
}

#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn two_lanes_by_time_play_the_same_sample() {
    // (Lanes playing in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    // idn-clock.md §C.6 test 3: the same 2 ms blocks, site-timed, 0-3 ms late, into
    // two devices whose clocks run 200 ppm fast and 300 ppm slow. Played by time with
    // the same latency, they play the same source sample within 1 ms. The signal is
    // the source sample's index, so what plays says which sample it is.
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let mut rigs = [rig(20), rig(20)];
    let drift = [200e-6, -300e-6];
    let start = Instant::now();
    let t0 = crate::ptp::mono_ns() as Ns;
    let (block, dev_block) = (96usize, 128usize);
    let mut next_pull = [start, start];
    let (mut pushed, mut next_push) = (0u64, start);
    let jitter = |n: u64| Duration::from_micros((n * 7919 % 31) * 100);
    // (when, index playing) per device, after 10 s (drifts this large take a few seconds
    // to learn; real devices are within about 50 ppm).
    let mut seen: [Vec<(i64, f32)>; 2] = [Vec::new(), Vec::new()];
    while start.elapsed() < Duration::from_secs(16) {
        let now = Instant::now();
        if now >= next_push + jitter(pushed) {
            let first = pushed as usize * block;
            let ch: Vec<f32> = (0..block).map(|i| (first + i) as f32).collect();
            let at = t0 + pushed as Ns * 2_000_000;
            for (shared, inner, cfg, stats) in rigs.iter_mut() {
                push_inner(
                    shared,
                    inner,
                    &PushCfg::of(cfg),
                    stats,
                    48000,
                    &[ch.clone(), ch.clone()],
                    None,
                    Some((at, map)),
                );
            }
            pushed += 1;
            next_push += Duration::from_micros(2000);
        }
        for d in 0..2 {
            if now >= next_pull[d] {
                let mut buf = vec![0f32; dev_block * 2];
                rigs[d].0.fill(&mut buf);
                // The device's own clock says when its block plays: the pull's scheduled
                // time (a late-woken test thread isn't a late device).
                if start.elapsed() > Duration::from_secs(10)
                    && rigs[d].0.ready.load(Ordering::Relaxed)
                {
                    let at = t0 as i64 + next_pull[d].duration_since(start).as_nanos() as i64;
                    seen[d].push((at, buf[0]));
                }
                let period = dev_block as f64 / (48_000.0 * (1.0 + drift[d]));
                next_pull[d] += Duration::from_secs_f64(period);
            }
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    // Where device 1 was at device 0's moments, by interpolating its line.
    let mut worst = 0f64;
    let mut diffs = Vec::new();
    for &(t, a) in &seen[0] {
        let i = seen[1].partition_point(|&(u, _)| u < t);
        if i == 0 || i >= seen[1].len() {
            continue;
        }
        let ((t1, b1), (t2, b2)) = (seen[1][i - 1], seen[1][i]);
        let b = b1 + (b2 - b1) * ((t - t1) as f32 / (t2 - t1).max(1) as f32);
        let d = ((a - b) / 48.0) as f64;
        diffs.push(((t - t0 as i64) as f64 / 1e9, d));
        worst = worst.max(d.abs());
    }
    for (t, d) in diffs.iter().step_by(100) {
        eprintln!("{t:.2} s: {d:+.3} ms");
    }
    if let Some((t, d)) = diffs
        .iter()
        .max_by(|x, y| x.1.abs().partial_cmp(&y.1.abs()).unwrap())
    {
        eprintln!("worst at {t:.3} s: {d:+.3} ms");
    }
    for r in &rigs {
        let st = r.3.lock_ok();
        eprintln!(
            "late {:.3} ms, ppm {:.0}, dropped {:.1}, underruns {}",
            st.late_ms,
            st.correction_ppm,
            st.dropped_ms,
            r.0.underruns.load(Ordering::Relaxed)
        );
    }
    assert!(rigs.iter().all(|r| r.3.lock_ok().by_time));
    assert!(seen[0].len() > 1000 && seen[1].len() > 1000);
    assert!(worst < 1.0, "the devices were up to {worst:.2} ms apart");
}
/// A lane that starts while the callback has yet to come to it plays in that callback, one
/// it has been to in the next (the first was counted a block later, and started a block
/// early).
#[test]
fn a_start_counts_the_callback_under_way() {
    let (shared, ..) = rig(10);
    shared.fill(&mut [0f32; 128 * 2]);
    let cb = shared.cb_mono.load(Ordering::Relaxed);
    assert_eq!(frames_until_taken(&shared, cb), 128.0, "been to");
    assert_eq!(frames_until_taken(&shared, cb + 1), 0.0, "still to come");
    shared.ready.store(true, Ordering::Relaxed);
    assert_eq!(frames_until_taken(&shared, cb + 1), 128.0, "playing");
}
/// By site time, as a desk plays a lane (10 ms, 2 ms blocks both sides): a tone that
/// starts, pauses and starts again rises each time with one fade and no step (the
/// fade-in was cut short by what the ring held at the start, then a jump to full).
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_timed_start_fades_in_whole() {
    let _turn = REAL_TIME.lock_ok();
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let (shared, mut inner, cfg, stats) = rig(10);
    let start = Instant::now();
    let t0 = crate::ptp::mono_ns() as Ns;
    let (mut block, mut next_push, mut pulled) = (0u64, start, 0u64);
    let mut heard: Vec<f32> = Vec::new();
    while start.elapsed() < Duration::from_secs(4) {
        let now = Instant::now();
        let s = start.elapsed().as_secs_f64();
        if now >= next_push {
            // Silent from 1.5 s to 2.5 s (the source paused).
            if !(1.5..2.5).contains(&s) {
                let ch: Vec<f32> = (0..96u64)
                    .map(|i| 0.5 * ((block * 96 + i) as f32 * std::f32::consts::TAU / 48.0).sin())
                    .collect();
                push_inner(
                    &shared,
                    &mut inner,
                    &PushCfg::of(&cfg),
                    &stats,
                    48000,
                    &[ch.clone(), ch],
                    None,
                    // Taken 7 ms before it arrives (the network, the sender's
                    // block): 3 ms of the 10 left when it starts.
                    Some((t0 + block as Ns * 2_000_000 - 7_000_000, map)),
                );
            }
            block += 1;
            next_push += Duration::from_micros(2000);
        }
        if now >= start + Duration::from_micros(pulled * 2000) {
            let mut buf = [0f32; 96 * 2];
            shared.fill(&mut buf);
            heard.extend(buf.iter().step_by(2));
            pulled += 1;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let peaks: Vec<f32> = heard
        .chunks(48)
        .map(|c| c.iter().fold(0f32, |m, v| m.max(v.abs())) / 0.5)
        .collect();
    let mut starts = Vec::new();
    for k in 1..peaks.len() {
        if peaks[k - 1] < 0.02 && peaks[k] >= 0.02 {
            starts.push(k);
        }
    }
    assert!(starts.len() >= 2, "starts at {starts:?}");
    for &k in &starts {
        let rise = &peaks[k..(k + 12).min(peaks.len())];
        assert!(
            rise.windows(2).all(|w| w[1] - w[0] <= 0.3),
            "a step in the start at {k} ms: {rise:?}"
        );
    }
}

/// Two desks on one machine and one site clock: the sender's blocks
/// of 128 frames and the consumer's pulls both start up to 4 ms late now and then (a
/// thread's turn), catching up after. `by_due`: the blocks stamped, and the pulls
/// counted, by the moment they were due ([`Mixer::fill_planar_at`]); else by the moment
/// they happened, as before. The lane's stats at the end, and its jumps.
fn late_threads(by_due: bool, secs: u64) -> LaneStats {
    let _turn = REAL_TIME.lock_ok();
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let (mut shared, mut inner, cfg, stats) = rig(20);
    shared.through = true;
    inner.paced = true;
    shared.site_paced.store(true, Ordering::Relaxed);
    let start = Instant::now();
    let m0 = crate::ptp::mono_ns();
    let block_ns = 128u64 * 1_000_000_000 / 48_000;
    let (mut pushed, mut pulled) = (0u64, 0u64);
    let mut out = [0f32; 256];
    // A late start: every 37th block of the sender 0 to 4 ms late, every 41st pull too
    // (different each time), the blocks after it at once until caught up.
    let late = |k: u64, every: u64| {
        if k.is_multiple_of(every) {
            Duration::from_micros((k / every * 7919 % 41) * 100)
        } else {
            Duration::ZERO
        }
    };
    while start.elapsed() < Duration::from_secs(secs) {
        let now = Instant::now();
        let pull_due = start + Duration::from_nanos(pulled * block_ns);
        if now >= pull_due + late(pulled, 41) {
            let due = m0 + (pulled * block_ns) as i64;
            shared.block.store(128, Ordering::Relaxed);
            shared.fill(&mut out);
            // (After `fill`, which counts the call's own moment.)
            if by_due {
                shared.cb_mono.store(due, Ordering::Relaxed);
            }
            pulled += 1;
        }
        let push_due = start + Duration::from_nanos(pushed * block_ns);
        if now >= push_due + late(pushed, 37) {
            let ch = vec![0.25f32; 128];
            let stamp = if by_due {
                m0 + (pushed * block_ns) as i64
            } else {
                crate::ptp::mono_ns()
            };
            push_inner(
                &shared,
                &mut inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                Some((stamp as Ns, map)),
            );
            pushed += 1;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    stats.lock_ok().clone()
}

/// By the moments the blocks were due, late starts of either thread move nothing: the
/// lane passes through and stays so, without a jump.
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn late_starts_of_the_threads_are_not_drift() {
    let st = late_threads(true, 25);
    assert!(
        st.through,
        "left passing through ({}): late {} ms, {} jumps, correction {} ppm",
        st.through_ended, st.late_ms, st.jumps, st.correction_ppm
    );
    assert_eq!(st.through_ended, "", "passing through ended once");
    assert_eq!(st.jumps, 0);
}

/// (For the record of what the lab saw: by the moments they happened.)
#[test]
#[ignore = "experiment"]
fn late_starts_by_the_moment_they_happened() {
    let st = late_threads(false, 25);
    eprintln!(
        "through {} ended {:?} late {} ms jumps {} correction {} ppm calm {} ppm",
        st.through, st.through_ended, st.late_ms, st.jumps, st.correction_ppm, st.calm_drift_ppm
    );
}

/// Passing through, the drift is still measured (the state's figure
/// stayed the one the lane was let through with): each calm time of readings gives the
/// offset's slope, and a cut or a pad waiting to be made starts the stretch again.
#[test]
fn the_drift_is_measured_while_passing_through() {
    let t0 = Instant::now();
    let s = |secs: u64| t0 + Duration::from_secs(secs);
    let mut w = Watch::new();
    let mut got = None;
    // The offset rising 0.02 ms a second: the sound coming 20 ppm slow.
    for n in 0..10u64 {
        got = w.through_drift(n as f64 * 0.02, s(n), false);
        if got.is_some() {
            break;
        }
    }
    let d = got.expect("a figure within the calm time");
    assert!((d + 20.0).abs() < 0.5, "{d}");
    assert!(w.thru.is_none(), "the next stretch starts afresh");
    // Set right in between: no figure from readings across the step.
    assert!(w.through_drift(0.1, s(20), false).is_none());
    assert!(w.through_drift(1.2, s(21), true).is_none());
    assert!(w.thru.is_none());
}

/// A level that moves a little every second (a device's 10 ms blocks) doesn't keep the
/// drift from being measured while passing through (the stretch
/// started again at every change and never ended); the changes are taken out of the line.
#[test]
fn the_drift_is_measured_through_small_changes_of_the_level() {
    let t0 = Instant::now();
    let s = |secs: u64| t0 + Duration::from_secs(secs);
    let mut w = Watch::new();
    w.level(40.0);
    let mut got = None;
    for n in 0..10u64 {
        // The level 0.3 ms down on odd seconds: the offset is up by as much.
        let down = if n % 2 == 1 { 0.3 } else { 0.0 };
        w.level(40.0 - down);
        got = w.through_drift(n as f64 * 0.02 + down, s(n), false);
        if got.is_some() {
            break;
        }
    }
    let d = got.expect("a figure within the calm time");
    assert!((d + 20.0).abs() < 0.5, "{d}");
    // A big change starts the stretch again.
    assert!(w.through_drift(0.0, s(20), false).is_none());
    w.level(20.0);
    assert!(w.thru.is_none());
}

/// Passing through, an offset nothing explains for eight seconds running, standing still:
/// the eighth sets it right ([`Watch::hold`]).
fn stands_still(w: &mut Watch, rate: &mut Rate, off: f64, from: u64, relevel: &mut Relevel) {
    let t0 = Instant::now();
    for n in 0..8 {
        assert!(
            relevel.is_none(),
            "not before it has stood still (reading {n})"
        );
        w.hold(rate, off, t0 + Duration::from_secs(from + n), relevel);
    }
}

/// An offset against the clocks in sound without a quiet moment: after 5 s the lane
/// filters it in, and it still counts as a fix against the clocks; the third the same
/// way, each within 5 minutes of the last, ends passing through for drift. (Each was a
/// crossfaded cut at the front: with clocks 10 ppm apart, a dip in a tone every two
/// minutes or so.) A lane by its fill a block's length off is filtered in the same way;
/// far more than that is cut as ever.
#[test]
fn an_offset_in_steady_sound_is_filtered_in() {
    let t0 = Instant::now();
    let s = |secs: u64| t0 + Duration::from_secs(secs);
    let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
    rate.allow_through(true);
    rate.set_through(true);
    let mut w = Watch::new();
    let mut from = 0;
    for nth in 1..=2 {
        let mut relevel: Relevel = None;
        stands_still(&mut w, &mut rate, 1.2, from, &mut relevel);
        let (off, since) = relevel.expect("a fix");
        assert!(
            !w.filter_fix(&mut rate, off, since, since + Duration::from_secs(4)),
            "a quiet moment may come"
        );
        assert!(!w.filter_own(&mut rate, off, since, since + Duration::from_secs(9)));
        assert!(w.filter_fix(&mut rate, off, since, since + Duration::from_secs(5)));
        assert!(!rate.is_through() && w.ended == "offset" && !w.doubted);
        assert!(w.fixes == nth && w.fix.is_some(), "fix {nth}: {}", w.fixes);
        // Brought in by the filter, and steady: through again, the fix remembered.
        from += 20;
        let mut n = from;
        while !rate.is_through() {
            w.watch(&mut rate, true, 0.0, 0.0, s(n), true, false);
            n += 1;
            assert!(n < from + 10, "not through again");
        }
        assert!(w.fix.is_some());
        from = n + 60;
    }
    // The third the same way: the clocks are not one.
    let mut relevel: Relevel = None;
    for n in 0..8 {
        w.hold(&mut rate, 1.2, s(from + n), &mut relevel);
    }
    assert!(relevel.is_none() && !rate.is_through());
    assert!(w.ended == "drift" && w.doubted);
    // A block's length off (a card's callbacks beating against the mixer's blocks): in
    // by the filter too, either way. Far more is not for the filter.
    for (off, filtered) in [(5.4, true), (-4.9, true), (25.0, false)] {
        let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
        rate.allow_through(true);
        rate.set_through(true);
        let mut w = Watch::new();
        let mut relevel: Relevel = None;
        stands_still(&mut w, &mut rate, off, 0, &mut relevel);
        let (off, since) = relevel.expect("a fix");
        let later = since + Duration::from_secs(9);
        assert_eq!(
            w.filter_fix(&mut rate, off, since, later),
            filtered,
            "{off} ms"
        );
        assert_eq!(rate.is_through(), !filtered, "{off} ms");
    }
}

/// An offset still moving is left: a sender that lost 2.4 ms of its capture and brings
/// its sound back over the next seconds is not set right at once and then four times
/// more as it comes back. With the lane's level up 2 ms in the same
/// second, the level's part alone is set right.
#[test]
fn an_offset_still_moving_is_left_while_passing_through() {
    let t0 = Instant::now();
    let s = |secs: u64| t0 + Duration::from_secs(secs);
    let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
    rate.allow_through(true);
    rate.set_through(true);
    let mut w = Watch::new();
    w.level(19.0);
    w.level(21.0);
    // 3.9 ms early: 2 of it the level's. That part is set right, and is no fix.
    let mut relevel: Relevel = None;
    w.hold(&mut rate, -3.9, s(1), &mut relevel);
    assert_eq!(relevel.map(|(off, _)| off), Some(-2.0));
    assert!(w.fix.is_none() && w.fixes == 0);
    // The rest comes back a tenth of a millisecond a second: never still, never set
    // right, and it ends within a millisecond by itself.
    relevel = None;
    for n in 0..20u64 {
        w.hold(&mut rate, -1.9 + 0.1 * n as f64, s(10 + n), &mut relevel);
        assert!(relevel.is_none(), "second {n}");
    }
    assert!(rate.is_through() && w.fix.is_none());
    // One that stands still is set right at its eighth second, a fix as ever.
    stands_still(&mut w, &mut rate, 1.4, 40, &mut relevel);
    assert_eq!(relevel.map(|(off, _)| off), Some(1.4));
    assert!(w.fix.is_some() && w.fixes == 1 && rate.is_through());
}

/// The second a lane's level changed in by half a millisecond or more is marked: its
/// mean offset is of both levels, and a lane passing through is not judged by it (the
/// half the change didn't explain was a fix against the clocks, and
/// the rest a second later another). The next second is judged, the change explaining
/// its offset whole.
#[test]
fn the_second_the_level_changed_in_is_marked() {
    let t0 = Instant::now();
    let s = |secs: u64| t0 + Duration::from_secs(secs);
    let mut w = Watch::new();
    w.level(40.0);
    assert!(!w.changed, "the first look");
    w.level(43.6);
    assert!(w.changed, "up 3.6 ms");
    w.level(43.6);
    assert!(!w.changed, "the second after");
    w.level(43.4);
    assert!(!w.changed, "a little: judged as ever");
    // The second after: 3.4 ms early in all by the level's changes, as measured about. Set right, and
    // no fix against the clocks.
    let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
    rate.allow_through(true);
    rate.set_through(true);
    let mut relevel: Relevel = None;
    w.hold(&mut rate, -3.7, s(3), &mut relevel);
    assert!(relevel.is_some() && rate.is_through());
    assert!(w.fix.is_none() && w.fixes == 0, "the level's own");
}

/// The level a lane holds brought down 1 ms every 5 s (an adapting target walking down
/// from its start guess) is not drift (it read as a steady −200 ppm;
/// no lane passed through while it lasted, and one passing through was ended with "the
/// clocks drifted" and never trusted again).
#[test]
fn a_target_walking_down_is_not_drift() {
    let s = {
        let t0 = Instant::now();
        move |secs: u64| t0 + Duration::from_secs(secs)
    };
    let same_rate = || {
        let mut r = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
        r.allow_through(true);
        r
    };
    // Passing through: each step leaves the lane a millisecond over; set right by a cut
    // each time, for minutes, and still passing through, still trusted.
    let (mut rate, mut w) = (same_rate(), Watch::new());
    w.level(60.0);
    w.watch(&mut rate, true, 0.0, 0.1, s(0), true, true);
    w.watch(&mut rate, true, 0.0, 0.1, s(1), true, true);
    assert!(rate.is_through());
    let mut level = 60.0;
    for n in 2..120u64 {
        let stepped = n % 5 == 0;
        if stepped {
            level -= 1.0;
        }
        w.level(level);
        let mut relevel: Relevel = None;
        // (Set right at once each time: the offset is the step's, then none.)
        w.hold(
            &mut rate,
            if stepped { 1.05 } else { 0.05 },
            s(n),
            &mut relevel,
        );
        assert_eq!(relevel.is_some(), stepped, "second {n}");
        assert!(rate.is_through(), "ended ({}) at second {n}", w.ended);
    }
    assert!(!w.doubted && w.fix.is_none());
    // An offset the level doesn't explain is a fix as ever, and the third ends it.
    let mut relevel: Relevel = None;
    stands_still(&mut w, &mut rate, 1.5, 200, &mut relevel);
    assert!(relevel.is_some() && w.fix.is_some() && rate.is_through());
    relevel = None;
    stands_still(&mut w, &mut rate, 1.5, 210, &mut relevel);
    assert!(relevel.is_some() && rate.is_through());
    relevel = None;
    stands_still(&mut w, &mut rate, 1.5, 220, &mut relevel);
    assert_eq!(w.ended, "drift");

    // Filtering (not trusted): the lane follows the level down by resampling, −200 ppm,
    // its offset steady about zero. The calm measures no drift, and it passes through.
    let (mut rate, mut w) = (same_rate(), Watch::new());
    let mut level = 60.0;
    w.level(level);
    let mut measured = None;
    for n in 0..=w.calm_for.as_secs() * 10 {
        // (A tenth of a second a reading here, so the 3 s calm of tests has its points.)
        let at = s(0) + Duration::from_millis(n * 100);
        if n % 50 == 0 && n > 0 {
            level -= 1.0;
        }
        w.level(level);
        // The offset: a millisecond up at each step, bled off at 200 ppm (0.02 ms a
        // reading) until the next.
        let since = (n % 50) as f64;
        let off = if n >= 50 { 1.0 - since * 0.02 } else { 0.0 };
        measured = w.watch(
            &mut rate,
            true,
            if n >= 50 { -200.0 } else { 0.0 },
            off,
            at,
            true,
            false,
        );
        if measured.is_some() {
            break;
        }
    }
    let drift = measured.expect("the calm measured");
    assert!(drift.abs() < 10.0, "{drift} ppm read as drift");
}

/// The level's own change in sound without a quiet moment: after 5 s the lane filters it
/// in, no fix against the clocks, and passes through again only once the level has stood
/// still, trusted or by the calm. (Each step was a crossfaded cut at the front: a phase
/// jump in a tone every few seconds while an adapting target came down.)
#[test]
fn a_level_change_in_steady_sound_is_filtered_in() {
    let t0 = Instant::now();
    let s = |secs: u64| t0 + Duration::from_secs(secs);
    for trusted in [true, false] {
        let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
        rate.allow_through(true);
        rate.set_through(true);
        let mut w = Watch::new();
        w.level(60.0);
        w.level(59.0);
        w.level(59.0);
        let mut relevel: Relevel = None;
        w.hold(&mut rate, 1.05, s(2), &mut relevel);
        let (off, since) = relevel.expect("asked for");
        assert!(
            !w.filter_own(&mut rate, off, since, s(6)),
            "a quiet moment may come"
        );
        assert!(rate.is_through());
        assert!(w.filter_own(&mut rate, off, since, s(7)));
        assert!(!rate.is_through() && w.ended == "level");
        assert!(!w.doubted && w.fix.is_none() && w.fixes == 0);
        // The target still coming down 1 ms every 5 s: filtered all the way.
        let mut level = 59.0;
        for n in 8..60u64 {
            if n % 5 == 0 {
                level -= 1.0;
            }
            w.level(level);
            w.watch(&mut rate, true, 0.0, 0.0, s(n), true, trusted);
            assert!(
                !rate.is_through(),
                "trusted {trusted}: through at second {n}"
            );
        }
        // Stood still (the last step was at second 55): through again.
        let mut at = None;
        for n in 60..90u64 {
            w.level(level);
            w.watch(&mut rate, true, 0.0, 0.0, s(n), true, trusted);
            if rate.is_through() {
                at = Some(n);
                break;
            }
        }
        let at = at.expect("through once the level stood still");
        assert!((70..80).contains(&at), "trusted {trusted}: at second {at}");
        assert!(!w.slewed);
    }
}

/// An offset that is not the level's own is not the level's to filter in
/// ([`Watch::filter_fix`] takes it), and a change of the level larger than the filter
/// would bring in soon is cut or padded as ever.
#[test]
fn only_the_levels_small_changes_are_filtered_in() {
    let t0 = Instant::now();
    let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
    rate.allow_through(true);
    rate.set_through(true);
    let mut w = Watch::new();
    let mut relevel: Relevel = None;
    stands_still(&mut w, &mut rate, 1.5, 0, &mut relevel);
    let (off, since) = relevel.expect("a fix");
    let later = since + Duration::from_secs(9);
    assert!(!w.filter_own(&mut rate, off, since, later), "the clocks'");
    let mut w = Watch::new();
    w.level(60.0);
    w.level(52.0);
    let mut relevel: Relevel = None;
    w.hold(&mut rate, 8.0, t0, &mut relevel);
    let (off, since) = relevel.expect("asked for");
    let later = since + Duration::from_secs(9);
    assert!(!w.filter_own(&mut rate, off, since, later), "8 ms at once");
    assert!(rate.is_through() && w.ended.is_empty());
}

/// An adapting lane by time settling from a start guess of 60 ms (a tunnel's), 33 ms
/// blocks up to 4 ms late: the first settling went to a target a
/// late block couldn't meet (no device block in it, nor what the resampler holds back),
/// cut its 50 ms in two bites counted as jumps of the clock, underran within seconds
/// and took the guess back with 50 ms of silence. Now one cut, the lane's own, to a
/// target that holds.
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_first_settling_by_time_is_one_cut_and_holds() {
    first_settling(false);
}

/// The same from a sender that stamps a block with its first sample's time (it is a
/// block old, 33 ms, when it comes): the target takes that in as well, so the buffer
/// under it is the same, and it holds (it settled a block too low, ran dry within
/// seconds and took its start guess back, minutes of coming down: a lab check).
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_first_settling_by_time_counts_the_blocks_age() {
    first_settling(true);
}

fn first_settling(aged: bool) {
    let _turn = REAL_TIME.lock_ok();
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let (shared, mut inner, mut cfg, stats) = rig(60);
    cfg.adaptive = true;
    cfg.min_ms = 2;
    inner.auto_ms = 60.0;
    let start = Instant::now();
    let m0 = crate::ptp::mono_ns();
    let block_ns = 1600u64 * 1_000_000_000 / 48_000;
    let pull_ns = 128u64 * 1_000_000_000 / 48_000;
    let (mut pushed, mut pulled) = (0u64, 0u64);
    let mut out = [0f32; 256];
    let (mut settled, mut under_then) = (None, 0);
    while start.elapsed() < Duration::from_secs(8) {
        let now = Instant::now();
        if now >= start + Duration::from_nanos(pulled * pull_ns) {
            shared.block.store(128, Ordering::Relaxed);
            shared.fill(&mut out);
            pulled += 1;
        }
        // (All of the lateness within a third of a second: the tests' window is 1 s.)
        let late = Duration::from_micros(pushed * 7919 % 11 * 400);
        if now >= start + Duration::from_nanos(pushed * block_ns) + late {
            let ch = vec![0.25f32; 1600];
            push_inner(
                &shared,
                &mut inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                Some((
                    (m0 + (pushed * block_ns) as i64 - if aged { block_ns as i64 } else { 0 })
                        as Ns,
                    map,
                )),
            );
            pushed += 1;
            if settled.is_none() && inner.auto_ms < 55.0 {
                settled = Some((now, inner.auto_ms));
                under_then = shared.underruns.load(Ordering::Relaxed);
            }
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let (at, _) = settled.expect("it settled");
    assert!(at.duration_since(start) < Duration::from_secs(4));
    let to = inner.auto_ms;
    // The arrivals' 4 ms with a fifth more, a device block (2.7 ms), the resampler's
    // chunk (2 ms) and its filter's delay (1.4 ms).
    let age = if aged { 33.3 } else { 0.0 };
    // And room for a later block: a sixth of the block, 4 ms at most, less the
    // 0.5 ms counted already.
    assert!((12.5 + age..17.5 + age).contains(&to), "settled at {to} ms");
    let st = stats.lock_ok().clone();
    assert!(st.by_time && st.adaptive);
    assert_eq!(st.jumps, 0, "counted as a jump of {} ms", st.last_jump_ms);
    assert_eq!(
        shared.underruns.load(Ordering::Relaxed),
        under_then,
        "underruns after settling at {to} ms (target {} ms now)",
        st.target_ms
    );
    // (The start guess held the block's age too: the same cut either way.)
    assert!(
        (41.0..53.0).contains(&st.dropped_ms),
        "cut {} ms",
        st.dropped_ms
    );
    assert!(st.late_ms.abs() < 3.0, "{} ms late", st.late_ms);
}

/// The hiccup rule on a lane: with `rise_after` 2 one late second doesn't raise the
/// target (the buffer there is takes it), a second late second in the window does.
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn the_target_rises_at_the_second_late_second() {
    let (after_one, after_two, underruns) = late_seconds(2);
    assert_eq!(underruns, 0, "the 40 ms there are take a block 30 ms late");
    assert!(
        after_one < 41.5,
        "one late second raised it to {after_one} ms"
    );
    assert!(
        after_two > 42.5,
        "two late seconds left it at {after_two} ms"
    );
}

/// A lane by time on 10 ms blocks with a 40 ms floor, one block 30 ms late at 2.2 s and
/// another at 3.4 s: the target a second after each.
fn late_seconds(rise_after: u32) -> (f64, f64, u64) {
    let _turn = REAL_TIME.lock_ok();
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let (shared, mut inner, mut cfg, stats) = rig(40);
    cfg.adaptive = true;
    cfg.min_ms = 40;
    cfg.rise_after = rise_after;
    inner.auto_ms = 40.0;
    let start = Instant::now();
    let m0 = crate::ptp::mono_ns();
    let block_ns = 480u64 * 1_000_000_000 / 48_000;
    let pull_ns = 128u64 * 1_000_000_000 / 48_000;
    let (mut pushed, mut pulled) = (0u64, 0u64);
    let mut out = [0f32; 256];
    let (mut after_one, mut after_two) = (None, None);
    while start.elapsed() < Duration::from_millis(4500) {
        let now = Instant::now();
        if now >= start + Duration::from_nanos(pulled * pull_ns) {
            shared.block.store(128, Ordering::Relaxed);
            shared.fill(&mut out);
            pulled += 1;
        }
        // (Blocks 220 and 340: the ones due at 2.2 s and at 3.4 s.)
        let late = if pushed == 220 || pushed == 340 {
            Duration::from_millis(30)
        } else {
            Duration::ZERO
        };
        if now >= start + Duration::from_nanos(pushed * block_ns) + late {
            let ch = vec![0.25f32; 480];
            push_inner(
                &shared,
                &mut inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                Some(((m0 + (pushed * block_ns) as i64) as Ns, map)),
            );
            pushed += 1;
        }
        let at = start.elapsed();
        if after_one.is_none() && at >= Duration::from_millis(3200) {
            after_one = Some(inner.auto_ms);
        }
        if after_two.is_none() && at >= Duration::from_millis(4400) {
            after_two = Some(inner.auto_ms);
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    (
        after_one.expect("looked at"),
        after_two.expect("looked at"),
        shared.underruns.load(Ordering::Relaxed),
    )
}

/// A target moved in gradually: a step of 1 ms at the slew asked for, the whole of it and no
/// more, one after the other without a stop; a rise, a larger fall and a lane not playing
/// at once.
#[test]
fn a_small_step_down_is_ramped() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut r = Ramp::default();
    assert_eq!(r.step(20.0, 200.0, true, at(0)), 20.0);
    let mut was = 20.0;
    for ms in (10..=10_000u64).step_by(10) {
        let goal = if ms < 5010 { 19.0 } else { 18.0 };
        let now = r.step(goal, 200.0, true, at(ms));
        assert!(
            now <= was && was - now <= 0.002 + 1e-9,
            "{ms} ms: {was} to {now}"
        );
        assert!(now >= goal);
        was = now;
    }
    assert!((r.at_ms() - 18.0).abs() < 0.01, "{}", r.at_ms());
    r.step(18.0, 200.0, true, at(10_100));
    assert!(!r.sliding() && r.at_ms() == 18.0);
    assert!((r.slid - 2.0).abs() < 1e-6);
    assert_eq!(r.step(20.0, 200.0, true, at(10_110)), 20.0, "a rise");
    assert_eq!(r.step(15.0, 200.0, true, at(10_120)), 15.0, "a larger fall");
    assert_eq!(r.step(14.0, 200.0, false, at(10_130)), 14.0, "not playing");
    assert_eq!(r.step(13.0, 0.0, true, at(10_140)), 13.0, "no slew");
    // Found 2 ms over: from there down, in the 10 s that takes.
    assert!(!r.glide_from_above(2.0), "no slew");
    r.step(13.0, 200.0, true, at(10_150));
    assert!(r.glide_from_above(2.0) && r.sliding());
    assert!((r.step(13.0, 200.0, true, at(15_150)) - 14.0).abs() < 1e-6);
    assert_eq!(r.step(13.0, 200.0, true, at(20_160)), 13.0);
}

/// A lane by time with 40 ppm of drift, its target walking down 5 ms: the correction stays
/// about the slew all the way (it swung to −700 ppm at each step), the drift learned is
/// the clocks' alone, and the lane ends 5 ms lower.
#[test]
fn a_walking_target_is_a_steady_correction() {
    let (shared, mut inner, cfg, stats) = rig(20);
    inner.rate = Some((48000, 0, Rate::new(48000, 48000, 2, 96, 0.003).unwrap()));
    inner.timed = true;
    shared.ready.store(true, Ordering::Relaxed);
    let cfg = PushCfg::of(&cfg);
    let t0 = Instant::now();
    // How long after its time the sound plays, ms: moved by the drift and the correction.
    let mut delay = 20.0;
    let (mut lowest, mut highest) = (f64::MAX, f64::MIN);
    // A push every 10 ms; from 40.5 s on (between two of the servo's looks) 1 ms down
    // every 5 s, five times.
    for n in 0..10_000u64 {
        let now = t0 + Duration::from_millis(n * 10);
        let steps = if n < 4050 {
            0
        } else {
            ((n - 4050) / 500 + 1).min(5)
        };
        let target = inner
            .ramp
            .step(20.0 - steps as f64, cfg.slew_ppm, true, now);
        delay += (inner.applied_ppm - 40.0) * 0.01 / 1000.0;
        inner.late_sum += (delay - target) * 1e6;
        inner.late_n += 1;
        shared.fill_n.store(1, Ordering::Relaxed);
        servo_second(
            &shared,
            &mut inner,
            &cfg,
            &stats,
            Measured {
                now,
                per_ms: 48.0,
                rw: 2,
                fade: 240,
                hold: target,
                in_ring_ms: target,
                in_block_ms: 10.0,
                dropped: 0.0,
                recovering: false,
            },
        );
        if n >= 4000 {
            lowest = lowest.min(inner.applied_ppm);
            highest = highest.max(inner.applied_ppm);
            assert!(
                (inner.drift_ppm - 40.0).abs() < 15.0,
                "second {}: {} ppm learned as drift",
                n / 100,
                inner.drift_ppm
            );
        }
    }
    // The slew's 200 ppm beside the drift's 40, and what sets the servo's second right.
    assert!(lowest > -185.0, "down to {lowest} ppm");
    assert!(lowest < -150.0, "the walk took {lowest} ppm");
    assert!(highest < 65.0, "up to {highest} ppm");
    assert!((delay - 15.0).abs() < 0.1, "ended at {delay} ms");
    assert_eq!(stats.lock_ok().jumps, 0);
}

/// What moves the lateness of a lane playing by time in [`moved`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Moves {
    /// Site time gone and back, another by then.
    Back,
    /// Its mapping steps.
    Mapping,
    /// The source's sound against its stamps: nothing says so.
    Source,
}

/// What a lane did in [`moved`].
struct Moved {
    /// The cuts and pads made, and the jumps counted.
    made: u32,
    jumps: u64,
    /// The furthest the correction went from the drift, ppm.
    ppm: f64,
    /// How far the sound was from its time, ms, from 3 s after the move on: the largest
    /// either way, the way of the move above zero; and at the end, 20 s after it.
    off: f64,
    past: f64,
    end: f64,
}

/// A lane playing by time in simulated time, 20 ms its target, 40 ppm its drift, learned:
/// at 20.5 s (the source's: just after 20) what `what` says moves it by `ms`.
fn moved(what: Moves, ms: f64) -> Moved {
    let (shared, mut inner, cfg, stats) = rig(20);
    inner.rate = Some((48000, 0, Rate::new(48000, 48000, 2, 96, 0.003).unwrap()));
    inner.timed = true;
    shared.ready.store(true, Ordering::Relaxed);
    shared
        .ring
        .lock_ok()
        .extend(std::iter::repeat_n(0.1f32, 9600 * 2));
    let cfg = PushCfg::of(&cfg);
    let t0 = Instant::now();
    let mut map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let at = if what == Moves::Source { 2001 } else { 2050 };
    let mut delay = 20.0;
    let mut did = Moved {
        made: 0,
        jumps: 0,
        ppm: 0.0,
        off: 0.0,
        past: 0.0,
        end: 0.0,
    };
    // A push every 10 ms.
    for n in 0..at + 2000 {
        let now = t0 + Duration::from_millis(n * 10);
        let mono = n as i64 * 10_000_000;
        if n == at {
            match what {
                Moves::Back => follow_clock(&mut inner, None, mono),
                Moves::Mapping => map.site_ns += (ms * 1e6) as Ns,
                Moves::Source => {}
            }
            delay += ms;
        }
        follow_clock(&mut inner, Some(map), mono);
        delay += (inner.applied_ppm - 40.0) * 0.01 / 1000.0;
        inner.late_sum += (delay - 20.0) * 1e6;
        inner.late_n += 1;
        shared.fill_n.store(1, Ordering::Relaxed);
        let had = shared.ring.lock_ok().len();
        servo_second(
            &shared,
            &mut inner,
            &cfg,
            &stats,
            Measured {
                now,
                per_ms: 48.0,
                rw: 2,
                fade: 240,
                hold: 20.0,
                in_ring_ms: 20.0,
                in_block_ms: 10.0,
                dropped: 0.0,
                recovering: false,
            },
        );
        let has = shared.ring.lock_ok().len();
        if has != had {
            did.made += 1;
            delay += (has as f64 - had as f64) / 2.0 / 48.0;
        }
        if n >= at {
            did.ppm = did.ppm.max((inner.applied_ppm - 40.0).abs());
        }
        if n >= at + 300 {
            let off = (delay - 20.0) * ms.signum();
            did.off = did.off.max(off);
            did.past = did.past.max(-off);
        }
    }
    did.jumps = stats.lock_ok().jumps;
    did.end = (delay - 20.0).abs();
    did
}

/// Site time back after a while away, or moved: up to 5 ms the lane pulls in smoothly, with
/// no cut and not past its time; more is one cut, all of it, also where the move fell in the
/// middle of a second (cut by the part that second's mean showed, then by the rest).
#[test]
fn a_moved_clock_is_pulled_in_or_cut_once() {
    for what in [Moves::Back, Moves::Mapping] {
        for ms in [0.8, 2.0, 4.0, -4.0] {
            let m = moved(what, ms);
            assert_eq!((m.made, m.jumps), (0, 0), "{what:?} by {ms} ms");
            assert!(m.ppm < 450.0, "{what:?} by {ms} ms: {} ppm", m.ppm);
            assert!(m.past < 0.1, "{what:?} by {ms} ms: {} ms past", m.past);
            assert!(m.end < 1.0, "{what:?} by {ms} ms: still {} ms off", m.end);
        }
        for ms in [12.0, -12.0] {
            let m = moved(what, ms);
            assert_eq!((m.made, m.jumps), (1, 1), "{what:?} by {ms} ms");
            assert!(m.ppm < 30.0, "{what:?} by {ms} ms: {} ppm", m.ppm);
            let off = m.off.max(m.past);
            assert!(off < 0.1, "{what:?} by {ms} ms: still {off} ms off");
        }
    }
}

/// A jump of over 5 ms that nothing announced is cut at the next look, and the lane goes on
/// at the speed it had: what was cut is not pulled in as well.
#[test]
fn a_jump_is_not_pulled_in_after_its_cut() {
    for ms in [8.0, -8.0] {
        let m = moved(Moves::Source, ms);
        assert_eq!((m.made, m.jumps), (1, 1), "by {ms} ms");
        assert!(m.ppm < 30.0, "by {ms} ms: {} ppm off its speed", m.ppm);
        let off = m.off.max(m.past);
        assert!(off < 0.1, "by {ms} ms: still {off} ms off");
    }
    // (A small one is the servo's.)
    let m = moved(Moves::Source, 3.0);
    assert_eq!((m.made, m.jumps), (0, 0));
    assert!((200.0..400.0).contains(&m.ppm), "{} ppm", m.ppm);
}

/// While its target moves down gradually a lane filters, trusted or not and however
/// steady; it passes through once the target has stood still for 15 s. The move is
/// not measured as drift.
#[test]
fn a_lane_filters_while_its_target_moves() {
    let t0 = Instant::now();
    let s = |secs: u64| t0 + Duration::from_secs(secs);
    for trusted in [true, false] {
        let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
        rate.allow_through(true);
        let mut w = Watch::new();
        let mut level = 60.0;
        w.level(level);
        let mut through_at = None;
        for n in 0..60u64 {
            // 4 ms at 0.2 ms a second, the correction taking the sound along.
            let moving = n < 20;
            if moving {
                level -= 0.2;
            }
            w.level(level);
            w.slide(moving);
            let ppm = if moving { -200.0 } else { 0.0 };
            if let Some(d) = w.watch(&mut rate, true, ppm, 0.0, s(n), true, trusted)
                && (4..19).contains(&n)
            {
                assert!(d.abs() < 1.0, "second {n}: {d} ppm read as drift");
            }
            if rate.is_through() {
                through_at = Some(n);
                break;
            }
        }
        let at = through_at.expect("through once the target stood still");
        assert!((34..=40).contains(&at), "trusted {trusted}: at second {at}");
    }
}

/// Passing through, a gradual step explains the offset it makes: set right as the level's
/// own once it has come to a millisecond, no fix against the clocks, also where the
/// lane was a little off already.
#[test]
fn a_gradual_step_is_the_levels_own() {
    let t0 = Instant::now();
    for before in [0.0, 1.2] {
        let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
        rate.allow_through(true);
        rate.set_through(true);
        let mut w = Watch::new();
        w.level(60.0);
        let mut relevel: Relevel = None;
        for n in 1..=6u64 {
            let down = 0.2 * n.min(5) as f64;
            w.level(60.0 - down);
            w.slide(n < 6);
            w.hold(
                &mut rate,
                before + down,
                t0 + Duration::from_secs(n),
                &mut relevel,
            );
            if relevel.is_some() {
                break;
            }
        }
        let (off, _) = relevel.expect("asked for");
        assert!((off - 1.0).abs() < 0.01, "{off} ms");
        assert!(w.own.is_some() && w.fix.is_none() && w.fixes == 0);
        assert!(rate.is_through());
    }
}

/// A lane passing through that ran dry, its underrun raising the target from 20 to 22 ms:
/// it starts again where it should be, so the raise is no offset still to come, and the
/// step down to 21 ms after it is the level's own. (Kept, the raise hid the step: the 1 ms
/// was a fix against the clocks, made as a cut in steady sound.)
#[test]
fn a_step_down_after_an_underrun_is_the_levels_own() {
    let (shared, mut inner, _, _) = rig(20);
    let t0 = Instant::now();
    let s = |secs: u64| t0 + Duration::from_secs(secs);
    let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
    rate.allow_through(true);
    rate.set_through(true);
    inner.watch.level(20.0);
    // (A step not set right yet when it ran dry: called off.)
    inner.watch.level(19.0);
    inner.watch.level(19.0);
    inner.watch.hold(&mut rate, 1.02, s(1), &mut inner.relevel);
    assert!(inner.relevel.is_some());
    mark_ready(&shared, &mut inner, s(2), 22.0);
    assert!(inner.relevel.is_none());
    let w = &mut inner.watch;
    w.level(22.0);
    assert!(!w.changed && w.moved == 0.0);
    w.level(21.0);
    w.level(21.0);
    w.hold(&mut rate, 1.04, s(40), &mut inner.relevel);
    let (off, since) = inner
        .relevel
        .expect("asked for at once, as the level's own");
    assert!(w.own == Some(since) && w.fix.is_none() && w.fixes == 0);
    assert!(w.filter_own(&mut rate, off, since, s(45)), "not cut");
}

/// A fall of the target the lanes hold together moves in gradually too, faster the further
/// there is to go, and slows down again at its end; the lane's own large fall is at once.
#[test]
fn a_target_far_behind_moves_faster() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut r = Ramp::default();
    r.fastest = 800.0;
    r.others = true;
    r.step(30.0, 200.0, true, at(0));
    assert_eq!(r.step(22.0, 200.0, true, at(10)), 30.0);
    assert_eq!(r.ppm, 800.0);
    for ms in (20..=40_000u64).step_by(10) {
        let was = r.at_ms();
        let now = r.step(22.0, 200.0, true, at(ms));
        assert!(now <= was && was - now <= 0.008 + 1e-9);
    }
    assert!(!r.sliding() && r.ppm == 200.0);
    r.others = false;
    assert_eq!(r.step(14.0, 200.0, true, at(40_010)), 14.0);
}

/// A lane by time passing through, its target coming down 40 ms at 1 ms every 1.25 s: it
/// filters from the start of the way, follows at a steady 800 ppm, and nothing is cut.
#[test]
fn a_fast_way_down_is_filtered_without_a_cut() {
    let (shared, mut inner, cfg, stats) = rig(60);
    let mut rate = Rate::new(48000, 48000, 2, 96, 0.003).unwrap();
    rate.allow_through(true);
    rate.set_through(true);
    inner.rate = Some((48000, 0, rate));
    inner.timed = true;
    inner.watch.timed = true;
    inner.ramp.fastest = 800.0;
    shared.ready.store(true, Ordering::Relaxed);
    let cfg = PushCfg::of(&cfg);
    let t0 = Instant::now();
    let mut delay = 60.0;
    let mut worst = 0f64;
    // A push every 10 ms; from 10.5 s on the target comes down.
    for n in 0..12_000u64 {
        let now = t0 + Duration::from_millis(n * 10);
        let steps = if n < 1050 {
            0
        } else {
            ((n - 1050) / 125 + 1).min(40)
        };
        let target = inner
            .ramp
            .step(60.0 - steps as f64, cfg.slew_ppm, true, now);
        delay += inner.applied_ppm * 0.01 / 1000.0;
        worst = worst.max((delay - target).abs());
        inner.late_sum += (delay - target) * 1e6;
        inner.late_n += 1;
        shared.fill_n.store(1, Ordering::Relaxed);
        servo_second(
            &shared,
            &mut inner,
            &cfg,
            &stats,
            Measured {
                now,
                per_ms: 48.0,
                rw: 2,
                fade: 240,
                hold: target,
                in_ring_ms: target,
                in_block_ms: 10.0,
                dropped: 0.0,
                recovering: false,
            },
        );
        if n == 5000 {
            assert!(inner.ramp.ppm > 700.0, "{} ppm", inner.ramp.ppm);
        }
    }
    let st = stats.lock_ok();
    assert_eq!(st.through_ended, "level");
    assert!(worst < 3.0, "{worst} ms off on the way");
    assert!((delay - 20.0).abs() < 0.3, "ended at {delay} ms");
    assert_eq!((st.jumps, st.dropped_ms), (0, 0.0));
}
