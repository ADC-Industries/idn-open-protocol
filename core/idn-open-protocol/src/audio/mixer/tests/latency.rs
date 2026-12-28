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

/// A device that takes 1600 frames at once (33.3 ms) holds that much whatever the target:
/// the first underrun raises the lane above it, not by a step the block swallows (eleven
/// underruns changed nothing), and where it ran dry is remembered. A lane that never runs
/// dry has the target it has at any device.
#[test]
fn an_underrun_raises_a_lane_above_the_devices_block() {
    let block_ms = 1600.0 / 48.0;
    let mut l = Fed::new(10.0);
    l.shared.block.store(1600, Ordering::Relaxed);
    l.run(1500);
    assert!(l.inner.auto_ms <= 10.0, "{} ms", l.inner.auto_ms);
    l.dry(0);
    let to = l.inner.auto_ms;
    assert!((to - block_ms - 2.0).abs() < 0.01, "raised to {to} ms");
    assert!((l.inner.group_ms - to).abs() < 1e-6);
    let dry = l.inner.dry.expect("remembered").0;
    assert!((dry - block_ms).abs() < 0.01, "dry at {dry} ms");
    l.run(3000);
    assert!((l.inner.auto_ms - to).abs() < 1e-6, "held");
    // A delay on top of what the path needs (30 ms) counts in what is held.
    let mut l = Fed::new(10.0);
    l.cfg.extra_ms = 30;
    l.shared.block.store(1600, Ordering::Relaxed);
    l.run(200);
    l.dry(0);
    assert!((l.inner.auto_ms - 12.0).abs() < 0.01);
    // Never dry: as at a device that takes a little at once.
    let (mut large, mut small) = (Fed::new(10.0), Fed::new(10.0));
    small.t0 = large.t0;
    large.shared.block.store(1600, Ordering::Relaxed);
    large.run(9000);
    small.run(9000);
    assert_eq!(large.inner.auto_ms, small.inner.auto_ms);
    assert_eq!(large.inner.group_ms, small.inner.group_ms);
}

/// By time, a source a little too old for the target its lane plays at: that target is
/// raised, in one round, not the lane's own need below it (it stayed silent for 30 rounds
/// of 200 ms while its own 10 ms grew to the group's 40).
#[test]
fn a_source_too_old_for_its_groups_target_raises_that() {
    // (The delay on top is in the level played, and no part of the lane's need.)
    for extra_ms in [0u32, 25] {
        let mut l = Fed::new(10.0);
        l.cfg.extra_ms = extra_ms;
        l.inner.group_ms = 40.0;
        let target = 40.0 + f64::from(extra_ms);
        let mut said = Vec::new();
        for n in 0..=4u64 {
            let now = l.t0 + Duration::from_millis(n * 50);
            said.push(push::raise_for_age(
                &mut l.inner,
                &l.cfg,
                now,
                0.1e6,
                target,
            ));
        }
        assert_eq!(said, [None, None, None, None, Some(0.1)]);
        assert!(
            (l.inner.auto_ms - 41.1).abs() < 1e-6,
            "raised to {} ms",
            l.inner.auto_ms
        );
        assert_eq!(l.inner.age_floor, l.inner.auto_ms, "and kept");
    }
}

/// An adapting lane by time, 256-frame blocks stamped with their first sample's time into a
/// device that takes 128 frames and is heard `delay_ns` after: the target after `ms` of
/// blocks on time, from a start guess of `latency_ms`; the delay then said again.
fn by_time_at_a_device(latency_ms: u32, delay_ns: i64, ms: u64, then_ns: &[i64]) -> Vec<f64> {
    let (shared, mut inner, mut cfg, stats) = rig(latency_ms);
    cfg.adaptive = true;
    inner.auto_ms = f64::from(latency_ms);
    inner.timed = true;
    shared.block.store(128, Ordering::Relaxed);
    let cfg = PushCfg::of(&cfg);
    let t0 = Instant::now();
    let block_ns = 256_000_000_000u64 / 48_000;
    let mut n = 0u64;
    let mut targets = Vec::new();
    for &delay in std::iter::once(&delay_ns).chain(then_ns) {
        shared.out_delay_ns.store(delay, Ordering::Relaxed);
        for _ in 0..(ms * 1_000_000).div_ceil(block_ns) {
            n += 1;
            let a = Arrival {
                now: t0 + Duration::from_nanos(n * block_ns),
                mono: 1_000_000_000_000 + (n * block_ns) as i64,
                paused: false,
                steady: true,
                underruns: 0,
                in_block_ms: 256.0 / 48.0,
                age_ms: Some(256.0 / 48.0),
            };
            adapt_target(&shared, &mut inner, &cfg, &stats, a);
        }
        targets.push(inner.auto_ms);
    }
    targets
}

/// By time the device's output delay is part of what a lane needs: with 5.33 ms of it the
/// target settles 5.33 ms higher (left out, it settled that much short and ran dry until
/// the underruns had raised it). A delay that wanders by less than a millisecond moves
/// nothing; one that grows is followed.
#[test]
fn by_time_a_target_counts_the_devices_output_delay() {
    // (A device block, 2.67 ms, the block's age, 5.33, room for a later one, 0.39, and
    // 0.5; no resampler in the rig.)
    let none = by_time_at_a_device(10, 0, 3000, &[])[0];
    assert!((none - 8.89).abs() < 0.05, "{none} ms without a delay");
    let with = by_time_at_a_device(10, 5_333_333, 3000, &[5_900_000, 4_800_000, 9_333_333]);
    assert!((with[0] - 14.22).abs() < 0.05, "{} ms", with[0]);
    assert!(
        (with[1] - with[0]).abs() < 0.01 && (with[2] - with[0]).abs() < 0.01,
        "it wandered: {with:?}"
    );
    assert!((with[3] - 18.22).abs() < 0.05, "{} ms", with[3]);
}

/// Until its path is measured a lane by time holds at least what the device's delay takes,
/// whatever its start guess.
#[test]
fn a_start_guess_by_time_covers_the_devices_output_delay() {
    let at = by_time_at_a_device(5, 20_000_000, 100, &[])[0];
    assert!((at - 28.89).abs() < 0.05, "{at} ms");
    // (No delay: the guess and the block's age, as ever.)
    let at = by_time_at_a_device(5, 0, 100, &[])[0];
    assert!((at - 10.33).abs() < 0.05, "{at} ms");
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

/// A delay moved by others keeps what the lane learnt of its card; a latency asked for
/// starts without it.
#[test]
fn a_moved_delay_keeps_the_learned_margin() {
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 20,
        ..Default::default()
    });
    let learnt = |lane: &Lane| {
        let i = lane.inner.lock_ok();
        (i.margin_ms, i.margin_floor, i.age_floor)
    };
    {
        let mut i = lane.inner.lock_ok();
        (i.margin_ms, i.margin_floor, i.age_floor) = (22.0, 21.0, 3.0);
    }
    for ms in [25, 18] {
        lane.follow_delay(ms);
        assert_eq!(lane.latency_ms(), ms);
        assert_eq!(learnt(&lane), (22.0, 21.0, 3.0));
    }
    lane.follow_latency(30);
    assert_eq!(learnt(&lane), (0.0, 0.0, 0.0));
}

/// Where the delay a lane follows is made to hold what its card needs, it takes the
/// margin's place: the sound stays where it was while the delay rises, and is at the delay
/// from then on, round after round. No longer made for it, the margin comes back as the
/// delay goes down, and no more than there was.
#[test]
fn a_delay_made_for_the_card_takes_the_margins_place() {
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 20,
        ..Default::default()
    });
    let margins = |lane: &Lane| {
        let i = lane.inner.lock_ok();
        (i.margin_ms, i.card_need.said().0)
    };
    {
        let mut i = lane.inner.lock_ok();
        (i.margin_ms, i.margin_floor) = (22.0, 21.0);
    }
    lane.cover_margin(Some(23.0));
    assert_eq!(margins(&lane), (22.0, 0.0), "the delay hasn't risen yet");
    lane.follow_delay(33);
    assert_eq!(margins(&lane), (9.0, 13.0), "heard as late as before");
    lane.follow_delay(43);
    for _ in 0..5 {
        lane.cover_margin(Some(0.0));
        assert_eq!(margins(&lane), (0.0, 22.0));
        assert_eq!(lane.latency_ms(), 43);
    }
    // Held short of it by a limit: that much is left to the margin.
    lane.cover_margin(Some(10.0));
    assert_eq!(margins(&lane), (10.0, 12.0));
    lane.cover_margin(Some(0.0));
    // Not made for it any more: nothing until it falls.
    lane.cover_margin(None);
    assert_eq!(margins(&lane), (0.0, 22.0));
    lane.follow_delay(30);
    assert_eq!(margins(&lane), (13.0, 9.0));
    lane.follow_delay(20);
    assert_eq!(margins(&lane), (22.0, 0.0));
    lane.follow_delay(15);
    assert_eq!(margins(&lane), (22.0, 0.0));
    // A margin an underrun just raised is left for a moment.
    lane.inner.lock_ok().margin_at = Some(Instant::now());
    lane.cover_margin(Some(0.0));
    assert_eq!(margins(&lane), (22.0, 0.0));
}

/// What a card needs is its block, its output delay and what the resampler holds: the same
/// at any latency held. Two underruns with sound to spare add to it, not one, nor any of a
/// block that came too late or with far more to spare.
#[test]
fn what_a_card_needs_does_not_follow_the_latency() {
    let (shared, mut inner, mut cfg, stats) = rig(40);
    let ch = vec![0f32; 800];
    assert_eq!(card_need::figures_ms(&shared, &inner), None, "no block yet");
    shared.block.store(512, Ordering::Relaxed);
    shared.out_delay_ns.store(10_000_000, Ordering::Relaxed);
    let mut figures = |latency_ms| {
        cfg.latency_ms = latency_ms;
        let cfg = PushCfg::of(&cfg);
        push_inner(&shared, &mut inner, &cfg, &stats, 48000, &[&ch], None, None);
        card_need::figures_ms(&shared, &inner).unwrap()
    };
    // (10.7 + 10 ms, up to 10 ms of the resampler's chunk and its filter.)
    let at_40 = figures(40);
    assert!((30.0..34.0).contains(&at_40), "{at_40} ms");
    for latency in [43, 60, 300, 2000] {
        assert_eq!(figures(latency), at_40, "at {latency} ms");
    }
    let cfg = PushCfg {
        latency_ms: 60,
        ..PushCfg::of(&cfg)
    };
    // An underrun `at` s in, of a block that came with `spare` ms more than the figures say.
    let start = Instant::now();
    let mut dry = |at: u64, spare: f64| {
        let a = Arrival {
            now: start + Duration::from_secs(at),
            mono: 1,
            paused: false,
            steady: true,
            underruns: inner.underruns_seen + 1,
            in_block_ms: 16.7,
            age_ms: Some(60.0 + inner.margin_ms - at_40 - spare),
        };
        card_need::learn(&shared, &mut inner, &cfg, a);
        inner.card_need.said().1
    };
    assert_eq!(dry(0, 3.0), 0.0, "once");
    assert_eq!(dry(10, -1.0), 0.0, "came too late");
    assert_eq!(dry(20, 50.0), 0.0, "far more to spare");
    assert!((dry(30, 4.0) - 5.0).abs() < 1e-6, "twice: the smaller");
    assert!(
        (dry(2000, 9.0) - 5.0).abs() < 1e-6,
        "long after: once again"
    );
}

/// Blocks of `block` frames stamped as they are sent, by site time, into a consumer that
/// takes a 60th of a second at once, 10 ms set: the underruns in 3 s, and the margin then.
fn frames_at_60(block: usize, cover_start: bool) -> (u64, f64) {
    // (A lane playing in real time: one such test at a time.)
    let _turn = REAL_TIME.lock_ok();
    let map = Mapping {
        mono_ns: 0,
        site_ns: 0,
        rate: 1.0,
    };
    let (shared, mut inner, mut cfg, stats) = rig(10);
    cfg.cover_start = cover_start;
    // (A frame taken before the lane is there, as the switcher does.)
    shared.fill(&mut [0f32; 1600]);
    let start = Instant::now();
    let t0 = crate::ptp::mono_ns() as Ns;
    let block_ns = block as u64 * 1_000_000_000 / 48_000;
    let (mut pushed, mut pulled) = (0u64, 0u64);
    while start.elapsed() < Duration::from_secs(3) {
        let at = start.elapsed().as_nanos() as u64;
        if at >= pushed * block_ns {
            let ch = vec![0.1f32; block];
            push_inner(
                &shared,
                &mut inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                Some((t0 + Ns::from(pushed * block_ns), map)),
            );
            pushed += 1;
        }
        // (Half a frame after the source.)
        if at >= 8_333_333 + pulled * 16_666_667 {
            shared.fill(&mut [0f32; 1600]);
            pulled += 1;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    (shared.underruns.load(Ordering::Relaxed), inner.margin_ms)
}

/// A lane whose consumer takes more at once than the latency set starts with what that
/// needs, and holds no more than underruns taught it before (they did, 2 ms at a time).
#[test]
#[cfg_attr(debug_assertions, ignore = "real time: cargo test --release")]
fn a_covered_start_does_not_run_dry_to_learn() {
    let (learnt, before) = frames_at_60(1024, false);
    let (covered, after) = frames_at_60(1024, true);
    assert!(learnt >= 2, "{learnt} underruns, margin {before} ms");
    // (A busy machine may hold a block up once.)
    assert!(covered <= 1, "{covered} underruns, margin {after} ms");
}

/// What a covered start holds: the consumer's block, the resampler's chunk and delay, the
/// block's least age up to its length, and half a millisecond; nothing where the latency set
/// has that already, nor once it has played.
#[test]
fn a_covered_start_counts_the_block_and_the_age() {
    let margin = |latency_ms: u32, cover_start: bool, ever_ready: bool, ages: &[f64]| {
        let (shared, mut inner, mut cfg, _stats) = rig(latency_ms);
        cfg.cover_start = cover_start;
        inner.ever_ready = ever_ready;
        shared.block.store(800, Ordering::Relaxed);
        // (Chunks of 2 ms.)
        let rate = Rate::new(48_000, 48_000, 2, 96, 0.003).unwrap();
        let held = 2.0 + rate.output_delay() as f64 / 48.0;
        inner.rate = Some((48_000, 2, rate));
        for &age in ages {
            let a = Arrival {
                now: Instant::now(),
                mono: 0,
                paused: false,
                steady: true,
                underruns: 0,
                in_block_ms: 256.0 / 48.0,
                age_ms: Some(age),
            };
            push::cover_start(&shared, &mut inner, &PushCfg::of(&cfg), a);
        }
        (inner.margin_ms, held)
    };
    let near = |(m, held): (f64, f64), over: f64| (m - held - over).abs() < 0.01;
    assert!(near(margin(10, true, false, &[0.0]), 0.5));
    // The least of the ages; one past the block's length (a backlog) as that length.
    assert!(near(margin(10, true, false, &[3.0, 1.0, 2.0]), 1.5));
    assert!(near(margin(10, true, false, &[80.0]), 0.5 + 256.0 / 48.0));
    assert_eq!(margin(60, true, false, &[0.0]).0, 0.0);
    assert_eq!(margin(10, false, false, &[0.0]).0, 0.0);
    assert_eq!(margin(10, true, true, &[0.0]).0, 0.0);
}
