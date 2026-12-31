//! Noise suppression on channels and buses: its kinds, their delays, and switching them.

use super::*;

const KINDS: [DenoiseKind; 2] = [DenoiseKind::Speech, DenoiseKind::LowDelay];

fn noise(seed: u32, len: usize) -> Vec<f32> {
    let mut s = seed;
    (0..len)
        .map(|_| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.2
        })
        .collect()
}

/// Main L and stream L of `d` for `x` on its first channel.
fn main_and_stream(d: &mut Desk, x: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    let (mut main, mut stream) = (Vec::new(), Vec::new());
    for b in x.as_chunks::<BLOCK>().0 {
        d.process(&[b.to_vec()], &mut out);
        main.extend_from_slice(&out[0]);
        stream.extend_from_slice(&out[STREAM]);
    }
    (main, stream)
}

/// On the stream bus it makes that bus later by its kind's delay, and leaves the main mix as
/// it was to the sample, from the start and switched on while it runs.
#[test]
fn a_buss_noise_suppression_delays_that_bus_alone() {
    let x = noise(7, 200 * BLOCK);
    let mut plain_desk = Desk::new(1);
    let s = plain(&plain_desk);
    plain_desk.set(s.clone(), false);
    let (main, stream) = main_and_stream(&mut plain_desk, &x);
    assert!(peak(&stream) > 0.05);
    for kind in KINDS {
        let mut on = s.clone();
        // (At 0 the sound comes as it was, so that its place shows.)
        (on.stream.denoise, on.stream.denoise_kind) = (true, kind);
        on.stream.denoise_amount = 0.0;
        let late = denoise_latency(kind, 48_000);
        for running in [false, true] {
            let mut d = Desk::new(1);
            d.set(if running { s.clone() } else { on.clone() }, false);
            let (mut m, mut st) = main_and_stream(&mut d, &x[..100 * BLOCK]);
            d.set(on.clone(), false);
            let (m2, st2) = main_and_stream(&mut d, &x[100 * BLOCK..]);
            m.extend(m2);
            st.extend(st2);
            assert_eq!(m, main, "{kind:?}: the main mix as it was");
            let from = 150 * BLOCK;
            for k in from..x.len() {
                let (got, want) = (st[k], stream[k - late]);
                assert!((got - want).abs() < 1e-3, "{kind:?} {running}: {k}");
            }
            assert_eq!(d.denoise_latency(), 0, "no channel waits");
            assert_eq!(d.export_bus_denoise(STREAM), late);
            assert_eq!(d.export_bus_denoise(0), 0);
        }
    }
}

/// The channels wait as long as the slowest kind any of them has on, and stay in line.
#[test]
fn the_channels_wait_for_the_slowest_kind() {
    let (speech, low) = (
        denoise_latency(DenoiseKind::Speech, 48_000),
        denoise_latency(DenoiseKind::LowDelay, 48_000),
    );
    for (first, second, late) in [
        (None, Some(DenoiseKind::LowDelay), low),
        (
            Some(DenoiseKind::Speech),
            Some(DenoiseKind::LowDelay),
            speech,
        ),
        (Some(DenoiseKind::LowDelay), None, low),
    ] {
        let mut d = Desk::new(2);
        let mut s = plain(&d);
        for (c, kind) in s.channels.iter_mut().zip([first, second]) {
            c.denoise = kind.is_some();
            c.denoise_kind = kind.unwrap_or_default();
            c.denoise_amount = 0.0;
        }
        // Each on a side of its own.
        s.channels[1].pan = 1.0;
        d.set(s, false);
        assert_eq!(d.denoise_latency(), late);
        let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
        let mut heard = [Vec::new(), Vec::new()];
        for b in 0..30 {
            d.process(&impulse_at(5, 9)(b), &mut out);
            heard[0].extend_from_slice(&out[0]);
            heard[1].extend_from_slice(&out[1]);
        }
        for (side, h) in heard.iter().enumerate() {
            let at = (0..h.len())
                .max_by(|&a, &b| h[a].abs().total_cmp(&h[b].abs()))
                .unwrap();
            assert_eq!(
                at,
                5 * BLOCK + 9 + late,
                "{first:?} {second:?}, side {side}"
            );
        }
    }
}

/// Switched on and off, changed in kind and in amount under a steady tone, a channel's and
/// a bus's don't click: the sharpest bend stays near the tone's own.
#[test]
fn no_change_of_noise_suppression_clicks() {
    for bus in [false, true] {
        let mut d = Desk::new(1);
        let s = plain(&d);
        d.set(s, false);
        // (Whole cycles in either kind's delay: what bends is the switch, not the tone
        // heard again a part of a cycle later.)
        let mut block = 0;
        let (mut a, mut b) = (0.0f32, 0.0f32);
        let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
        let mut bend = |d: &mut Desk, blocks: usize| {
            let mut worst = 0.0f32;
            for _ in 0..blocks {
                d.process(&[sine(750.0, 0.5, block * BLOCK)], &mut out);
                block += 1;
                for &x in &out[0] {
                    worst = worst.max((x - 2.0 * a + b).abs());
                    (b, a) = (a, x);
                }
            }
            worst
        };
        bend(&mut d, 100);
        let steady = bend(&mut d, 100);
        for (n, (on, kind, amount)) in [
            (true, DenoiseKind::LowDelay, 100.0),
            (true, DenoiseKind::LowDelay, 0.0),
            (true, DenoiseKind::LowDelay, 100.0),
            (true, DenoiseKind::Speech, 100.0),
            (true, DenoiseKind::Speech, 20.0),
            (true, DenoiseKind::Speech, 90.0),
            (true, DenoiseKind::LowDelay, 50.0),
            (false, DenoiseKind::LowDelay, 50.0),
            (true, DenoiseKind::Speech, 50.0),
            (false, DenoiseKind::Speech, 50.0),
        ]
        .into_iter()
        .enumerate()
        {
            let mut s = d.settings().clone();
            if bus {
                let m = &mut s.main;
                (m.denoise, m.denoise_kind, m.denoise_amount) = (on, kind, amount);
            } else {
                let c = &mut s.channels[0];
                (c.denoise, c.denoise_kind, c.denoise_amount) = (on, kind, amount);
            }
            d.set(s, false);
            let worst = bend(&mut d, 190);
            assert!(
                worst < 2.0 * steady,
                "a click at change {n} (a bus: {bus}): {:.1} times the tone's bend",
                worst / steady
            );
        }
    }
}

/// The settings through their JSON as they are; what an older file lacks, off at 100 %.
#[test]
fn its_settings_are_kept() {
    let mut s = Settings::new(2);
    let c = &mut s.channels[1];
    (c.denoise, c.denoise_kind, c.denoise_amount) = (true, DenoiseKind::LowDelay, 40.0);
    let b = &mut s.groups[2];
    (b.denoise, b.denoise_kind, b.denoise_amount) = (true, DenoiseKind::LowDelay, 60.0);
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(v["groups"][2]["denoise_kind"], "low_delay");
    assert_eq!(v["main"]["denoise_kind"], "speech");
    assert_eq!(serde_json::from_value::<Settings>(v).unwrap(), s);
    let old: Bus = serde_json::from_str("{}").unwrap();
    assert_eq!(
        (old.denoise, old.denoise_amount, old.denoise_kind),
        (false, 100.0, DenoiseKind::Speech)
    );
    // A preset takes the kind along.
    let mut to = Channel::default();
    ChannelPreset::of(&s.channels[1]).apply(&mut to);
    assert_eq!(
        (to.denoise, to.denoise_amount, to.denoise_kind),
        (true, 40.0, DenoiseKind::LowDelay)
    );
    // Out of range: held to it.
    s.groups[2].denoise_amount = 200.0;
    s.main.denoise_amount = f32::NAN;
    let s = s.normalised(2, OUTPUTS);
    assert_eq!(
        (s.groups[2].denoise_amount, s.main.denoise_amount),
        (100.0, 100.0)
    );
}

/// What a change turns on is asked for once: made ahead for a channel and for both sides of
/// a bus, then there.
#[test]
fn what_a_change_turns_on_is_made_ahead() {
    let mut d = Desk::new(2);
    let mut s = d.settings().clone();
    s.channels[0].denoise = true;
    (s.stream.denoise, s.stream.denoise_kind) = (true, DenoiseKind::LowDelay);
    let (n, outputs) = d.shape();
    let s = s.normalised(n, outputs);
    let made = Prepared::make(&s, d.rate_hz(), d.needed(&s));
    assert_eq!(made.denoisers(), 3);
    drop(d.set_normalised_with(s.clone(), false, made));
    let made = Prepared::make(&s, d.rate_hz(), d.needed(&s));
    assert_eq!(made.denoisers(), 0);
}

/// Each desk output's own lateness: noise suppression on a bus, on what feeds a matrix mix
/// and on a channel, and plugins; an output delay asked for isn't in it.
#[test]
fn each_output_says_how_late_it_is() {
    let late = |d: &Desk| {
        let mut l = Vec::new();
        d.outputs_late(&mut l);
        l
    };
    let (speech, low) = (
        denoise_latency(DenoiseKind::Speech, 48_000),
        denoise_latency(DenoiseKind::LowDelay, 48_000),
    );
    let mut d = Desk::new(2);
    let mut s = plain(&d);
    s.outputs[2] = "post:1".into();
    s.outputs[3] = "posteq:1".into();
    s.outputs[4] = "in:1".into();
    s.output_delay = vec![30.0; OUTPUTS];
    d.set(s.clone(), false);
    run(&mut d, 2, impulse_at(0, 0));
    assert_eq!(late(&d), vec![0; OUTPUTS]);
    // The stream bus's own, and the main mix's, which a matrix mix takes in.
    (s.stream.denoise, s.stream.denoise_kind) = (true, DenoiseKind::Speech);
    (s.main.denoise, s.main.denoise_kind) = (true, DenoiseKind::LowDelay);
    s.matrix[0].sources[0].on = true;
    d.set(s.clone(), false);
    // (A bus gets later once its line has heard as much.)
    run(&mut d, 40, impulse_at(0, 0));
    let l = late(&d);
    assert_eq!((l[0], l[1]), (low, low));
    assert_eq!((l[STREAM], l[STREAM + 1]), (speech, speech));
    let (fed, not) = (matrix_out(0), matrix_out(1));
    assert_eq!((l[fed], l[fed + 1], l[not]), (low, low, 0));
    assert_eq!((l[2], l[3], l[4], l[group_out(0)]), (0, 0, 0, 0));
    // A channel's, and a plugin on it, on top: every bus alike, a raw input never.
    s.channels[0].denoise = true;
    d.set(s, false);
    let fake = Arc::new(Fake {
        latency: 10,
        ..Default::default()
    });
    d.set_plugins(Some(fake), BTreeMap::from([(channel_chain(0), 10)]));
    run(&mut d, 40, impulse_at(0, 0));
    let l = late(&d);
    let all = speech + BLOCK + 10;
    assert_eq!((l[0], l[STREAM]), (all + low, all + speech));
    assert_eq!(l[group_out(0)], all);
    assert_eq!((l[2], l[3], l[4]), (all, speech, 0));
}

/// A room learned on a bus and on a linked pair: kept in the settings through their JSON
/// and a preset, used at once by a desk that starts with them (its noise is down from the
/// start), and gone once cleared.
#[test]
fn a_learned_room_is_kept_and_used() {
    let mut d = Desk::new(2);
    let mut s = plain(&d);
    let c = &mut s.channels[0];
    (c.link, c.denoise, c.denoise_kind) = (true, true, DenoiseKind::LowDelay);
    (s.stream.denoise, s.stream.denoise_kind) = (true, DenoiseKind::LowDelay);
    d.set(s, false);
    let (pair, stream) = (LearnStrip::Channel(1), LearnStrip::Bus(STREAM_STRIP));
    assert!(d.learn_start(LearnStrip::Channel(2)).is_err());
    assert!(d.learn_start(LearnStrip::Bus(0)).is_err(), "off there");
    assert!(d.learn_stop(pair).is_err(), "not started");
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    let mut play = |d: &mut Desk, blocks: usize, seed: u32| {
        let (l, r) = (noise(seed, blocks * BLOCK), noise(seed + 1, blocks * BLOCK));
        let mut heard = Vec::new();
        for (l, r) in l
            .as_chunks::<BLOCK>()
            .0
            .iter()
            .zip(r.as_chunks::<BLOCK>().0)
        {
            d.process(&[l.to_vec(), r.to_vec()], &mut out);
            heard.extend_from_slice(&out[0]);
        }
        heard
    };
    d.learn_start(pair).unwrap();
    d.learn_start(stream).unwrap();
    let learning = d.learning();
    assert_eq!(learning.len(), 2 + BUS_STRIPS);
    assert_eq!(learning.iter().filter(|l| **l).count(), 3);
    play(&mut d, 20, 1);
    assert!(d.learn_stop(pair).is_err(), "too short");
    play(&mut d, 400, 3);
    let mut s = d.settings().clone();
    s.channels[0].denoise_print = d.learn_stop(pair).unwrap();
    s.stream.denoise_print = d.learn_stop(stream).unwrap();
    assert!(d.learning().iter().all(|l| !l));
    assert!(s.channels[0].denoise_print.0.is_some());
    // Through the settings' text and a preset.
    let text = serde_json::to_string(&s).unwrap();
    assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), s);
    let mut to = Channel::default();
    ChannelPreset::of(&s.channels[0]).apply(&mut to);
    assert_eq!(to.denoise_print, s.channels[0].denoise_print);
    let bad: Bus = serde_json::from_str(r#"{"denoise_print": "00ff"}"#).unwrap();
    assert_eq!(bad.denoise_print, NoisePrint::default());
    // From the start: without it nothing goes down in the first quarter of a second.
    let mut level = |s: &Settings| {
        let mut d = Desk::new(2);
        d.set(s.clone(), false);
        let heard = play(&mut d, 60, 5);
        heard[20 * BLOCK..].iter().map(|v| v * v).sum::<f32>()
    };
    let with = level(&s);
    s.channels[0].denoise_print = NoisePrint::default();
    let without = level(&s);
    assert!(with < 0.05 * without, "{with} of {without}");
    // Turned off, learning is given up.
    d.learn_start(stream).unwrap();
    s.stream.denoise = false;
    d.set(s, false);
    assert!(d.learning().iter().all(|l| !l));
}
