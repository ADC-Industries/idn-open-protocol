//! The soundcheck's section loop: turns sample-exact, another speed with the pitch kept,
//! the tracks in time with each other, the place in the recording, a release; and the
//! files as they are with no section.

use super::*;

const RATE: u32 = 48_000;
const BLOCK: usize = 256;

/// A recording of mono float tracks (`01.wav`, `02.wav`…: desk inputs 1, 2…).
fn recording(name: &str, tracks: &[Vec<f32>]) -> idn_common::testing::TempDir {
    let dir = idn_common::testing::TempDir::new(&format!("mixer-section-{name}"));
    for (k, t) in tracks.iter().enumerate() {
        let path = dir.join(format!("{:02}.wav", k + 1));
        let mut w = wav_out(&path, RATE, Format::Float32).unwrap();
        w.write(t).unwrap();
        w.sync().unwrap();
    }
    dir
}

/// A ramp, `len` frames: every sample different and exact in f32.
fn ramp(len: usize) -> Vec<f32> {
    (0..len).map(|k| k as f32 / 65_536.0).collect()
}

/// A 440 Hz sine, `len` frames.
fn sine(len: usize) -> Vec<f32> {
    (0..len)
        .map(|k| (0.5 * (std::f64::consts::TAU * 440.0 * k as f64 / f64::from(RATE)).sin()) as f32)
        .collect()
}

/// Upward zero crossings in `x`.
fn crossings(x: &[f32]) -> usize {
    x.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count()
}

/// `f`'s answer, waited for.
fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "not in time");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The places of the blocks read ahead.
fn queued(sc: &Soundcheck) -> Vec<u64> {
    sc.st.0.lock_ok().queue.iter().map(|(a, _)| *a).collect()
}

/// Waits for the reader to have taken a section asked for while paused: what it read
/// ahead starts at the section's start.
fn wait_taken(sc: &Soundcheck, from: u64) {
    wait_for(|| (queued(sc).first() == Some(&from)).then_some(()));
}

/// The blocks read ahead kept when the section loop changes while playing.
fn kept() -> usize {
    ((KEEP_SECS * f64::from(RATE)) as usize)
        .div_ceil(BLOCK)
        .max(2)
}

/// The next block played, waited for.
fn next_block(sc: &Soundcheck) -> Block {
    wait_for(|| sc.next())
}

/// Blocks played until `frames` frames have come, each with its place in the recording.
fn pull(sc: &Soundcheck, frames: usize) -> Vec<(u64, Block)> {
    let mut got = Vec::new();
    let mut n = 0;
    while n < frames {
        let b = next_block(sc);
        n += b.first().map_or(BLOCK, |(_, v)| v.len());
        got.push((sc.st.0.lock_ok().played, b));
    }
    got
}

/// Track `k` of `blocks`, end to end.
fn lane(blocks: &[(u64, Block)], k: usize) -> Vec<f32> {
    blocks
        .iter()
        .flat_map(|(_, b)| b[k].1.iter().copied())
        .collect()
}

/// The output frames the section turned at: where the place goes back, found in the
/// block before from its place and the speed.
fn turns(blocks: &[(u64, Block)], to: u64, speed: f64) -> Vec<usize> {
    let mut out = Vec::new();
    let mut start = 0;
    for w in blocks.windows(2) {
        let (p, len) = (w[0].0, w[0].1[0].1.len());
        if w[1].0 < p {
            let k = ((to - p) as f64 / speed).ceil() as usize;
            out.push(start + k.min(len));
        }
        start += len;
    }
    out
}

#[test]
fn a_section_at_one_speed_is_the_recording_exactly() {
    let x = ramp(2 * RATE as usize);
    let dir = recording("ramp", std::slice::from_ref(&x));
    let sc = Soundcheck::open(&dir, BLOCK, 4, RATE).unwrap();
    let (from, to) = (24_000u64, 48_000u64);
    sc.transport(Transport::Section(Section {
        from,
        to,
        speed: 1.0,
    }));
    wait_taken(&sc, from);
    sc.transport(Transport::Play);
    let len = (to - from) as usize;
    let fade = (FADE_SECS * f64::from(RATE)) as usize;
    let y = lane(&pull(&sc, 3 * len + 1000), 0);
    for (i, &v) in y.iter().enumerate() {
        let k = i % len;
        let want = x[from as usize + k];
        if i >= len && k < fade {
            // The turn's crossfade: from what follows the section's end to its start.
            let other = x[to as usize + k];
            assert!(
                v >= want.min(other) - 1e-6 && v <= want.max(other) + 1e-6,
                "frame {i}: {v} not between {want} and {other}"
            );
        } else {
            assert_eq!(v, want, "frame {i}");
        }
    }
    // A locate in the section keeps it; out of it, lets it go.
    sc.transport(Transport::Locate(0.75));
    assert!(!sc.status()["section"].is_null());
    sc.transport(Transport::Locate(0.1));
    assert!(sc.status()["section"].is_null());
}

#[test]
fn a_section_at_another_speed_keeps_its_length_and_pitch() {
    let x = sine(3 * RATE as usize);
    let dir = recording("sine", std::slice::from_ref(&x));
    let (from, to) = (24_000u64, 72_000u64);
    for speed in [0.5, 1.25] {
        let sc = Soundcheck::open(&dir, BLOCK, 4, RATE).unwrap();
        sc.transport(Transport::Section(Section { from, to, speed }));
        wait_taken(&sc, from);
        sc.transport(Transport::Play);
        let pass = (to - from) as f64 / speed;
        let blocks = pull(&sc, (2.3 * pass) as usize);
        let t = turns(&blocks, to, speed);
        assert!(t.len() >= 2, "{speed}×: turns at {t:?}");
        for (len, which) in [(t[0], "first"), (t[1] - t[0], "second")] {
            assert!(
                (len as f64 - pass).abs() <= sc.hop as f64 + 2.0,
                "{speed}×: the {which} pass {len} frames, {pass} expected"
            );
        }
        let y = lane(&blocks, 0);
        let skip = RATE as usize / 20;
        for (a, b) in [(0, t[0]), (t[0], t[1])] {
            let mid = &y[a + skip..b - skip];
            let freq = crossings(mid) as f64 * f64::from(RATE) / mid.len() as f64;
            assert!((freq - 440.0).abs() < 4.4, "{speed}×: {freq} Hz");
        }
    }
}

#[test]
fn tracks_stay_in_time_through_the_loop() {
    let x = sine(2 * RATE as usize);
    let dir = recording("pair", &[x.clone(), x]);
    let sc = Soundcheck::open(&dir, BLOCK, 4, RATE).unwrap();
    assert_eq!(sc.inputs, [0, 1]);
    let (from, to) = (12_000u64, 36_000u64);
    sc.transport(Transport::Section(Section {
        from,
        to,
        speed: 0.8,
    }));
    wait_taken(&sc, from);
    sc.transport(Transport::Play);
    let blocks = pull(&sc, 2 * 30_000 + 5000);
    assert!(turns(&blocks, to, 0.8).len() >= 2, "looped");
    for (at, b) in &blocks {
        assert_eq!((b[0].0, b[1].0), (0, 1));
        assert!(b[0].1 == b[1].1, "the tracks parted at {at}");
    }
    assert!(lane(&blocks, 0).iter().any(|v| v.abs() > 0.3), "no sound");
}

#[test]
fn the_place_runs_in_the_recording_at_the_speed() {
    let x = sine(3 * RATE as usize);
    let dir = recording("place", std::slice::from_ref(&x));
    let sc = Soundcheck::open(&dir, BLOCK, 4, RATE).unwrap();
    assert!(sc.status()["section"].is_null());
    let (from, to) = (48_000u64, 96_000u64);
    sc.transport(Transport::Section(Section {
        from,
        to,
        speed: 0.75,
    }));
    assert_eq!(
        sc.status()["section"],
        json!({"from": 1.0, "to": 2.0, "speed": 0.75})
    );
    wait_taken(&sc, from);
    sc.transport(Transport::Play);
    // Each block on from the last by its length × the speed, but at a turn; always in the
    // section.
    let mut last: Option<f64> = None;
    let mut turned = 0;
    for _ in 0..3 * 64_000 / BLOCK {
        let b = next_block(&sc);
        let p = sc.status()["position"].as_f64().unwrap();
        assert!((1.0..=2.0).contains(&p), "{p}");
        if let Some(q) = last {
            if p < q {
                turned += 1;
            } else {
                let step = (p - q) * f64::from(RATE);
                assert!(
                    (step - 0.75 * BLOCK as f64).abs() <= 1.0,
                    "a step of {step}"
                );
            }
        }
        last = Some(p);
        sc.done(b);
    }
    assert!(turned >= 2, "turned {turned} times");

    // The speed changed while it plays: a few blocks kept, then the new speed.
    sc.transport(Transport::Section(Section {
        from,
        to,
        speed: 1.25,
    }));
    assert_eq!(sc.status()["section"]["speed"], 1.25);
    let keep = kept();
    let at = wait_for(|| {
        let v = queued(&sc);
        let fresh = v.windows(2).skip(keep + 1).any(|w| w[1] == w[0] + 320);
        (v.len() >= keep + 16 && fresh).then_some(v)
    });
    for (i, w) in at.windows(2).enumerate() {
        if w[1] < w[0] {
            continue;
        }
        let step = w[1] - w[0];
        // (Fewer were kept if the reader had fewer ready: never more.)
        assert!(
            step == 320 || (i < keep && step == 192),
            "step {i} of {at:?}"
        );
    }
}

#[test]
fn a_release_plays_on_past_the_end_exactly() {
    let x = ramp(3 * RATE as usize);
    let dir = recording("release", std::slice::from_ref(&x));
    let sc = Soundcheck::open(&dir, BLOCK, 4, RATE).unwrap();
    let (from, to) = (24_000u64, 48_000u64);
    sc.transport(Transport::Section(Section {
        from,
        to,
        speed: 0.8,
    }));
    wait_taken(&sc, from);
    sc.transport(Transport::Play);
    // A pass and a half, then let go.
    drop(pull(&sc, 45_000));
    sc.transport(Transport::Release);
    assert!(sc.status()["section"].is_null());
    // Taken: the blocks kept, then the files as they are, a block on each time.
    let keep = kept();
    wait_for(|| {
        let v = queued(&sc);
        (v.len() >= keep + 4
            && v.windows(2)
                .skip(keep + 1)
                .any(|w| w[1] == w[0] + BLOCK as u64))
        .then_some(())
    });
    let blocks = pull(&sc, 2 * (to - from) as usize);
    let exact = |(at, b): &(u64, Block)| {
        let at = *at as usize;
        b[0].1[..] == x[at..at + BLOCK]
    };
    let first = blocks.iter().position(exact).expect("the recording again");
    assert!(first <= keep + 1, "exact from block {first} on");
    assert!(blocks[first..].iter().all(exact), "exact from there");
    for w in blocks[first..].windows(2) {
        assert_eq!(w[1].0, w[0].0 + BLOCK as u64);
    }
    let end = blocks.last().map_or(0, |(at, _)| *at);
    assert!(end > to, "played on past the section's end: {end}");
}

#[test]
fn with_no_section_the_files_play_as_they_are() {
    let x = ramp(RATE as usize);
    let dir = recording("plain", std::slice::from_ref(&x));
    let sc = Soundcheck::open(&dir, BLOCK, 4, RATE).unwrap();
    sc.transport(Transport::Play);
    let blocks = pull(&sc, RATE as usize / 2);
    for (i, (at, _)) in blocks.iter().enumerate() {
        assert_eq!(*at, (i * BLOCK) as u64);
    }
    let y = lane(&blocks, 0);
    assert!(y[..] == x[..y.len()], "not the file's samples");
    assert!(sc.status()["section"].is_null());
    // A release with no section changes nothing.
    sc.transport(Transport::Release);
    let more = pull(&sc, 4 * BLOCK);
    let at = more[0].0 as usize;
    assert!(lane(&more, 0)[..] == x[at..at + 4 * BLOCK]);
}
