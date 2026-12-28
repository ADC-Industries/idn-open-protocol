//! The ring: fades, backlogs, added columns, and the callback never held up.

use super::*;

/// A route taken away fades out over the ring's last frames, the other channels
/// untouched.
#[test]
fn a_removed_channel_fades_out_of_the_ring() {
    let mut ring: VecDeque<f32> = std::iter::repeat_n([1.0f32, 1.0], 100).flatten().collect();
    fade_tail(&mut ring, 2, &[1], 10);
    let ch1: Vec<f32> = ring.iter().skip(1).step_by(2).copied().collect();
    assert!(ch1[..90].iter().all(|&v| v == 1.0));
    assert!(
        ch1[90..].windows(2).all(|w| w[1] < w[0]),
        "{:?}",
        &ch1[90..]
    );
    assert_eq!(ch1[99], 0.0);
    assert!(
        ring.iter().step_by(2).all(|&v| v == 1.0),
        "channel 0 untouched"
    );
}
/// The lab's pacing: the backlog trickles in at two blocks per interval
/// instead of arriving at once. The output must be as clean.
#[test]
fn a_trickling_backlog_is_clean_too() {
    let _turn = REAL_TIME.lock_ok();
    let (shared, mut inner, cfg, stats) = rig(60);
    let (block, dev_block) = (1600usize, 480usize);
    let mut t = 0usize;
    let mut out: Vec<f32> = Vec::new();
    let mut push = |inner: &mut Inner, n_blocks: usize| {
        for _ in 0..n_blocks {
            let ch: Vec<f32> = (0..block)
                .map(|i| {
                    0.25 * ((t + i) as f32 * 2.0 * std::f32::consts::PI * 997.0 / 48000.0).sin()
                })
                .collect();
            t += block;
            push_inner(
                &shared,
                inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                None,
            );
        }
    };
    let consume = |out: &mut Vec<f32>, n_blocks: usize| {
        for _ in 0..n_blocks {
            let mut buf = vec![0f32; dev_block * 2];
            shared.fill(&mut buf);
            out.extend(buf.chunks(2).map(|f| f[0]));
        }
    };
    for i in 0..60 {
        push(&mut inner, 1);
        consume(&mut out, if i % 3 == 2 { 4 } else { 3 });
        std::thread::sleep(Duration::from_millis(10));
    }
    let steady_end = out.len();
    consume(&mut out, 30);
    std::thread::sleep(Duration::from_millis(2100));
    // 90 blocks of backlog at two per 33 ms: 1.5 s of trickle.
    for i in 0..45 {
        push(&mut inner, 2);
        consume(&mut out, if i % 3 == 2 { 4 } else { 3 });
        std::thread::sleep(Duration::from_millis(33));
    }
    // Steady again until the level is back: the cut that brings it back waits for a quiet
    // moment or 5 s of the clock, which other tests running alongside stretch.
    for i in 0..240 {
        push(&mut inner, 1);
        consume(&mut out, if i % 3 == 2 { 4 } else { 3 });
        std::thread::sleep(Duration::from_millis(33));
        if i >= 60 && stats.lock_ok().fill_ms < 110.0 {
            break;
        }
    }
    let after: Vec<(usize, f32)> = edges(&out, steady_end);
    let mut events = 0;
    let mut last = 0usize;
    for (i, _) in &after {
        if *i > last + 20 {
            events += 1;
        }
        last = *i;
    }
    let st = stats.lock_ok();
    assert!(
        events <= 1,
        "{events} discontinuities after the gap: {:?} (dropped {:.0} ms, fill {:.0})",
        after.iter().take(20).collect::<Vec<_>>(),
        st.dropped_ms,
        st.fill_ms
    );
    assert!(
        st.fill_ms < 110.0,
        "fill after recovery {:.0} ms",
        st.fill_ms
    );
}

/// A 3 s gap in a stream the link survives: the backlog then arrives in a rush. The
/// output may show the gap's start and its end, and the one cut that brings the
/// buffer back to its level; nothing else (not a tick per block).
#[test]
fn a_backlog_burst_costs_one_cut() {
    let _turn = REAL_TIME.lock_ok();
    let (shared, mut inner, cfg, stats) = rig(60);
    let (block, dev_block) = (1600usize, 480usize); // 33 ms source blocks, 10 ms device
    let mut t = 0usize;
    let mut out: Vec<f32> = Vec::new();
    let mut push = |inner: &mut Inner, n_blocks: usize| {
        for _ in 0..n_blocks {
            let ch: Vec<f32> = (0..block)
                .map(|i| {
                    0.25 * ((t + i) as f32 * 2.0 * std::f32::consts::PI * 997.0 / 48000.0).sin()
                })
                .collect();
            t += block;
            push_inner(
                &shared,
                inner,
                &PushCfg::of(&cfg),
                &stats,
                48000,
                &[ch.clone(), ch],
                None,
                None,
            );
        }
    };
    let consume = |out: &mut Vec<f32>, n_blocks: usize| {
        for _ in 0..n_blocks {
            let mut buf = vec![0f32; dev_block * 2];
            shared.fill(&mut buf);
            out.extend(buf.chunks(2).map(|f| f[0]));
        }
    };
    // Steady state for 2 s: a block in, then 33 ms of device callbacks (3.33 × 10 ms).
    for i in 0..60 {
        push(&mut inner, 1);
        consume(&mut out, if i % 3 == 2 { 4 } else { 3 });
    }
    let steady_end = out.len();
    // The gap: the device keeps taking, nothing arrives, the buffer runs dry.
    consume(&mut out, 30);
    // Wait out the hold so the recovery logic is in its steady path.
    std::thread::sleep(Duration::from_millis(2100));
    // The backlog of 90 blocks arrives in 0.3 s (9 blocks per 33 ms of device time),
    // then real time again.
    for _ in 0..10 {
        push(&mut inner, 9);
        consume(&mut out, 3);
        std::thread::sleep(Duration::from_millis(30));
    }
    // Steady again until the level is back: the cut that brings it back waits for a quiet
    // moment or 5 s of the clock, which other tests running alongside stretch.
    for i in 0..240 {
        push(&mut inner, 1);
        consume(&mut out, if i % 3 == 2 { 4 } else { 3 });
        std::thread::sleep(Duration::from_millis(33));
        if i >= 60 && stats.lock_ok().fill_ms < 110.0 {
            break;
        }
    }
    // Steady state: no edge after the start of sound (silence to tone at the prime).
    let steady = edges(&out, 6000);
    assert!(
        steady.iter().all(|(i, _)| *i >= steady_end),
        "edges in steady state: {:?}",
        &steady[..5.min(steady.len())]
    );
    // Count edges after the gap started, merging those within 20 samples (one event).
    let after: Vec<(usize, f32)> = edges(&out, steady_end);
    let mut events = 0;
    let mut last = 0usize;
    for (i, _) in &after {
        if *i > last + 20 {
            events += 1;
        }
        last = *i;
    }
    let st = stats.lock_ok();
    assert!(
        st.dropped_ms > 500.0,
        "backlog dropped {:.0} ms",
        st.dropped_ms
    );
    // The gap's start and end are faded and the one cut is crossfaded: nothing
    // should exceed what the edge detector lets through.
    assert!(
        events <= 1,
        "{events} discontinuities after the gap: {:?}",
        after.iter().take(20).collect::<Vec<_>>()
    );
    assert!(
        st.fill_ms < 110.0,
        "fill after recovery {:.0} ms",
        st.fill_ms
    );
}

/// The consumer held up, not the source: a steady source by the buffer's level, its consumer
/// (a frame clock) not coming for 300 ms and then for all of it, each block said to be due
/// when it was. It gets every sample: nothing is cut, the lane doesn't run dry, and the
/// level after it is the one before.
#[test]
fn a_consumer_held_up_gets_what_it_missed() {
    let _turn = REAL_TIME.lock_ok();
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 10,
        keep_start_level: true,
        ..Default::default()
    });
    // 10 ms source blocks, a consumer of 30 frames a second.
    let (block, frame) = (480usize, 1600usize);
    let (block_ns, frame_ns) = (10_000_000i64, 33_333_333i64);
    // The frame it is held up at (past the first two seconds, when a start settles), and
    // the end.
    let (held_at, end) = (90i64, 135i64);
    let start = crate::ptp::mono_ns();
    let (mut pushed, mut k, mut t) = (0i64, 0i64, 0usize);
    let mut out: Vec<f32> = Vec::new();
    let (mut before, mut most_ms) = (None, 0.0f64);
    while k < end {
        while crate::ptp::mono_ns() >= start + pushed * block_ns {
            let ch: Vec<f32> = (0..block)
                .map(|i| {
                    0.25 * ((t + i) as f32 * 2.0 * std::f32::consts::PI * 997.0 / 48000.0).sin()
                })
                .collect();
            t += block;
            lane.push_all(48000, &[ch.clone(), ch]);
            pushed += 1;
        }
        most_ms = most_ms.max(lane.queued().as_secs_f64() * 1e3);
        let held = if k == held_at { 300_000_000 } else { 0 };
        let due = start + k * frame_ns;
        if crate::ptp::mono_ns() >= due + held {
            if k == held_at {
                before = Some((out.len(), lane.stats().underruns));
            }
            // (After the stall, the blocks passed over with the one due now.)
            let blocks = if k == held_at { 10 } else { 1 };
            for _ in 0..blocks {
                let mut buf = vec![vec![0f32; frame]; 2];
                mixer.fill_planar_at(&mut buf, start + k * frame_ns);
                out.extend(&buf[0]);
                k += 1;
            }
        }
        std::thread::sleep(Duration::from_micros(500));
    }
    let (at, underruns) = before.unwrap();
    let st = lane.stats();
    assert!(most_ms > 300.0, "it held the backlog: {most_ms:.0} ms");
    assert_eq!(st.underruns, underruns, "it ran dry");
    assert_eq!(st.dropped_ms, 0.0, "dropped");
    assert_eq!(st.device_block as usize, frame, "the consumer's block");
    // (From half a second before.)
    let broken = edges(&out, at - 24_000);
    assert!(broken.is_empty(), "{:?}", &broken[..5.min(broken.len())]);
    assert!(
        out[at - 24_000..]
            .chunks(480)
            .all(|c| c.iter().any(|v| v.abs() > 0.2)),
        "silence in the sound"
    );
    let left = lane.queued().as_secs_f64() * 1e3;
    assert!(left < 100.0, "{left:.0} ms left waiting");
}

/// A consumer gone for good: the ring holds a second for it and the usual surplus, no more,
/// and what is cut is counted.
#[test]
fn a_consumer_gone_for_good_is_kept_a_second_of_sound() {
    let (shared, mut inner, cfg, stats) = rig(60);
    let push = |inner: &mut Inner| {
        let ch = vec![0.25f32; 1600];
        push_inner(
            &shared,
            inner,
            &PushCfg::of(&cfg),
            &stats,
            48000,
            &[ch.clone(), ch],
            None,
            None,
        );
        let r = shared.ring.lock_ok();
        (r.len() / r.width()) as f64 / 48.0
    };
    for _ in 0..4 {
        push(&mut inner);
    }
    shared.fill(&mut [0f32; 480 * 2]);
    assert!(shared.ready.load(Ordering::Relaxed), "it plays");
    // Its last block: ten seconds ago.
    let gone = crate::ptp::mono_ns() - 10_000_000_000;
    shared.cb_mono.store(gone, Ordering::Relaxed);
    let mut most = 0.0f64;
    // Four seconds of sound (pushed at once: the cuts' spacing by the clock left out).
    for _ in 0..120 {
        inner.last_trim = None;
        most = most.max(push(&mut inner));
    }
    // The start level (60 ms and a source block), the second, 250 ms and a block.
    assert!((1000.0..1380.0).contains(&most), "{most:.0} ms held");
    let dropped = stats.lock_ok().dropped_ms;
    assert!(dropped > 2500.0, "{dropped:.0} ms counted");
}

/// Columns added to a ring keep what waits in it, frame for frame: the new columns silent,
/// and a ring with none yet (a routed lane before its first route) keeps its frames of
/// silence, so the lane's level doesn't drop when the route comes.
#[test]
fn a_ring_keeps_its_room_when_it_gets_columns() {
    let mut r = Ring::new(1000);
    r.add_cols(&[0, 1]);
    assert!(r.capacity() >= 1000);
    r.add_cols(&(0..16).collect::<Vec<_>>());
    assert!(r.capacity() >= 100 * 16);
}

#[test]
fn a_ring_keeps_its_frames_when_it_gets_columns() {
    let mut r = Ring::new(16);
    r.extend(std::iter::repeat_n(0.0, 10));
    r.add_cols(&[1, 3]);
    assert_eq!((r.cols.clone(), r.len() / r.width()), (vec![1, 3], 10));
    for (i, s) in r.iter_mut().enumerate() {
        *s = i as f32;
    }
    r.add_cols(&[0, 3]);
    assert_eq!(r.cols, vec![1, 3, 0]);
    assert_eq!(r.len() / r.width(), 10);
    assert_eq!(
        &r.data.range(0..6).copied().collect::<Vec<_>>(),
        &[0.0, 1.0, 0.0, 2.0, 3.0, 0.0]
    );
}

/// A route taken away and put back on a playing tone: its sound comes back with one
/// fade-in, never falling back once it has started (the fade-in started,
/// 2 ms of silence, then started again: a click). 2 ms blocks, as the desk takes them;
/// the route gone either with the sender still sending (no channel of it routed) or with
/// nothing arriving for a while.
#[test]
fn a_route_put_back_fades_in_once() {
    let _rt = REAL_TIME.lock_ok();
    for sender_stops in [false, true] {
        let (shared, mut inner, cfg, stats) = rig(10);
        let routed: [(usize, u16); 2] = [(0, 0), (1, 1)];
        let mut phase = 0usize;
        let mut tone = |n: usize, amp: f32| -> Vec<f32> {
            (0..n)
                .map(|_| {
                    phase += 1;
                    amp * (phase as f32 * 2.0 * std::f32::consts::PI / 48.0).sin()
                })
                .collect()
        };
        let mut out: Vec<f32> = Vec::new();
        // A block (with its routes) or none, then the device's 2 ms.
        type Block<'a> = Option<(Vec<f32>, Option<&'a [(usize, u16)]>)>;
        let step = |inner: &mut Inner, block: Block, out: &mut Vec<f32>| {
            if let Some((b, map)) = block {
                push_inner(
                    &shared,
                    inner,
                    &PushCfg::of(&cfg),
                    &stats,
                    48000,
                    &[b.clone(), b],
                    map,
                    None,
                );
            }
            let mut buf = [0f32; 96 * 2];
            shared.fill(&mut buf);
            out.extend(buf.iter().step_by(2));
            std::thread::sleep(Duration::from_micros(2000));
        };
        // 1 s routed.
        for _ in 0..500 {
            let b = tone(96, 0.5);
            step(&mut inner, Some((b, Some(&routed[..]))), &mut out);
        }
        // The route gone for 0.6 s.
        for _ in 0..300 {
            if sender_stops {
                step(&mut inner, None, &mut out);
            } else {
                let b = tone(96, 0.5);
                step(&mut inner, Some((b, Some(&[][..]))), &mut out);
            }
        }
        // Back: a round trip of zeros first (the sender asked again), then the tone.
        out.clear();
        for i in 0..400 {
            let b = if i < 10 { vec![0.0; 96] } else { tone(96, 0.5) };
            step(&mut inner, Some((b, Some(&routed[..]))), &mut out);
        }
        let peaks: Vec<f32> = out
            .chunks(48)
            .map(|c| c.iter().fold(0f32, |m, v| m.max(v.abs())))
            .collect();
        let start = peaks
            .iter()
            .position(|&p| p > 0.01)
            .expect("the tone came back");
        let full = peaks[start..]
            .iter()
            .position(|&p| p > 0.45)
            .map(|k| start + k)
            .expect("to its full level");
        let fell = peaks[start..full].windows(2).find(|w| w[1] < w[0] - 0.02);
        assert!(
            fell.is_none(),
            "sender_stops {sender_stops}: the fade-in fell back: {:?}",
            &peaks[start..(full + 2).min(peaks.len())]
        );
        assert!(
            peaks[full..].iter().take(100).all(|&p| p > 0.4),
            "sender_stops {sender_stops}: a gap after the fade-in: {:?}",
            &peaks[start..(full + 30).min(peaks.len())]
        );
    }
}
/// The callback never waits for the pushing side: with the ring held elsewhere it plays
/// the block it copied, and that comes off the ring's front afterwards (no block twice,
/// none lost); a cut made meanwhile is kept.
#[test]
fn a_held_ring_never_holds_the_callback_up() {
    let (shared, _inner, _cfg, _stats) = rig(10);
    let shared = Arc::new(shared);
    {
        let mut r = shared.ring.lock_ok();
        r.add_cols(&[0, 1]);
        // Frame i: (i, -i).
        r.extend((0..1000).flat_map(|i| [i as f32, -(i as f32)]));
    }
    shared.ready.store(true, Ordering::Relaxed);
    let block = |s: &Shared| {
        let mut out = vec![0f32; 64 * 2];
        let t = Instant::now();
        s.fill(&mut out);
        (out, t.elapsed())
    };
    let firsts = |out: &[f32]| (out[0], out[out.len() - 2]);
    let (out, _) = block(&shared);
    assert_eq!(firsts(&out), (0.0, 63.0));
    // Held by another thread (the pushing side mid-push), `cut` frames cut from the front
    // or `pad` frames of silence put there, counted as the pushing side does.
    let held_with = |cut: usize, pad: usize| {
        let (got, go) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let s = shared.clone();
        let t = std::thread::spawn(move || {
            let mut r = s.ring.lock_ok();
            r.drain(..cut * 2);
            r.cut += cut as u64;
            for _ in 0..pad * 2 {
                r.push_front(0.0);
            }
            r.padded += pad as u64;
            got.0.send(()).unwrap();
            let _ = go.1.recv();
        });
        got.1.recv().unwrap();
        (go.0, t)
    };
    let held = |cut: usize| held_with(cut, 0);
    let (go, t) = held(0);
    let (out, took) = block(&shared);
    assert!(took < Duration::from_millis(50), "not waited for: {took:?}");
    assert_eq!(firsts(&out), (64.0, 127.0), "the copied block");
    go.send(()).unwrap();
    t.join().unwrap();
    let (out, _) = block(&shared);
    assert_eq!(firsts(&out), (128.0, 191.0), "on from there, nothing twice");
    // Cut while held (a trim of 100 frames at the front): the copy plays, and the
    // ring's new front after it, nothing repeated.
    let (go, t) = held(100);
    let (out, took) = block(&shared);
    assert!(took < Duration::from_millis(50), "{took:?}");
    assert_eq!(firsts(&out), (192.0, 255.0));
    go.send(()).unwrap();
    t.join().unwrap();
    let (out, _) = block(&shared);
    assert_eq!(firsts(&out), (292.0, 355.0), "the cut kept");
    assert_eq!(out[1], -292.0);
    // A cut smaller than the copy played meanwhile (20 of its 64 frames): the rest of
    // what was heard comes off, nothing twice.
    let (go, t) = held(20);
    let (out, _) = block(&shared);
    assert_eq!(firsts(&out), (356.0, 419.0));
    go.send(()).unwrap();
    t.join().unwrap();
    let (out, _) = block(&shared);
    assert_eq!(firsts(&out), (420.0, 483.0), "after a small cut");
    // Silence put in front meanwhile (10 frames): what was heard comes out from behind
    // it, and the silence plays next, then the sound on.
    let (go, t) = held_with(0, 10);
    let (out, _) = block(&shared);
    assert_eq!(firsts(&out), (484.0, 547.0));
    go.send(()).unwrap();
    t.join().unwrap();
    let (out, _) = block(&shared);
    // (What played last, 547, ramps down over 1 ms into the silence and what follows it.)
    let ramp = |f: usize| 547.0 * (1.0 - (f + 1) as f32 / 48.0);
    for f in 0..10 {
        let want = [ramp(f), -ramp(f)];
        assert_eq!(&out[f * 2..f * 2 + 2], &want, "the silence");
    }
    assert_eq!(
        (out[20], out[out.len() - 2]),
        (548.0 + ramp(10), 601.0),
        "then on, nothing twice"
    );
}

/// The ring held for longer than the copy lasts: the callback still returns at once, silent
/// and counted, and once the ring is free the sound goes on where it was, nothing lost and
/// nothing twice. So too for a lane's first block, and a block larger than the copy.
#[test]
fn a_ring_held_past_the_copy_is_silence_not_a_wait() {
    let (shared, _inner, _cfg, _stats) = rig(10);
    let shared = Arc::new(shared);
    {
        let mut r = shared.ring.lock_ok();
        r.add_cols(&[0, 1]);
        // Frame i: (i + 1, -(i + 1)), never silent.
        r.extend((1..=1000).flat_map(|i| [i as f32, -(i as f32)]));
    }
    shared.ready.store(true, Ordering::Relaxed);
    let block = |frames: usize| {
        let mut out = vec![0f32; frames * 2];
        let t = Instant::now();
        shared.fill(&mut out);
        let took = t.elapsed();
        assert!(took < Duration::from_millis(50), "waited: {took:?}");
        out
    };
    let left = |from: usize, n: usize| -> Vec<f32> {
        (from..from + n)
            .flat_map(|i| [i as f32, -(i as f32)])
            .collect()
    };
    let silent = || shared.held_silent.load(Ordering::Relaxed);
    let hold = || {
        let (held, is_held) = std::sync::mpsc::channel();
        let (go, let_go) = std::sync::mpsc::channel::<()>();
        let s = shared.clone();
        let t = std::thread::spawn(move || {
            let _r = s.ring.lock_ok();
            held.send(()).unwrap();
            let _ = let_go.recv();
        });
        is_held.recv().unwrap();
        move || {
            go.send(()).unwrap();
            t.join().unwrap();
        }
    };
    // Its first block, with no copy yet.
    let free = hold();
    assert_eq!(block(64), vec![0.0; 128]);
    assert_eq!(silent(), 1);
    free();
    assert_eq!(block(64), left(1, 64), "from its first frame, as it is");
    // Two blocks from the copy, then silence: what played last ramped down first.
    let free = hold();
    assert_eq!(block(64), left(65, 64));
    assert_eq!(block(64), left(129, 64));
    assert_eq!(silent(), 1, "the copy covered them");
    let out = block(64);
    assert!((out[0] - 192.0).abs() < 5.0, "no step: {}", out[0]);
    assert!(out[48 * 2..].iter().all(|&v| v == 0.0));
    assert_eq!(block(64), vec![0.0; 128]);
    assert_eq!(silent(), 3);
    free();
    // On from the next frame, faded in, then as it is.
    let out = block(64);
    assert!(out[0].abs() < 5.0, "no step: {}", out[0]);
    assert_eq!(out[63 * 2..], left(256, 1)[..]);
    assert_eq!(block(64), left(257, 64));
    // A block larger than the copy (128 frames): what there is, faded out, then silence.
    let free = hold();
    let out = block(200);
    assert_eq!(out[..32 * 2], left(321, 32)[..]);
    assert!(out[128 * 2..].iter().all(|&v| v == 0.0));
    assert_eq!(silent(), 4);
    free();
    let out = block(64);
    assert_eq!(out[63 * 2..], left(512, 1)[..]);
    assert_eq!(block(64), left(513, 64));
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
}

/// The copy short of the block and the ring held for a moment only: the callback looks
/// again, for as long as its patience lasts, and plays the ring's sound whole (it was
/// silent for the block's end at once: a dip in a lane with sound in its ring, each time
/// a callback met the pushing side on a lane holding under two blocks). With the copy
/// covering the block it doesn't look again; with no patience left, or the ring held
/// past it, silence as before, and no longer a wait than that.
#[test]
fn a_ring_held_for_a_moment_is_looked_at_again() {
    assert_eq!(Patience::of_block(240, 48000).left_ns, 200_000);
    assert_eq!(Patience::of_block(64, 48000).left_ns, 133_333);
    let (shared, _inner, _cfg, _stats) = rig(10);
    let shared = Arc::new(shared);
    {
        let mut r = shared.ring.lock_ok();
        r.add_cols(&[0, 1]);
        // Frame i: (i + 1, -(i + 1)), never silent.
        r.extend((1..=2000).flat_map(|i| [i as f32, -(i as f32)]));
    }
    shared.ready.store(true, Ordering::Relaxed);
    let take = |frames: usize, patience: &mut Patience| {
        let mut out = vec![0f32; frames * 2];
        shared.take_into(&mut Mix::Interleaved(&mut out), patience);
        out
    };
    let left = |from: usize, n: usize| -> Vec<f32> {
        (from..from + n)
            .flat_map(|i| [i as f32, -(i as f32)])
            .collect()
    };
    let silent = || shared.held_silent.load(Ordering::Relaxed);
    // Held until `let_go` is dropped or sent to, or for `ms` if that is given.
    let hold = |ms: Option<u64>| {
        let (held, is_held) = std::sync::mpsc::channel();
        let (go, let_go) = std::sync::mpsc::channel::<()>();
        let s = shared.clone();
        let t = std::thread::spawn(move || {
            let _r = s.ring.lock_ok();
            held.send(()).unwrap();
            match ms {
                Some(ms) => std::thread::sleep(Duration::from_millis(ms)),
                None => drop(let_go.recv()),
            }
        });
        is_held.recv().unwrap();
        move || {
            drop(go);
            t.join().unwrap();
        }
    };
    const LONG: i64 = 2_000_000_000;
    let mut patience = Patience { left_ns: LONG };
    // (The first block: two blocks of 64 copied after it.)
    assert_eq!(take(64, &mut patience), left(1, 64));
    assert_eq!(patience.left_ns, LONG, "free: nothing to wait for");
    // A block of 200 with 128 copied, the ring let go 5 ms on: all of it, from the ring.
    let free = hold(Some(5));
    assert_eq!(take(200, &mut patience), left(65, 200));
    free();
    assert_eq!(silent(), 0);
    assert!(patience.left_ns > LONG / 2, "{} ns left", patience.left_ns);
    // The copy covers the next block (400 frames were copied): played from it at once.
    let free = hold(None);
    let before = patience.left_ns;
    assert_eq!(take(64, &mut patience), left(265, 64));
    assert_eq!(patience.left_ns, before, "not looked at again");
    assert_eq!(silent(), 0);
    // Short of the next, and nothing left to wait: what there is, then silence.
    let mut none = Patience { left_ns: 0 };
    let out = take(400, &mut none);
    assert_eq!(out[..64 * 2], left(329, 64)[..]);
    assert!(out[336 * 2..].iter().all(|&v| v == 0.0));
    assert_eq!(silent(), 1);
    // Held past what is left to wait: that long and no longer, then silence.
    let mut some = Patience { left_ns: 3_000_000 };
    let t = Instant::now();
    assert_eq!(take(64, &mut some), vec![0.0; 128]);
    let took = t.elapsed();
    assert!(took >= Duration::from_millis(3), "{took:?}");
    assert!(took < Duration::from_millis(500), "waited: {took:?}");
    assert_eq!((some.left_ns, silent()), (0, 2));
    free();
    // On where it was, faded in.
    let out = take(64, &mut patience);
    assert_eq!(out[63 * 2..], left(728, 1)[..]);
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
}

/// A lane dropped just after a callback played its copy (the ring was held) fades out from
/// what comes after that block, without a step (the fade began in the block already
/// heard: the sound went on from the middle of it).
#[test]
fn a_lane_dropped_after_a_held_ring_fades_whole() {
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 40,
        ..Default::default()
    });
    let mut heard = Vec::new();
    let mut fill = || {
        let mut buf = [0f32; 128 * 2];
        mixer.fill(&mut buf);
        heard.extend(buf.iter().step_by(2).copied());
        buf[127 * 2]
    };
    let mut last = 0.0;
    for _ in 0..30 {
        lane.push_all(48000, &[vec![0.5f32; 384], vec![0.5; 384]]);
        for _ in 0..3 {
            last = fill();
        }
    }
    assert!((last - 0.5).abs() < 0.01, "it plays: {last}");
    {
        let _held = lane.shared.ring.lock_ok();
        assert!((fill() - 0.5).abs() < 0.01, "from the copy");
    }
    drop(lane);
    for _ in 0..8 {
        last = fill();
    }
    assert_eq!(last, 0.0, "it ended");
    let from = heard.iter().position(|&v| v > 0.49).unwrap();
    let step = heard[from..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0f32, f32::max);
    assert!(step < 0.02, "a step of {step}");
}

/// A playing lane as [`a_lane_dropped_after_a_held_ring_fades_whole`] makes it: steady
/// sound at 0.5, what the device heard so far.
fn steady() -> (Arc<Mixer>, Lane, Vec<f32>) {
    let mixer = Mixer::new(48000, 2, "test");
    let lane = mixer.lane(&LaneConfig {
        latency_ms: 40,
        ..Default::default()
    });
    let mut heard = Vec::new();
    for _ in 0..30 {
        lane.push_all(48000, &[vec![0.5f32; 384], vec![0.5; 384]]);
        for _ in 0..3 {
            let mut buf = [0f32; 128 * 2];
            mixer.fill(&mut buf);
            heard.extend(buf.iter().step_by(2).copied());
        }
    }
    assert!((heard.last().unwrap() - 0.5).abs() < 0.01, "it plays");
    (mixer, lane, heard)
}

/// The largest step between two samples from where the sound first played.
fn largest_step(heard: &[f32]) -> f32 {
    let from = heard.iter().position(|&v| v > 0.49).unwrap();
    heard[from..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0f32, f32::max)
}

/// Silence put in front of a playing lane (its latency raised, a clock's step): what
/// played last ramps down into it. (It stopped dead, then the silence, then a fade in.)
#[test]
fn sound_ramps_down_into_silence_put_in_front() {
    let (mixer, lane, mut heard) = steady();
    {
        let mut ring = lane.shared.ring.lock_ok();
        let w = ring.width();
        for _ in 0..960 * w {
            ring.push_front(0.0);
        }
        ring.padded += 960;
    }
    let mut buf = [0f32; 128 * 2];
    mixer.fill(&mut buf);
    heard.extend(buf.iter().step_by(2).copied());
    assert_eq!(buf[127 * 2], 0.0, "the silence plays");
    let step = largest_step(&heard);
    assert!(step < 0.02, "a step of {step}");
}

/// A lane dropped while playing with nothing left in its ring (a busy machine) ramps
/// down in the next block, then is let go. (Taken away at once, it stopped dead.)
#[test]
fn a_lane_dropped_with_nothing_left_ramps_down() {
    let (mixer, lane, mut heard) = steady();
    lane.shared.ring.lock_ok().clear();
    drop(lane);
    for _ in 0..3 {
        let mut buf = [0f32; 128 * 2];
        mixer.fill(&mut buf);
        heard.extend(buf.iter().step_by(2).copied());
    }
    assert_eq!(*heard.last().unwrap(), 0.0, "it ended");
    let step = largest_step(&heard);
    assert!(step < 0.02, "a step of {step}");
    assert!(mixer.lanes.lock_ok().is_empty(), "let go");
}
