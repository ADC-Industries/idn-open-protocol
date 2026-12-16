//! The time-stretcher's tests: generated sines, clicks, noise and silence, fed as the
//! player feeds it (what `wanted` asks for, a block of output at a time) and flushed.

use super::*;

const RATE: u32 = 48_000;

/// A sine of `freq` Hz and amplitude `amp`, `len` frames, starting at phase 0.
fn sine(freq: f64, amp: f64, len: usize) -> Vec<f32> {
    (0..len)
        .map(|i| (amp * (std::f64::consts::TAU * freq * i as f64 / f64::from(RATE)).sin()) as f32)
        .collect()
}

/// White noise in −`amp`..`amp` from a small LCG seeded with `seed`.
fn noise(seed: u64, amp: f32, len: usize) -> Vec<f32> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let u = (state >> 40) as f32 / (1u64 << 24) as f32;
            amp * (2.0 * u - 1.0)
        })
        .collect()
}

/// The root mean square of `x`.
fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>() / x.len() as f64).sqrt()
}

/// Upward zero crossings in `x`.
fn crossings(x: &[f32]) -> usize {
    x.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count()
}

/// The index of `x`'s largest magnitude.
fn peak(x: &[f32]) -> usize {
    x.iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map_or(0, |(i, _)| i)
}

/// `got` frames of each track's `buf` added to `out`.
fn keep(out: &mut [Vec<f32>], buf: &[Vec<f32>], got: usize) {
    for (o, b) in out.iter_mut().zip(buf) {
        o.extend_from_slice(&b[..got]);
    }
}

/// `input` (one Vec per track) through `s`, `block` output frames at a time, each time
/// given what `wanted` asks for (checked to be enough), then flushed: the whole output.
/// `hook` is called after each block with the output frames so far.
fn run_with(
    s: &mut Stretch,
    input: &[Vec<f32>],
    block: usize,
    mut hook: impl FnMut(&mut Stretch, usize),
) -> Vec<Vec<f32>> {
    let len = input[0].len();
    let mut out = vec![Vec::new(); input.len()];
    let mut buf = vec![vec![0f32; block]; input.len()];
    let mut at = 0;
    loop {
        let want = s.wanted(block).min(len - at);
        let chunk: Vec<&[f32]> = input.iter().map(|c| &c[at..at + want]).collect();
        at += want;
        let got = s.process(&chunk, &mut buf[..]);
        keep(&mut out, &buf, got);
        if at < len {
            assert_eq!(got, block, "wanted() asked for too little");
        } else if got == 0 {
            break;
        }
        hook(s, out[0].len());
    }
    loop {
        let got = s.flush(&mut buf[..]);
        if got == 0 {
            break;
        }
        keep(&mut out, &buf, got);
    }
    assert_eq!(s.flush(&mut buf[..]), 0, "a finished flush stays finished");
    out
}

/// As [`run_with`], with nothing done between blocks.
fn run(s: &mut Stretch, input: &[Vec<f32>], block: usize) -> Vec<Vec<f32>> {
    run_with(s, input, block, |_, _| {})
}

#[test]
fn sizes_follow_the_rate() {
    for (rate, hop) in [(44_100, 512), (48_000, 512), (96_000, 1024)] {
        let s = Stretch::new(3, rate);
        assert_eq!(s.channels(), 3);
        assert_eq!(s.hop(), hop, "{rate}");
        assert_eq!(s.latency(), 3 * hop, "{rate}");
        assert_eq!(s.speed(), 1.0);
        assert_eq!(s.position(), 0.0);
    }
    let mut s = Stretch::new(1, RATE);
    s.set_speed(0.1);
    assert_eq!(s.speed(), SPEED_MIN);
    s.set_speed(9.0);
    assert_eq!(s.speed(), SPEED_MAX);
}

#[test]
fn unity_speed_passes_through_bit_exact() {
    // A ramp: every sample different and exact in f32.
    let x: Vec<f32> = (0..30_000).map(|k| k as f32 / 65_536.0).collect();
    let mut s = Stretch::new(1, RATE);
    let (lat, hop) = (s.latency(), s.hop());
    let mut out = vec![Vec::new()];
    let mut buf = vec![vec![0f32; 8192]];
    let mut fed = 0;
    for chunk in x.chunks(777) {
        let got = s.process(&[chunk], &mut buf[..]);
        keep(&mut out, &buf, got);
        fed += chunk.len();
        let held = fed - out[0].len();
        if fed >= lat {
            assert!(held >= lat && held < lat + hop, "{fed} in, {held} held");
        } else {
            assert_eq!(held, fed);
        }
    }
    loop {
        let got = s.flush(&mut buf[..]);
        if got == 0 {
            break;
        }
        keep(&mut out, &buf, got);
    }
    assert_eq!(out[0].len(), x.len());
    assert!(out[0] == x, "not bit-exact");
}

#[test]
fn sine_keeps_pitch_length_and_level() {
    let len = 2 * RATE as usize;
    let x = sine(440.0, 0.5, len);
    let skip = RATE as usize / 4;
    let level = rms(&x[skip..len - skip]);
    for speed in [0.5, 0.75, 1.25, 1.5] {
        let mut s = Stretch::new(1, RATE);
        s.set_speed(speed);
        let out = run(&mut s, std::slice::from_ref(&x), 512);
        let y = &out[0];
        let expect = len as f64 / speed;
        assert!(
            (y.len() as f64 - expect).abs() <= 2.0,
            "{speed}×: {} frames, {expect} expected",
            y.len()
        );
        let mid = &y[skip..y.len() - skip];
        let freq = crossings(mid) as f64 * f64::from(RATE) / mid.len() as f64;
        assert!((freq - 440.0).abs() < 4.4, "{speed}×: {freq} Hz");
        let db = 20.0 * (rms(mid) / level).log10();
        assert!(db.abs() < 1.0, "{speed}×: {db} dB");
    }
}

#[test]
fn tracks_stay_in_time_with_each_other() {
    let len = RATE as usize;
    let x = sine(440.0, 0.5, len);
    let mut s = Stretch::new(2, RATE);
    s.set_speed(0.8);
    let out = run(&mut s, &[x.clone(), x], 512);
    assert!(out[0] == out[1], "the same input came out different");

    // A click in each track, the second 100 frames later: 125 frames apart at 0.8×.
    let mut a = vec![0f32; len];
    let mut b = vec![0f32; len];
    a[10_000] = 1.0;
    b[10_100] = 1.0;
    let mut s = Stretch::new(2, RATE);
    s.set_speed(0.8);
    let out = run(&mut s, &[a, b], 512);
    let (pa, pb) = (peak(&out[0]), peak(&out[1]));
    let gap = pb as f64 - pa as f64;
    let ms = f64::from(RATE) / 1000.0;
    assert!((gap - 125.0).abs() <= 3.0 * ms, "clicks {pa} and {pb}");
    assert!(
        (pa as f64 - 12_500.0).abs() <= 10.0 * ms,
        "the first click at {pa}"
    );
    assert!(out[0][pa].abs() > 0.3, "the click lost: {}", out[0][pa]);
}

#[test]
fn position_follows_speed() {
    let len = RATE as usize;
    let x = sine(440.0, 0.5, len);
    for speed in [0.8, 1.0, 1.3] {
        let mut s = Stretch::new(1, RATE);
        s.set_speed(speed);
        assert_eq!(s.position(), 0.0);
        let mut buf = [vec![0f32; 300]];
        let (mut at, mut written) = (0, 0usize);
        while at < len {
            let want = s.wanted(300).min(len - at);
            let got = s.process(&[&x[at..at + want]], &mut buf[..]);
            at += want;
            written += got;
            let expect = speed * written as f64;
            assert!(
                (s.position() - expect).abs() < 1e-6 * (1.0 + expect),
                "{speed}×: {} after {written} frames",
                s.position()
            );
        }
        assert!(written > len / 2, "{speed}×: only {written} frames");
    }
}

#[test]
fn reset_leaves_nothing_behind() {
    let len = RATE as usize;
    for speed in [0.7, 1.0] {
        let mut s = Stretch::new(2, RATE);
        s.set_speed(speed);
        let loud = [noise(1, 0.9, len), noise(2, 0.9, len)];
        let mut buf = vec![vec![0f32; 4096]; 2];
        let got = s.process(&loud, &mut buf[..]);
        assert!(got > 0, "{speed}×: nothing out");
        s.reset();
        assert_eq!(s.position(), 0.0);
        let quiet = vec![vec![0f32; len]; 2];
        let out = run(&mut s, &quiet, 512);
        assert!(!out[0].is_empty());
        for (c, y) in out.iter().enumerate() {
            let left = y.iter().position(|&v| v != 0.0);
            assert_eq!(left, None, "{speed}×: track {c} kept sound");
        }
    }
}

#[test]
fn silence_stays_exact_silence() {
    let len = RATE as usize;
    let mut s = Stretch::new(3, RATE);
    s.set_speed(0.7);
    let out = run(&mut s, &vec![vec![0f32; len]; 3], 480);
    let expect = len as f64 / 0.7;
    assert!(
        (out[0].len() as f64 - expect).abs() <= 2.0,
        "{}",
        out[0].len()
    );
    assert!(out.iter().flatten().all(|&v| v == 0.0));
}

#[test]
fn speed_changes_do_not_click() {
    let rate = RATE as usize;
    let x = sine(200.0, 0.5, 3 * rate);
    let mut s = Stretch::new(1, RATE);
    let mut seen = None;
    let out = run_with(&mut s, std::slice::from_ref(&x), 256, |s, n| {
        if n >= rate && n < 2 * rate && s.speed() == 1.0 {
            s.set_speed(0.8);
        }
        if n >= 2 * rate && s.speed() != 1.0 {
            s.set_speed(1.0);
        }
        if n >= 5 * rate / 2 && seen.is_none() {
            seen = Some((n, s.position()));
        }
    });
    let y = &out[0];
    // The sine's own steepest step, with room for the vocoder's small level wobble.
    let limit = 1.5 * std::f64::consts::TAU * 200.0 / f64::from(RATE) * 0.5;
    let (at, worst) = y
        .windows(2)
        .map(|w| f64::from((w[1] - w[0]).abs()))
        .enumerate()
        .fold((0, 0.0), |m, (i, d)| if d > m.1 { (i, d) } else { m });
    assert!(worst <= limit, "a step of {worst} at {at} (limit {limit})");

    // Back at 1×, the output is the input again, sample for sample.
    let (o, p) = seen.expect("ran past 2.5 s");
    assert_eq!(p.fract(), 0.0, "position {p}");
    let p = p as usize;
    assert!(
        y[o..o + 4800] == x[p..p + 4800],
        "not the input again at {o}"
    );
}
