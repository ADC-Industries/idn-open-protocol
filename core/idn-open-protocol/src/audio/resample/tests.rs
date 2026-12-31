use super::*;

#[test]
fn simple_rates_down_by_spans_and_up_between() {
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
fn deinterleaving() {
    let mut out = vec![Vec::new(); 2];
    deinterleave(&[1.0, 2.0, 3.0, 4.0], 2, &mut out);
    assert_eq!(out, vec![vec![1.0, 3.0], vec![2.0, 4.0]]);
}
