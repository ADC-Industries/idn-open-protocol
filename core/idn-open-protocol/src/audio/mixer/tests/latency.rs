//! Latency: adapting lanes, latency changes, and a lane's latency as heard.

use super::*;

/// Adapting (R.30): 2 ms blocks into a 128-frame device, starting at 20 ms. First a
/// rough path (up to 8 ms late): the target rises past it; then a calm one (up to 0.3 ms):
/// it comes back down, to a few ms; no underruns once grown. Real time, as above.
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn an_adapting_lane_follows_its_path_both_ways() {
    // (A lane playing in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    let (shared, mut inner, mut cfg, stats) = rig(20);
    cfg.adaptive = true;
    inner.auto_ms = 20.0;
    let start = Instant::now();
    let (mut next_push, mut next_pull) = (start, start);
    let (mut pushed, mut t) = (0u64, 0usize);
    let (mut rough_target, mut rough_underruns) = (0u32, 0u64);
    let mut calm_from = None;
    // (n × 7919) mod: repeatable lateness, never early.
    let late = |n: u64, max_100us: u64| Duration::from_micros((n * 7919 % (max_100us + 1)) * 100);
    while start.elapsed() < Duration::from_secs(12) {
        let now = Instant::now();
        let rough = start.elapsed() < Duration::from_secs(4);
        if now >= next_push + late(pushed, if rough { 80 } else { 3 }) {
            let ch: Vec<f32> = (0..96)
                .map(|i| {
                    0.25 * ((t + i) as f32 * 2.0 * std::f32::consts::PI * 997.0 / 48000.0).sin()
                })
                .collect();
            t += 96;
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
            next_push += Duration::from_micros(2000);
        }
        if now >= next_pull {
            let mut buf = vec![0f32; 128 * 2];
            shared.fill(&mut buf);
            next_pull += Duration::from_micros(128 * 1_000_000 / 48_000);
        }
        if rough && start.elapsed() >= Duration::from_millis(3900) {
            rough_target = stats.lock_ok().target_ms;
            rough_underruns = shared.underruns.load(Ordering::Relaxed);
        }
        if !rough && calm_from.is_none() {
            calm_from = Some(shared.underruns.load(Ordering::Relaxed));
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let st = stats.lock_ok();
    assert!(st.adaptive);
    assert!(rough_target >= 9, "rough path: target {rough_target} ms");
    assert!(
        st.target_ms <= 4,
        "calm path: target {} ms (jitter {:.2} ms)",
        st.target_ms,
        st.jitter_ms
    );
    let calm_underruns = shared.underruns.load(Ordering::Relaxed) - calm_from.unwrap();
    assert_eq!(
        calm_underruns, 0,
        "underruns while calm (rough: {rough_underruns})"
    );
}

/// Adapting lanes of one mixer hold the largest need among them; one that stops saying
/// is forgotten.
#[test]
fn a_mixers_adapting_lanes_hold_one_target() {
    let g = SyncGroup::default();
    let t0 = Instant::now();
    let say = |id, ms, at| g.publish(id, ms, true, at).group_ms;
    assert_eq!(say(1, 3.0, t0), 3.0);
    assert_eq!(say(2, 9.0, t0), 9.0);
    assert_eq!(say(1, 3.0, t0), 9.0, "lane 1 holds lane 2's need");
    assert_eq!(say(2, 4.0, t0), 4.0, "lane 2 better: both come down");
    let later = t0 + SYNC_FORGET + Duration::from_millis(1);
    assert_eq!(say(1, 2.0, later), 2.0, "lane 2 gone: forgotten");
}

/// A lane hears what the group's other lanes need by their measured paths: not its own
/// need, not that of a lane still on its start guess, not one forgotten.
#[test]
fn a_lane_hears_what_the_measured_others_need() {
    let g = SyncGroup::default();
    let t0 = Instant::now();
    assert_eq!(g.publish(1, 30.0, false, t0).others_ms, None);
    assert_eq!(
        g.publish(2, 9.0, true, t0).others_ms,
        None,
        "lane 1 only guesses"
    );
    let said = g.publish(1, 30.0, false, t0);
    assert_eq!((said.group_ms, said.others_ms), (30.0, Some(9.0)));
    assert_eq!(g.publish(3, 12.0, true, t0).others_ms, Some(9.0));
    assert_eq!(g.publish(2, 9.0, true, t0).others_ms, Some(12.0));
    let later = t0 + SYNC_FORGET + Duration::from_millis(1);
    assert_eq!(g.publish(1, 30.0, false, later).others_ms, None);
}
/// A latency brought down while playing gets a resampler with chunks to match (it kept
/// those of its first latency, 10 ms of them at a 5 ms latency), the same stream going on
/// without a step; brought up again, the small ones stay.
#[test]
fn a_lower_latency_gets_smaller_chunks() {
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 40,
        max_correction_ppm: 1000.0,
        ..Default::default()
    });
    let mut heard = Vec::new();
    let mut run = |blocks: usize| {
        for _ in 0..blocks {
            lane.push_all(48000, &[vec![0.5f32; 480], vec![0.5; 480]]);
            let mut buf = [0f32; 480 * 2];
            mixer.fill(&mut buf);
            heard.extend(buf.iter().step_by(2).copied());
        }
        let inner = lane.inner.lock_ok();
        inner.rate.as_ref().map(|(_, _, r)| r.chunk())
    };
    assert_eq!(run(20), Some(480));
    lane.set_latency(5);
    assert_eq!(run(20), Some(48));
    lane.set_latency(40);
    assert_eq!(run(1), Some(48));
    assert_eq!(lane.stats().streams, 1, "the same stream");
    let from = heard.iter().position(|&v| v > 0.49).expect("it plays");
    let step = heard[from..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0f32, f32::max);
    assert!(step < 0.02, "a step of {step}");
    assert!((heard[heard.len() - 1] - 0.5).abs() < 0.01);
}
/// A lane made to adapt has the chunks of its own least latency while its receiver holds
/// it higher: it may adapt again.
#[test]
fn a_lane_held_by_its_receiver_keeps_its_own_small_chunks() {
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 40,
        adaptive: true,
        min_ms: 2,
        ..Default::default()
    });
    lane.follow_site(Some(40));
    lane.push_all(48000, &[vec![0.5f32; 480]]);
    let inner = lane.inner.lock_ok();
    assert_eq!(inner.rate.as_ref().map(|(_, _, r)| r.chunk()), Some(48));
}
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_lower_latency_cuts_the_surplus_once() {
    // (A lane playing for seconds: one real-time test at a time.)
    let _turn = REAL_TIME.lock_ok();
    // An OBS source's low-latency box: 60 ms to 10 ms while playing.
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 60,
        max_correction_ppm: 1000.0,
        ..Default::default()
    });
    let start = Instant::now();
    let (mut next_push, mut next_pull, mut switched) = (start, start, false);
    let block = vec![0.1f32; 96];
    while start.elapsed() < Duration::from_secs(4) {
        let now = Instant::now();
        if now >= next_push {
            lane.push_all(48000, &[block.clone(), block.clone()]);
            next_push += Duration::from_millis(2);
        }
        if now >= next_pull {
            mixer.fill(&mut [0f32; 256]);
            next_pull += Duration::from_micros(128 * 1_000_000 / 48_000);
        }
        if !switched && start.elapsed() >= Duration::from_secs(1) {
            assert!(lane.stats().fill_ms > 50.0, "{:?}", lane.stats());
            lane.set_latency(10);
            switched = true;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    let st = lane.stats();
    assert!(st.fill_ms < 20.0, "still {:.1} ms", st.fill_ms);
    assert!(
        (40.0..60.0).contains(&st.dropped_ms),
        "dropped {:.1} ms",
        st.dropped_ms
    );
    assert_eq!(st.target_ms, 10);
    assert_eq!(lane.target_ms(), 10, "as its stats say");
    assert_eq!(st.underruns, 0);
}
/// A latency raised while playing (a desk's target for a source on this machine grows
/// with its blocks) plays on without a break: the buffer grows where the sound is quiet,
/// not by stopping it to refill (cut dead mid-wave 0.7 s after a route's return).
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_latency_raised_while_playing_plays_on() {
    let _turn = REAL_TIME.lock_ok();
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 5,
        max_correction_ppm: 1000.0,
        ..Default::default()
    });
    let start = Instant::now();
    let (mut block, mut pulled) = (0u64, 0u64);
    let mut heard: Vec<f32> = Vec::new();
    let mut raised = None;
    while start.elapsed() < Duration::from_secs(3) {
        let now = Instant::now();
        if now >= start + Duration::from_micros(block * 2000) {
            // A tone with a quiet moment every half second (a desk's sound has some).
            let ch: Vec<f32> = (0..96u64)
                .map(|i| {
                    let n = block * 96 + i;
                    if n % 24_000 < 1200 {
                        0.0
                    } else {
                        0.5 * (n as f32 * std::f32::consts::TAU / 48.0).sin()
                    }
                })
                .collect();
            lane.push(48000, &[ch.clone(), ch], &[(0, 0), (1, 1)]);
            block += 1;
        }
        if now >= start + Duration::from_micros(pulled * 2000) {
            let mut buf = [0f32; 96 * 2];
            mixer.fill(&mut buf);
            heard.extend(buf.iter().step_by(2));
            pulled += 1;
        }
        if raised.is_none() && start.elapsed() >= Duration::from_millis(1200) {
            raised = Some(heard.len());
            lane.set_latency(8);
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    // After the raise: no sample of the tone dropped to silence outside its quiet
    // moments (a run of silence where the tone was playing before and after).
    // (From 10 ms before it: the block it fell in included.)
    let from = raised.unwrap().saturating_sub(480);
    let peaks: Vec<f32> = heard[from..]
        .chunks(48)
        .map(|c| c.iter().fold(0f32, |m, v| m.max(v.abs())) / 0.5)
        .collect();
    let cuts: Vec<usize> = (1..peaks.len().saturating_sub(1))
        .filter(|&k| peaks[k - 1] > 0.9 && peaks[k] < 0.5)
        .collect();
    // Into a quiet moment the tone ends whole (its last ms near full), so a cut is told
    // by a fall that the quiet moments' 25 ms of silence don't explain: the ms after a
    // fall is silent for less than 20 ms.
    let short: Vec<usize> = cuts
        .into_iter()
        .filter(|&k| peaks[k..(k + 20).min(peaks.len())].iter().any(|&p| p > 0.5))
        .collect();
    assert!(
        short.is_empty(),
        "a break in the sound at ms {short:?} after the raise"
    );
}
/// Adapting: a lane's start guess (40 ms for Wi-Fi) is its own until measured: its sync
/// group (and the site) aren't raised by it.
#[test]
fn a_start_guess_is_not_the_groups_need() {
    let (shared, mut inner, mut cfg, stats) = rig(40);
    cfg.adaptive = true;
    inner.auto_ms = 40.0;
    let ch = vec![0.1f32; 96];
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
    let need = shared.sync.need(Instant::now()).expect("an adapting lane");
    assert!(
        need <= f64::from(cfg.min_ms).max(0.5),
        "published {need} ms (the floor: {})",
        cfg.min_ms
    );
    assert!(
        inner.group_ms >= 40.0,
        "the lane itself holds its guess: {}",
        inner.group_ms
    );
}

/// Adapting: once the rise window has arrivals, the lane publishes what it measured, not
/// its start guess, and settles there itself (no longer the guess held
/// for the 30 s before a fall is allowed, then 1 ms every 5 s).
#[test]
fn a_measured_need_not_the_guess_is_published() {
    // (A lane fed in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    let (shared, mut inner, mut cfg, stats) = rig(40);
    cfg.adaptive = true;
    inner.auto_ms = 40.0;
    let ch = vec![0.1f32; 96];
    let start = Instant::now();
    // Blocks every 2 ms on time (by a schedule: sleeps overshoot), for a little over the
    // rise window and the start's rush.
    let mut next = start;
    while start.elapsed() < Duration::from_millis(3500) {
        push_inner(
            &shared,
            &mut inner,
            &PushCfg::of(&cfg),
            &stats,
            48000,
            &[ch.clone(), ch.clone()],
            None,
            None,
        );
        next += Duration::from_millis(2);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    let need = shared.sync.need(Instant::now()).expect("an adapting lane");
    // (Loose: a loaded test machine delays some pushes by several ms.)
    assert!(need < 30.0, "published {need} ms, the guess 40");
    assert!(
        inner.auto_ms < 30.0,
        "the lane settled to what it measured: {}",
        inner.auto_ms
    );
}
/// When a sample pushed now is heard (lip-sync): what the lane holds and the
/// device's output delay, as its callbacks say.
#[test]
fn a_lanes_latency_counts_the_devices_delay() {
    let mixer = Mixer::new(48000, 2, "test");
    assert_eq!(mixer.output_delay(), Duration::ZERO);
    let lane = mixer.lane(&LaneConfig::default());
    // 20 ms waiting in the lane.
    let block = vec![0.1f32; 960];
    lane.push_all(48000, &[block.clone(), block]);
    // (Not playing yet: the level it will start at, less the time since the block came,
    // so a moment later a little less: the time it is heard at stays put.)
    let held = lane.queued();
    let ms = Duration::from_millis;
    assert!(held >= ms(19), "{held:?}");
    assert!(lane.latency() + ms(1) >= held);
    // The device says its blocks are heard 12 ms after its callback.
    mixer.set_output_delay(ms(12));
    assert_eq!(mixer.output_delay(), ms(12));
    let l = lane.latency();
    assert!(l + ms(1) >= held + ms(12), "{l:?}");
    assert!(l < held + Duration::from_millis(20), "{l:?}");
    let before = Instant::now();
    let at = lane.heard_at();
    assert!(at >= before + Duration::from_millis(12) + held - Duration::from_millis(1));
}

/// A source pushing in real time from its first sample (a lip-sync check: 10 ms
/// blocks, a 20 ms latency, a 5 ms device block): the lane starts at the level it holds
/// and keeps it, so a sample's latency is the same from the first block on; nothing is cut
/// (before it plays or after), every sample pushed is heard. A new lane started a block
/// over its level, after cutting what it heard first, and cut ~8 ms at 2 s.
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_real_time_source_starts_at_its_level() {
    // (A lane playing in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    let (shared, mut inner, cfg, stats) = rig(20);
    let (block, dev_block) = (480usize, 240usize);
    let start = Instant::now();
    let (mut next_push, mut next_pull) = (start, start);
    let mut t = 0usize;
    let (mut heard, mut first_heard) = (0usize, false);
    let (mut early, mut late) = (Vec::new(), Vec::new());
    while start.elapsed() < Duration::from_secs(4) {
        let now = Instant::now();
        if now >= next_push {
            // Never silent (a sine with an offset): the first sample heard is the first
            // pushed.
            let ch: Vec<f32> = (0..block)
                .map(|i| {
                    0.1 + 0.25
                        * ((t + i) as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48000.0).sin()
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
            next_push += Duration::from_micros(10_000);
        }
        if now >= next_pull {
            let mut buf = vec![0f32; dev_block * 2];
            shared.fill(&mut buf);
            for f in buf.chunks(2) {
                first_heard |= f[0] != 0.0;
                heard += usize::from(first_heard);
            }
            if first_heard {
                let level = {
                    let r = shared.ring.lock_ok();
                    (r.len() / r.width().max(1)) as f64 / 48.0
                };
                let s = start.elapsed();
                if s < Duration::from_millis(600) {
                    early.push(level);
                } else if s > Duration::from_secs(3) {
                    late.push(level);
                }
            }
            next_pull += Duration::from_micros(dev_block as u64 * 1_000_000 / 48_000);
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let ring = {
        let r = shared.ring.lock_ok();
        r.len() / r.width().max(1)
    };
    // (What the resampler still holds is on its way too.)
    let held = inner
        .rate
        .as_ref()
        .map_or(0, |(_, _, r)| r.pending() + r.output_delay());
    let lost = t as i64 - heard as i64 - ring as i64 - held as i64;
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
    let st = stats.lock_ok();
    assert_eq!(st.dropped_ms, 0.0, "dropped");
    assert!(lost.abs() < 48, "{lost} frames pushed never heard");
    assert!(
        (mean(&early) - mean(&late)).abs() < 1.0,
        "level {:.1} ms at the start, {:.1} ms later (hold {:.1})",
        mean(&early),
        mean(&late),
        st.hold_ms
    );
    assert!(
        (mean(&late) - st.hold_ms).abs() < 1.5,
        "{:.1} of {:.1}",
        mean(&late),
        st.hold_ms
    );
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
}
/// Beeps (quiet moments to cut in) into a device that misses one take just after the lane
/// starts: the lane runs a device block over its level, and keeps it (`heard_at` says it)
/// rather than cutting it at a quiet moment ~2 s in: a step in the lip-sync (seen in
/// real-card runs: 2 to 7 ms, 3 runs in 10).
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_device_late_at_the_start_is_kept_not_stepped() {
    // (A lane playing in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    let (shared, mut inner, cfg, stats) = rig(20);
    let (block, dev_block) = (480usize, 240usize);
    let start = Instant::now();
    let (mut next_push, mut next_pull) = (start, start);
    let mut t = 0usize;
    let (mut heard, mut first_heard, mut skipped) = (0usize, false, false);
    let (mut early, mut late) = (Vec::new(), Vec::new());
    while start.elapsed() < Duration::from_secs(4) {
        let now = Instant::now();
        if now >= next_push {
            // Never silent (a sine with an offset): the first sample heard is the first
            // pushed.
            let ch: Vec<f32> = (0..block)
                .map(|i| {
                    let n = t + i;
                    // 100 ms on, 100 ms off (never exactly silent while on).
                    if (n / 4800).is_multiple_of(2) {
                        0.1 + 0.25
                            * (n as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48000.0).sin()
                    } else {
                        0.0
                    }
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
            next_push += Duration::from_micros(10_000);
        }
        if now >= next_pull {
            let mut buf = vec![0f32; dev_block * 2];
            // The device misses one take soon after the lane starts playing.
            if first_heard && !skipped {
                skipped = true;
                next_pull += Duration::from_micros(dev_block as u64 * 1_000_000 / 48_000);
                continue;
            }
            shared.fill(&mut buf);
            for f in buf.chunks(2) {
                first_heard |= f[0] != 0.0;
                heard += usize::from(first_heard);
            }
            if first_heard {
                let level = {
                    let r = shared.ring.lock_ok();
                    (r.len() / r.width().max(1)) as f64 / 48.0
                };
                let s = start.elapsed();
                if s < Duration::from_millis(600) {
                    early.push(level);
                } else if s > Duration::from_secs(3) {
                    late.push(level);
                }
            }
            next_pull += Duration::from_micros(dev_block as u64 * 1_000_000 / 48_000);
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    let ring = {
        let r = shared.ring.lock_ok();
        r.len() / r.width().max(1)
    };
    // (What the resampler still holds is on its way too.)
    let held = inner
        .rate
        .as_ref()
        .map_or(0, |(_, _, r)| r.pending() + r.output_delay());
    let lost = t as i64 - heard as i64 - ring as i64 - held as i64;
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;
    let st = stats.lock_ok();
    assert_eq!(st.dropped_ms, 0.0, "dropped");
    assert!(lost.abs() < 48, "{lost} frames pushed never heard");
    assert!(
        (mean(&early) - mean(&late)).abs() < 1.0,
        "level {:.1} ms at the start, {:.1} ms later (hold {:.1})",
        mean(&early),
        mean(&late),
        st.hold_ms
    );
    assert!(
        (mean(&late) - st.hold_ms).abs() < 1.5 + 5.0,
        "{:.1} of {:.1}",
        mean(&late),
        st.hold_ms
    );
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
}

/// A lane whose blocks arrive on time, its consumer's callbacks 128 frames each, one in a
/// hundred of them `late_ms` late (those after it at once until caught up), simulated for
/// 25 s from 20 ms: the target it comes to.
fn walks_down_to(late_ms: f64, measured: bool) -> f64 {
    let (shared, mut inner, mut cfg, stats) = rig(20);
    cfg.adaptive = true;
    inner.auto_ms = 20.0;
    inner.measured = measured;
    let cfg = PushCfg::of(&cfg);
    let (t0, m0) = (Instant::now(), 1_000_000_000_000i64);
    let block_ns = 128 * 1_000_000_000i64 / 48_000;
    let (mut pulls, mut free_at) = (0i64, 0i64);
    for push in 0..12_500i64 {
        let at = push * 2_000_000;
        while pulls * block_ns <= at {
            let late = if pulls % 100 == 50 {
                late_ms * 1e6
            } else {
                0.0
            };
            free_at = free_at.max(pulls * block_ns + late as i64);
            shared.card.note(m0 + free_at, 128, 48_000);
            pulls += 1;
        }
        adapt_target(
            &shared,
            &mut inner,
            &cfg,
            &stats,
            Arrival {
                now: t0 + Duration::from_nanos(at as u64),
                mono: m0 + at,
                paused: false,
                steady: true,
                underruns: 0,
                in_block_ms: 2.0,
                age_ms: None,
            },
        );
    }
    let seen = stats.lock_ok().card_late_ms;
    assert!((seen - late_ms).abs() < 0.1, "callbacks {seen} ms late");
    inner.auto_ms
}

/// The target stops where the arrivals' need and the callbacks' lateness are both covered,
/// walking down or settling the first time (it went by the arrivals alone, down to where
/// the lane ran dry); with callbacks on time it comes down as far as before, and
/// late ones raise nothing.
#[test]
fn a_target_stops_above_the_cards_late_callbacks() {
    for measured in [true, false] {
        let on_time = walks_down_to(0.0, measured);
        assert!((2.0..=3.0).contains(&on_time), "{on_time} ms");
        let late = walks_down_to(6.0, measured);
        assert!(
            (7.6..=8.8).contains(&late),
            "measured {measured}: {late} ms"
        );
        assert_eq!(walks_down_to(60.0, measured), 20.0, "never raised");
    }
}

/// An adapting lane fed 2 ms blocks in simulated time, its consumer's callbacks on time.
struct Fed {
    shared: Shared,
    inner: Inner,
    cfg: PushCfg,
    stats: Mutex<LaneStats>,
    t0: Instant,
    /// The time of the last block, ns, and the underruns so far.
    at: u64,
    underruns: u64,
}

impl Fed {
    /// Already measured, holding `auto_ms`.
    fn new(auto_ms: f64) -> Fed {
        let (shared, mut inner, mut cfg, stats) = rig(20);
        cfg.adaptive = true;
        inner.auto_ms = auto_ms;
        inner.measured = true;
        Fed {
            shared,
            inner,
            cfg: PushCfg::of(&cfg),
            stats,
            t0: Instant::now(),
            at: 0,
            underruns: 0,
        }
    }

    fn now(&self) -> Instant {
        self.t0 + Duration::from_nanos(self.at)
    }

    fn block(&mut self) {
        let a = Arrival {
            now: self.now(),
            mono: 1_000_000_000_000 + self.at as i64,
            paused: false,
            steady: true,
            underruns: self.underruns,
            in_block_ms: 2.0,
            age_ms: None,
        };
        adapt_target(&self.shared, &mut self.inner, &self.cfg, &self.stats, a);
        self.inner.underruns_seen = self.underruns;
    }

    /// Blocks on time for `ms`.
    fn run(&mut self, ms: u64) {
        for _ in 0..ms / 2 {
            self.at += 2_000_000;
            self.block();
        }
    }

    /// The lane has run dry when the next block comes, `late_ms` late (the blocks after it
    /// at once until caught up): what the target was raised by.
    fn dry(&mut self, late_ms: u64) -> f64 {
        let was = self.inner.group_ms.max(self.inner.auto_ms);
        self.underruns += 1;
        self.at += (2 + late_ms) * 1_000_000;
        self.block();
        let raised = self.inner.auto_ms - was;
        for _ in 0..late_ms / 2 {
            self.block();
        }
        raised
    }
}

/// A lane that ran dry holds what it was raised to for the whole time it is remembered (it
/// went back to half a millisecond over where it had run dry); dry again after a calm time,
/// the raise and the time are doubled, up to four times; dry again at once, one step more;
/// long after, a first step again.
#[test]
fn a_target_that_ran_dry_is_held_above_it() {
    let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
    let mut l = Fed::new(20.0);
    l.run(1500);
    assert!(near(l.dry(0), 2.0));
    l.run(3000); // of the 4 s it is held in tests
    assert!(near(l.inner.auto_ms, 22.0), "{} ms", l.inner.auto_ms);
    let more = l.dry(0);
    assert!(near(more, 4.0), "the second time: {more} ms");
    l.run(600);
    assert!(near(l.dry(0), 2.0), "the same trouble: a step");
    l.run(7500); // of 8 s
    assert!(near(l.inner.auto_ms, 28.0), "{} ms", l.inner.auto_ms);
    l.run(1500);
    assert!(l.inner.auto_ms < 28.0, "never came down");
    // Down once more, and dry once more.
    let more = l.dry(0);
    assert!(near(more, 8.0), "the third time: {more} ms");
    let held = l.inner.auto_ms;
    l.run(15_500); // of 16 s
    assert!(near(l.inner.auto_ms, held), "{} ms", l.inner.auto_ms);
    // (And the level it ran dry at twice is too low for 48 s from then.)
    l.run(45_000);
    let low = l.inner.auto_ms;
    assert!(low < 4.0, "down to its need again: {low} ms");
    let more = l.dry(0);
    assert!(near(more, (low / 2.0).clamp(0.5, 2.0)), "anew: {more} ms");
}

/// A lane whose group holds more than it needs itself, and that ran dry there: raised from
/// what it played at (raised from its own need, the group's target stayed as it was and the
/// lane ran dry again).
#[test]
fn an_underrun_raises_the_groups_target() {
    let mut l = Fed::new(12.0);
    l.shared.sync.publish(77, 20.0, true, l.t0);
    l.run(1000);
    assert_eq!(l.inner.group_ms, 20.0);
    l.dry(0);
    assert!((l.inner.auto_ms - 22.0).abs() < 1e-6);
    assert!((l.inner.group_ms - 22.0).abs() < 1e-6);
}

impl Fed {
    /// A new lane on a start guess of 60 ms, its path not measured yet, beside a lane
    /// that has measured its own and holds 16.
    fn new_beside_16() -> Fed {
        let mut l = Fed::new(60.0);
        l.inner.measured = false;
        l.other_says_16();
        l
    }

    /// The group's other lane, heard again (a lane is forgotten after 5 s).
    fn other_says_16(&self) {
        self.shared.sync.publish(77, 16.0, true, self.now());
    }

    /// The largest the group needed over `ms` more of blocks on time.
    fn most_needed_in(&mut self, ms: u64) -> f64 {
        let mut most: f64 = 0.0;
        for _ in 0..ms / 2 {
            self.run(2);
            self.other_says_16();
            most = most.max(self.shared.sync.need(self.now()).unwrap_or(0.0));
        }
        most
    }
}

/// A new lane beside lanes that have measured their paths, dry once soon after its first
/// settling: a step from where the group plays, as for any lane, not back to its start
/// guess (the whole group went there with it: 48 ms of silence on every lane, at a
/// tunnel's 64). Alone, back to the guess as before.
#[test]
fn a_new_lane_that_runs_dry_does_not_raise_its_group_to_its_guess() {
    let mut l = Fed::new_beside_16();
    assert_eq!(l.most_needed_in(1500), 16.0);
    assert!(l.inner.measured && l.inner.settled_from.is_some());
    assert!(l.inner.auto_ms < 16.0, "settled: {} ms", l.inner.auto_ms);
    l.dry(0);
    assert!((l.inner.auto_ms - 18.0).abs() < 1e-6, "{}", l.inner.auto_ms);
    assert!(
        (l.inner.group_ms - 18.0).abs() < 1e-6,
        "{}",
        l.inner.group_ms
    );
    // (Alone.)
    let mut l = Fed::new(60.0);
    l.inner.measured = false;
    l.run(1500);
    assert!(l.inner.auto_ms < 16.0, "settled: {} ms", l.inner.auto_ms);
    l.dry(0);
    assert_eq!(l.inner.auto_ms, 60.0);
}

/// Dry before its arrivals have been measured at all: its step is on its guess, still its
/// own, and the group stays where its measured lanes hold it.
#[test]
fn a_new_lane_dry_before_any_measure_keeps_its_guess_to_itself() {
    let mut l = Fed::new_beside_16();
    assert_eq!(l.most_needed_in(400), 16.0);
    assert!((l.dry(0) - 2.0).abs() < 1e-6);
    assert!(!l.inner.measured);
    assert!((l.inner.group_ms - 62.0).abs() < 1e-6, "its own target");
    assert_eq!(l.most_needed_in(700), 16.0);
    // (Nor is what it has seen so far, one late block, the group's need.)
    l.late(18);
    l.other_says_16();
    assert!(!l.inner.measured);
    assert_eq!(l.shared.sync.need(l.now()), Some(16.0));
}

/// One late block in a new lane's first seconds, later than the group's lanes hold for:
/// the group is not raised for it, neither while the lane says what it has seen so far nor
/// by its first settling (that takes the latest block of its seconds alone). Late like
/// that in a second second, the rule for a rise holds as for any lane.
#[test]
fn one_late_block_of_a_new_lane_does_not_raise_its_group() {
    let mut l = Fed::new_beside_16();
    assert_eq!(l.most_needed_in(990), 16.0);
    // (18 ms late: 22.1 ms to hold, a fifth more and 0.5 ms.)
    l.late(18);
    l.other_says_16();
    assert_eq!(l.shared.sync.need(l.now()), Some(16.0));
    assert_eq!(l.most_needed_in(400), 16.0);
    assert!(l.inner.measured, "settled");
    assert_eq!(l.inner.auto_ms, 16.0);
    // (In the next second again.)
    assert_eq!(l.most_needed_in(580), 16.0);
    l.late(18);
    assert!(
        (l.inner.auto_ms - 22.1).abs() < 0.01,
        "{} ms",
        l.inner.auto_ms
    );
}

/// An underrun by a little is made good at once, what was measured with its margin; one by
/// a stall that no such latency covers is a step alone.
#[test]
fn an_underrun_raises_by_what_was_short() {
    let mut l = Fed::new(4.0);
    l.run(1500);
    l.dry(6);
    // (6 ms, a fifth more and 0.5 ms.)
    assert!(
        (l.inner.auto_ms - 7.7).abs() < 0.01,
        "{} ms",
        l.inner.auto_ms
    );
    let mut l = Fed::new(4.0);
    l.run(1500);
    l.dry(100);
    assert!(
        (l.inner.auto_ms - 6.0).abs() < 0.01,
        "{} ms",
        l.inner.auto_ms
    );
}

/// A stall teaches nothing of the path: its step, and the level is not held (a lane
/// stalled on its way down from a start guess held the guess for the longest hold). A
/// second stall is a first step again.
#[test]
fn a_stall_is_not_remembered() {
    let mut l = Fed::new(54.0);
    l.run(1500);
    l.dry(100);
    assert!((l.inner.auto_ms - 56.0).abs() < 0.01, "{}", l.inner.auto_ms);
    assert!(l.inner.kept_at.is_none() && l.inner.dry.is_none());
    // (Held 2 s after any underrun, then down: well inside the 4 s a level is kept.)
    l.run(3500);
    assert!(l.inner.auto_ms < 54.0, "{} ms", l.inner.auto_ms);
    let was = l.inner.auto_ms;
    l.dry(100);
    assert!((l.inner.auto_ms - was - 2.0).abs() < 0.01);
    assert!(l.inner.kept_at.is_none() && l.inner.dry.is_none());
}

/// A small underrun soon after a stall is a first one: counted from the last underrun
/// that was remembered, not from the stall (an old count came back with its long hold,
/// and where it ran dry was not noted).
#[test]
fn a_stall_brings_no_old_count_back() {
    let mut l = Fed::new(20.0);
    l.run(1500);
    l.dry(0);
    l.run(3000);
    l.dry(0);
    assert_eq!(l.inner.underran_n, 1);
    // Long after: all of it forgotten, but the count is only looked at again when it
    // runs dry.
    l.run(60_000);
    l.dry(100);
    assert_eq!(l.inner.underran_n, 1);
    l.run(1500);
    let at = l.inner.auto_ms;
    let more = l.dry(0);
    assert!(
        (more - (at / 2.0).clamp(0.5, 2.0)).abs() < 1e-6,
        "{more} ms"
    );
    assert_eq!(l.inner.underran_n, 0);
    assert_eq!(l.inner.dry.map(|d| (d.0, d.2)), Some((at, 0)));
}

/// Dry before the arrivals have been measured at all (a start's first seconds): a step,
/// and nothing remembered, whatever caused it.
#[test]
fn an_underrun_before_any_measure_is_not_remembered() {
    let mut l = Fed::new(54.0);
    l.run(400);
    assert!((l.dry(0) - 2.0).abs() < 1e-6);
    assert!(l.inner.kept_at.is_none() && l.inner.dry.is_none());
    assert_eq!(l.inner.raised_ms, 0.0);
}

/// A spike too large to be made good at once is a stall the first time; again after a
/// calm time it is the path's: made good in full and held. (A stall each time, a lane
/// with a block 12 ms late once a minute ran dry every minute for good.)
#[test]
fn a_spike_that_comes_again_is_the_paths() {
    let mut l = Fed::new(4.0);
    l.run(1500);
    assert!((l.dry(12) - 2.0).abs() < 1e-6);
    assert!(l.inner.kept_at.is_none());
    l.run(3000);
    l.dry(12);
    // (12 ms, a fifth more and 0.5 ms.)
    assert!(l.inner.auto_ms >= 14.9 - 0.01, "{} ms", l.inner.auto_ms);
    assert!(l.inner.kept_at.is_some());
    // A real stall is one however often it comes.
    let mut l = Fed::new(4.0);
    l.run(1500);
    l.dry(100);
    l.run(3000);
    l.dry(100);
    assert!(l.inner.kept_at.is_none() && l.inner.auto_ms < 9.0);
}

/// Dry again at once, a step higher: that level is too low as well, and the one it comes
/// down to is above it.
#[test]
fn the_highest_level_it_ran_dry_at_is_kept() {
    let mut l = Fed::new(20.0);
    l.run(1500);
    l.dry(0);
    l.run(600);
    l.dry(0);
    assert_eq!(l.inner.dry.map(|d| d.0), Some(22.0));
    // A lane playing at its group's target, far above its own: not its path's level.
    let mut l = Fed::new(4.0);
    l.shared.sync.publish(77, 40.0, true, l.t0);
    l.run(1500);
    l.dry(0);
    assert!(l.inner.dry.is_none());
}

/// Where it ran dry is too low for long after the hold is over: it comes down to 1 ms
/// above, not to its measured need, until that is forgotten too. Dry there again, twice
/// as long.
#[test]
fn where_it_ran_dry_is_kept_as_too_low() {
    let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
    let mut l = Fed::new(20.0);
    l.run(1500);
    assert!(near(l.dry(0), 2.0));
    // (In tests: held 4 s, too low for 24 s.)
    l.run(10_000);
    assert!(near(l.inner.auto_ms, 21.0), "{} ms", l.inner.auto_ms);
    l.run(12_000);
    assert!(near(l.inner.auto_ms, 21.0), "{} ms", l.inner.auto_ms);
    l.run(8000);
    assert!(l.inner.auto_ms < 20.0, "{} ms", l.inner.auto_ms);
    // Dry at that level or near it once more, within twice the time: 48 s now.
    l.inner.auto_ms = 20.5;
    l.dry(0);
    assert_eq!(l.inner.dry.map(|d| d.2), Some(1));
    l.run(40_000);
    assert!(near(l.inner.auto_ms, 21.5), "{} ms", l.inner.auto_ms);
    l.run(12_000);
    assert!(l.inner.auto_ms < 20.0, "{} ms", l.inner.auto_ms);
}

/// A target far above the need (a stall raised it by 130 ms) comes down four times as fast
/// until 10 ms above it, then as ever; at the old speed where steps are taken at once.
#[test]
fn a_target_far_above_its_need_comes_down_faster() {
    let mut l = Fed::new(155.0);
    l.run(15_000);
    // (In tests a step is 0.3 s, a fast one 75 ms, from 3 s on.)
    assert!(
        (7.0..=12.5).contains(&l.inner.auto_ms),
        "{} ms",
        l.inner.auto_ms
    );
    let mut l = Fed::new(155.0);
    l.cfg.slew_ppm = 0.0;
    l.run(15_000);
    assert!(l.inner.auto_ms > 110.0, "{} ms", l.inner.auto_ms);
}

impl Fed {
    /// A block `late_ms` late, those after it at once until caught up.
    fn late(&mut self, late_ms: u64) {
        self.at += (2 + late_ms) * 1_000_000;
        self.block();
        for _ in 0..late_ms / 2 {
            self.block();
        }
    }
}

/// A lane at 2 ms whose path is late by 10 ms twice, a second apart, about 5 s in: raised
/// to what that needs, with `fall_after_s` set.
fn raised_by_a_late_path(fall_after_s: u32) -> Fed {
    let mut l = Fed::new(2.0);
    l.cfg.fall_after_s = fall_after_s;
    l.run(4000);
    l.late(10);
    l.run(1000);
    l.late(10);
    // (10 ms, a fifth more and 0.5 ms.)
    assert!(
        (l.inner.auto_ms - 12.5).abs() < 0.01,
        "{} ms",
        l.inner.auto_ms
    );
    l
}

/// A lane comes down no lower than what its path needed in the last `fall_after_s`
/// seconds, and comes down once that has passed. (On the last half minute alone it stepped
/// under what a block needs that comes late once every few minutes.)
#[test]
fn a_lane_holds_what_its_path_needed_for_the_time_set() {
    let mut l = raised_by_a_late_path(20);
    // (In tests the last half minute is 3 s: long gone, and 16 s of the 20 past.)
    l.run(16_000);
    assert!(
        (l.inner.auto_ms - 12.5).abs() < 0.01,
        "fell early: {} ms",
        l.inner.auto_ms
    );
    l.run(12_000);
    assert!(l.inner.auto_ms < 3.5, "still held: {} ms", l.inner.auto_ms);
    // With no such time, on the last arrivals alone, it was down long before.
    let mut l = raised_by_a_late_path(0);
    l.run(16_000);
    assert!(l.inner.auto_ms < 3.5, "{} ms", l.inner.auto_ms);
}

/// One block late by 20 ms or more over all the path needed is a stall: the lane does not
/// rise for it, and it is not held afterwards, however long `fall_after_s` is.
#[test]
fn a_stall_does_not_hold_a_lanes_latency_up() {
    let mut l = Fed::new(40.0);
    l.cfg.fall_after_s = 60;
    // Coming down to its need of 2 ms, a second of the way.
    l.run(4000);
    let was = l.inner.auto_ms;
    assert!((15.0..38.0).contains(&was), "{was} ms");
    l.late(30);
    l.run(1000);
    assert_eq!(l.inner.auto_ms, was, "neither raised nor lowered by it");
    // (Kept as the path's need, it would hold the lane there for the 60 s.)
    l.run(11_000);
    assert!(
        l.inner.auto_ms < 3.5,
        "held by the stall: {} ms",
        l.inner.auto_ms
    );
}

/// The callbacks' lateness: against the earliest around, forgotten after the window, and a
/// consumer that stopped for a while is not late.
#[test]
fn a_callbacks_lateness_is_measured() {
    let c = CardLate::default();
    assert_eq!(c.worst_ms(5_000_000_000, 30), 0.0);
    let base = 7_000_000_000i64;
    for n in 0..1000i64 {
        let late = if n == 500 { 4_000_000 } else { 0 };
        c.note(base + n * 10_000_000 + late, 480, 48_000);
    }
    let end = base + 10_000_000_000;
    assert!((c.worst_ms(end, 30) - 4.0).abs() < 1e-6);
    assert_eq!(c.worst_ms(end, 3), 0.0, "outside the window");
    // Stopped for 2 s and started again.
    c.note(end + 2_000_000_000, 480, 48_000);
    c.note(end + 2_010_000_000, 480, 48_000);
    assert_eq!(c.worst_ms(end + 2_010_000_000, 3), 0.0);
}
