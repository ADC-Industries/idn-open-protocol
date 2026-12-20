
/// A channel's output is the same whether the others are resampled with it or left
/// out (the vendored rubato walks only the active channels: vendor/README.md).
#[test]
fn a_channel_resamples_the_same_alone_or_with_others() {
    use super::Rate;
    let tone = |k: usize| -> Vec<f32> {
        (0..4800)
            .map(|i| ((i * (k + 3)) as f32 * 0.01).sin() * 0.5)
            .collect()
    };
    let run = |used: &[bool]| -> Vec<Vec<f32>> {
        let mut r = Rate::new(48_000, 48_000, 4, 48, 0.003).unwrap();
        r.set_used(used);
        r.set_relative(1.0007);
        let input: Vec<Vec<f32>> = (0..4).map(tone).collect();
        let mut out = vec![Vec::new(); 4];
        for block in 0..10 {
            let part: Vec<Vec<f32>> = input
                .iter()
                .map(|c| c[block * 480..(block + 1) * 480].to_vec())
                .collect();
            r.push(&part);
            r.pull(|planar, n| {
                for (o, p) in out.iter_mut().zip(planar) {
                    o.extend_from_slice(&p[..n]);
                }
            })
            .unwrap();
        }
        out
    };
    let all = run(&[true; 4]);
    let some = run(&[false, true, false, true]);
    assert_eq!(all[1], some[1]);
    assert_eq!(all[3], some[3]);
    assert!(some[0].iter().all(|&v| v == 0.0));
}

#[test]
fn simple_rates_down_by_spans_and_up_between() {
    use super::simple;
    // 48 → 16 kHz: each output the mean of three.
    let x: Vec<f32> = (0..9).map(|i| i as f32).collect();
    assert_eq!(simple(&x, 48_000, 16_000), [1.0, 4.0, 7.0]);
    // 24 → 48 kHz: halfway values between.
    assert_eq!(
        simple(&[0.0, 2.0, 4.0], 24_000, 48_000),
        [0.0, 1.0, 2.0, 3.0, 4.0, 4.0]
    );
    assert_eq!(simple(&[1.0, 2.0], 48_000, 48_000), [1.0, 2.0]);
    assert_eq!(simple(&[], 44_100, 48_000), Vec::<f32>::new());
}

use super::*;

#[test]
fn same_rate_passes_a_sine_through() {
    let mut r = Rate::new(48000, 48000, 1, 480, 0.002).unwrap();
    let sine: Vec<f32> = (0..48000)
        .map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48000.0).sin())
        .collect();
    r.push(std::slice::from_ref(&sine));
    let mut out = Vec::new();
    r.pull(|o, n| out.extend_from_slice(&o[0][..n])).unwrap();
    assert!(out.len() >= 48000 - 480, "{}", out.len());
    // After the filter's delay (found by trying lags), the output is the input within
    // the filter's ripple.
    let err_at = |d: usize| {
        (d + 1000..out.len().min(40000))
            .map(|i| (out[i] - sine[i - d]).abs())
            .fold(0.0f32, f32::max)
    };
    let (d, err) = (0..400usize)
        .map(|d| (d, err_at(d)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    assert!(err < 0.02, "max error {err} at lag {d}");
}

/// Only the channels in use are resampled; the others are silent, and one taken out
/// of use and back starts clean (no old sound from the filter's memory).
#[test]
fn unused_channels_are_silent_and_come_back_clean() {
    let sine = |n: usize| -> Vec<f32> {
        (0..n)
            .map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48000.0).sin())
            .collect()
    };
    let mut r = Rate::new(48000, 48000, 3, 96, 0.002).unwrap();
    let mut full = Rate::new(48000, 48000, 3, 96, 0.002).unwrap();
    r.set_used(&[true, false, true]);
    let block = vec![sine(4800), sine(4800), sine(4800)];
    r.push(&block);
    full.push(&block);
    let (mut a, mut b) = (vec![Vec::new(); 3], vec![Vec::new(); 3]);
    r.pull(|o, n| (0..3).for_each(|c| a[c].extend_from_slice(&o[c][..n])))
        .unwrap();
    full.pull(|o, n| (0..3).for_each(|c| b[c].extend_from_slice(&o[c][..n])))
        .unwrap();
    assert_eq!(a[0], b[0], "a channel in use as before");
    assert_eq!(a[2], b[2]);
    assert!(a[1].iter().all(|&v| v == 0.0), "unused: silent");
    // Channel 0 out of use: silent once flushed; back in use on silence: still silent
    // (nothing of the old sine left in the filter).
    r.set_used(&[false, false, true]);
    r.push(&block);
    r.pull(|_, _| {}).unwrap();
    r.set_used(&[true, false, true]);
    r.push(&[vec![0.0; 960], vec![0.0; 960], sine(960)]);
    let mut back = Vec::new();
    r.pull(|o, n| back.extend_from_slice(&o[0][..n])).unwrap();
    assert!(back.iter().all(|&v| v.abs() < 1e-6), "{:?}", &back[..8]);
}

/// A channel put back in use on a playing sound fades in rather than starting with
/// a step.
#[test]
fn a_channel_back_in_use_fades_in() {
    let mut r = Rate::new(48000, 48000, 2, 96, 0.002).unwrap();
    let ones = |n: usize| vec![vec![0.5f32; n], vec![0.5f32; n]];
    r.push(&ones(4800));
    r.pull(|_, _| {}).unwrap();
    r.set_used(&[true, false]);
    r.push(&ones(960));
    r.pull(|_, _| {}).unwrap();
    r.set_used(&[true, true]);
    // (Zeros first, as a route's channel before the sender has it.)
    r.push(&[vec![0.5f32; 480], vec![0.0f32; 480]]);
    r.push(&ones(4800));
    let mut out = Vec::new();
    r.pull(|o, n| out.extend_from_slice(&o[1][..n])).unwrap();
    // No jump between neighbouring samples bigger than the ramp's (0.5 / 480).
    let step = out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0f32, f32::max);
    assert!(step < 0.01, "largest step {step}");
    assert!(
        (out[out.len() - 1] - 0.5).abs() < 0.01,
        "then at full level"
    );
}

/// Passing through lines up with the filter: the samples come out the filter's delay
/// late, the switch either way is a crossfade (no step), and back to filtering the
/// output is exactly what a filter that never stopped makes.
#[test]
fn passing_through_lines_up_with_the_filter() {
    let chunk = 480;
    let sig = |n: usize| -> Vec<Vec<f32>> {
        (0..2)
            .map(|c| {
                (0..chunk)
                    .map(|i| {
                        let t = (n * chunk + i) as f32 / 48_000.0;
                        0.4 * (t * 997.0 * std::f32::consts::TAU + c as f32).sin()
                            + 0.2 * (t * 6_100.0 * std::f32::consts::TAU).sin()
                    })
                    .collect()
            })
            .collect()
    };
    let mut reference = Rate::new(48_000, 48_000, 2, chunk, 0.002).unwrap();
    let mut rate = Rate::new(48_000, 48_000, 2, chunk, 0.002).unwrap();
    rate.allow_through(true);
    let delay = rate.through.delay;
    let mut input: Vec<f32> = Vec::new();
    let mut step = 0f32;
    let mut last = None::<f32>;
    for n in 0..60 {
        if n == 20 {
            rate.set_through(true);
        }
        if n == 40 {
            rate.set_through(false);
        }
        let block = sig(n);
        input.extend_from_slice(&block[0]);
        let mut want = Vec::new();
        reference.push(&block);
        reference
            .pull(|p, k| want.extend_from_slice(&p[0][..k]))
            .unwrap();
        let mut got = Vec::new();
        rate.push(&block);
        rate.pull(|p, k| got.extend_from_slice(&p[0][..k])).unwrap();
        if n > 0 {
            assert_eq!(got.len(), chunk, "chunk {n}");
        }
        if (21..40).contains(&n) {
            let at = n * chunk - delay;
            assert_eq!(
                &got[..],
                &input[at..at + chunk],
                "passed through, chunk {n}"
            );
        } else if !(20..=40).contains(&n) {
            assert_eq!(got, want, "filtered, chunk {n}");
        }
        if n == 10 {
            // The filter's output is the input `delay` late (the signal is well inside
            // its passband).
            let at = n * chunk - delay;
            let off = want.iter().zip(&input[at..]).map(|(a, b)| (a - b).abs());
            assert!(
                off.fold(0.0, f32::max) < 0.01,
                "the filter's delay isn't {delay}"
            );
        }
        for &v in &got {
            if let Some(l) = last {
                step = step.max((v - l).abs());
            }
            last = Some(v);
        }
    }
    // The signal's own steepest step is about 0.4·2π·997/48000 + 0.2·2π·6100/48000.
    assert!(step < 0.22, "largest step {step}");
}

#[test]
fn ratio_changes_the_frame_count() {
    let mut r = Rate::new(48000, 48000, 2, 960, 0.002).unwrap();
    r.set_relative(1.001);
    r.push(&[vec![0.0; 96000], vec![0.0; 96000]]);
    let mut n = 0;
    r.pull(|_, k| n += k).unwrap();
    assert!((96000..=96200).contains(&n), "{n}");
    let mut r = Rate::new(44100, 48000, 1, 441, 0.002).unwrap();
    r.push(&[vec![0.0; 44100]]);
    let mut n = 0;
    r.pull(|_, k| n += k).unwrap();
    assert!((47900..=48100).contains(&n), "{n}");
}

#[test]
fn channel_mapping() {
    let mono = vec![vec![0.5; 4]];
    let m = map_channels(&mono, 4, 3);
    assert_eq!(m[0], m[1]);
    assert_eq!(m[2], vec![0.0; 4]);
    let stereo = vec![vec![1.0; 2], vec![2.0; 2]];
    let m = map_channels(&stereo, 2, 1);
    assert_eq!(m, vec![vec![1.0; 2]]);
    let mut out = vec![Vec::new(); 2];
    deinterleave(&[1.0, 2.0, 3.0, 4.0], 2, &mut out);
    assert_eq!(out, vec![vec![1.0, 3.0], vec![2.0, 4.0]]);
}
