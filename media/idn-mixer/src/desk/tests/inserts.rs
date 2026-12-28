//! Inserts and plugins: lined up with the dry sound, before or after the processing, NaN,
//! on buses and groups; the round trip through a loop.

use super::*;

#[test]
fn inserts_line_up_and_pass_dry_when_late() {
    let mut d = Desk::new(2);
    let mut s = d.settings().clone();
    for c in &mut s.channels {
        c.eq_on = false;
        c.pan = -1.0;
    }
    s.main.eq_on = false;
    d.set(s, false);
    // Channel 1 through a plugin of 10 samples' latency; channel 2 without, delayed
    // to match: both arrive together a block and 10 samples later, 2 × 0.5 + 0.5.
    let fake = Arc::new(Fake {
        latency: 10,
        ..Default::default()
    });
    d.set_plugins(Some(fake.clone()), BTreeMap::from([(channel_chain(0), 10)]));
    assert_eq!(d.plugin_latency(), BLOCK as u32 + 10);
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    d.process(&impulse_at(0, 3)(0), &mut out);
    assert!(peak(&out[0]) == 0.0, "nothing yet: a block of latency");
    d.process(&impulse_at(0, 3)(1), &mut out);
    assert!((out[0][13] - 1.5).abs() < 1e-6, "{:?}", &out[0][..20]);
    assert_eq!(out[0].iter().filter(|v| v.abs() > 1e-9).count(), 1);
    assert_eq!(d.meters().channel_late[0], 0);
    // The host behind: blocks go on dry (channel 1 at 0.5) and are counted.
    fake.drop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = run(&mut d, 3, |_| vec![vec![0.0; BLOCK]; 2]);
    let out = run(&mut d, 2, impulse_at(0, 3));
    assert!(
        (out[0][13] - 1.0).abs() < 1e-6,
        "dry, still in line: {:?}",
        &out[0][..20]
    );
    assert!(
        d.meters().channel_late[0] >= 2,
        "{:?}",
        d.meters().channel_late
    );
    assert_eq!(d.meters().channel_late[1], 0, "no plugins, never late");
}

/// A chain's block that comes late makes no step, neither on the way to the dry sound nor on
/// the way back, on a channel and on a bus, for one block or many; between the fades the
/// sound is the dry or the plugin's alone, each in its place in time.
#[test]
fn a_late_block_fades_to_the_dry_sound_and_back() {
    use std::f32::consts::PI;
    // The plugin doubles the level after 10 samples; the input is 100 Hz at 0.5.
    let slope = 2.0 * PI * 100.0 / DEFAULT_RATE;
    let input = |n: usize| 0.5 * (slope * n as f32).sin();
    // Late: one block, three, forty (asked for a block before), at places where the plugin's
    // sound is far from the dry.
    let late = |b: usize| b == 100 || (151..154).contains(&b) || (207..247).contains(&b);
    for chain in [channel_chain(0), MAIN_CHAIN] {
        let mut d = Desk::new(1);
        let s = plain(&d);
        d.set(s, false);
        let fake = Arc::new(Fake {
            latency: 10,
            ..Default::default()
        });
        let _ = d.set_plugins(Some(fake.clone()), BTreeMap::from([(chain, 10)]));
        let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
        let mut heard = Vec::new();
        for b in 0..320 {
            fake.drop
                .store(late(b), std::sync::atomic::Ordering::Relaxed);
            let x: Vec<f32> = (b * BLOCK..(b + 1) * BLOCK).map(input).collect();
            d.process(&[x], &mut out);
            heard.extend_from_slice(&out[0]);
        }
        let m = d.meters();
        assert_eq!(m.channel_late[0] + m.bus_late[0], 44, "{chain}");
        // The plugin's own slope, and what two fades of at most 0.5 add.
        let most = slope + 2.0 * 0.5 / Wet::fade_len(DEFAULT_RATE as u32) as f32 + 1e-3;
        for (n, w) in heard.windows(2).enumerate().skip(50 * BLOCK) {
            let step = (w[1] - w[0]).abs();
            assert!(step <= most, "{chain}: {step} at sample {n}");
        }
        for (b, gain) in [(90, 2.0), (140, 2.0), (180, 2.0), (230, 1.0), (300, 2.0)] {
            for (n, &got) in heard
                .iter()
                .enumerate()
                .take((b + 1) * BLOCK)
                .skip(b * BLOCK)
            {
                let want = gain * input(n - BLOCK - 10);
                assert!((got - want).abs() < 2e-3, "{chain}, {n}: {got}, {want}");
            }
        }
    }
}

/// Noise suppression on one channel delays the others by its frame, so a source on
/// another channel arrives exactly that much later and stays in line with it.
#[test]
fn denoise_lines_the_other_channels_up() {
    let first_out = |denoise_first: bool| {
        let mut d = Desk::new(2);
        let mut s = d.settings().clone();
        for c in &mut s.channels {
            c.eq_on = false;
            c.pan = -1.0;
        }
        s.main.eq_on = false;
        s.channels[0].denoise = denoise_first;
        d.set(s, false);
        let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
        let mut main_l = Vec::new();
        for b in 0..(2 * idn_dsp::denoise::LATENCY / BLOCK + 4) {
            // An impulse on channel 2 only.
            let mut v = vec![0.0; BLOCK];
            if b == 1 {
                v[7] = 0.5;
            }
            d.process(&[vec![0.0; BLOCK], v], &mut out);
            main_l.extend_from_slice(&out[0]);
        }
        main_l.iter().position(|x| x.abs() > 1e-6)
    };
    let dry = first_out(false).expect("the impulse comes out");
    let lined_up = first_out(true).expect("the impulse comes out");
    assert_eq!(lined_up - dry, idn_dsp::denoise::LATENCY);
}

#[test]
fn a_plugins_nan_is_silence_and_passes() {
    let mut d = Desk::new(1);
    let fake = Arc::new(Fake::default());
    d.set_plugins(Some(fake.clone()), BTreeMap::from([(MAIN_CHAIN, 0)]));
    let tone = |b: usize| vec![sine(1000.0, 0.5, b * BLOCK)];
    fake.nan.store(true, std::sync::atomic::Ordering::Relaxed);
    let out = run(&mut d, 20, tone);
    assert!(out.iter().flatten().all(|v| v.is_finite()));
    // The plugin well again: the main bus sounds (no NaN left in its filters).
    fake.nan.store(false, std::sync::atomic::Ordering::Relaxed);
    let out = run(&mut d, 50, tone);
    assert!(peak(&out[0]) > 0.1, "{}", peak(&out[0]));
}

#[test]
fn bus_inserts_and_the_buses_stay_together() {
    let mut d = Desk::new(1);
    let mut s = d.settings().clone();
    s.channels[0].eq_on = false;
    s.channels[0].pan = -1.0;
    s.channels[0].sends[0] = SendTo {
        on: true,
        level: 0.0,
        ..Default::default()
    };
    s.main.eq_on = false;
    s.aux[0].eq_on = false;
    d.set(s, false);
    let fake = Arc::new(Fake::default());
    d.set_plugins(Some(fake), BTreeMap::from([(MAIN_CHAIN, 0)]));
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    // (Two blocks first, for the gains to come up from silence.)
    let input = |b: usize| impulse_at(2, 5)(b)[..1].to_vec();
    for b in 0..3 {
        d.process(&input(b), &mut out);
    }
    assert_eq!(
        (peak(&out[0]), peak(&out[2])),
        (0.0, 0.0),
        "main and aux 1 both a block late"
    );
    d.process(&input(3), &mut out);
    assert!(
        (out[0][5] - 1.0).abs() < 1e-6,
        "main through the plugin: {:?}",
        &out[0][..8]
    );
    assert!(
        (out[2][5] - 0.5).abs() < 1e-6,
        "aux 1 without: {:?}",
        &out[2][..8]
    );
}

#[test]
fn plugins_on_a_group_line_up_with_the_direct_sound() {
    let mut d = Desk::new(2);
    let mut s = plain(&d);
    s.channels[1].main = false;
    s.channels[1].groups[0] = true;
    d.set(s, false);
    let fake = Arc::new(Fake {
        latency: 7,
        ..Default::default()
    });
    d.set_plugins(Some(fake), BTreeMap::from([(GROUP_CHAIN, 7)]));
    assert_eq!(d.plugin_latency(), BLOCK as u32 + 7);
    // Both channels' impulse at sample 5 of block 3: one sum on main, a block and 7
    // samples later: 0.5 directly + 2 × 0.5 through the group's plugin.
    let out = run(&mut d, 5, impulse_at(3, 5));
    assert!((out[0][12] - 1.5).abs() < 1e-6, "{:?}", &out[0][..16]);
    assert_eq!(out[0].iter().filter(|v| v.abs() > 1e-9).count(), 1);
}

/// A soloed channel and the same channel in a bus listened to arrive together on the
/// headphones, with plugins on a group and on the main bus (the solo came earlier by both
/// stages: a comb).
#[test]
fn a_solo_lines_up_with_a_bus_listened_to() {
    let heard = |chains: &[u32]| {
        let mut d = Desk::new(2);
        let mut s = plain(&d);
        s.channels[0].solo = true;
        s.channels[1].main = false;
        s.main.listen = true;
        d.set(s, false);
        let fake = Arc::new(Fake {
            latency: 7,
            ..Default::default()
        });
        let _ = d.set_plugins(Some(fake), chains.iter().map(|&c| (c, 7)).collect());
        // The impulse at sample 5 of block 3, out a block and 7 samples later a stage.
        let stages = chains.len();
        let out = run(&mut d, 4 + stages, impulse_at(3, 5));
        let mon = &out[MONITOR];
        assert_eq!(
            mon.iter().filter(|v| v.abs() > 1e-6).count(),
            1,
            "{chains:?}"
        );
        mon[5 + 7 * stages]
    };
    // The solo's 0.5 and the main mix's: 0.5, doubled by a plugin on it.
    assert!((heard(&[]) - 1.0).abs() < 1e-6);
    assert!((heard(&[GROUP_CHAIN]) - 1.0).abs() < 1e-6);
    assert!((heard(&[MAIN_CHAIN]) - 1.5).abs() < 1e-6);
    assert!((heard(&[GROUP_CHAIN, MAIN_CHAIN]) - 1.5).abs() < 1e-6);
}

/// Inserts first (§M.28): a plugin doubling the level, then a limiter at −12 dBFS, comes
/// out at the ceiling; after it (as always), 6 dB over it.
#[test]
fn inserts_before_or_after_the_processing() {
    let level = |point: InsertPoint| {
        let mut d = Desk::new(1);
        let mut s = d.settings().clone();
        let c = &mut s.channels[0];
        (c.eq_on, c.pan, c.insert_point) = (false, -1.0, point);
        c.limiter.on = true;
        c.limiter.ceiling = -12.0;
        s.main.eq_on = false;
        d.set(s, false);
        d.set_plugins(
            Some(Arc::new(Fake::default())),
            BTreeMap::from([(channel_chain(0), 0)]),
        );
        to_db(peak(
            &run(&mut d, 200, |b| vec![sine(500.0, 0.5, b * BLOCK)])[0],
        ))
    };
    let (post, pre) = (level(InsertPoint::Post), level(InsertPoint::Pre));
    assert!((post - (-12.0 + 6.02)).abs() < 1.0, "after: {post}");
    assert!((pre - -12.0).abs() < 1.0, "before: {pre}");
}

/// The insert point switched (§M.28): no block goes through the processing twice or
/// without it. A plugin doubling the level and a compressor's 6 dB of makeup (under its
/// threshold) come out at one level every block, before or after (the
/// block after a switch came out 6 dB over, or 6 dB under).
#[test]
fn switching_the_insert_point_processes_every_block_once() {
    let mut d = Desk::new(1);
    let mut s = plain(&d);
    let c = &mut s.channels[0];
    c.comp.on = true;
    (c.comp.threshold, c.comp.makeup) = (0.0, 6.0);
    d.set(s.clone(), false);
    let _ = d.set_plugins(
        Some(Arc::new(Fake::default())),
        BTreeMap::from([(channel_chain(0), 0)]),
    );
    let tone = |b: usize| vec![sine(500.0, 0.1, b * BLOCK)];
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    let mut b = 0;
    for _ in 0..100 {
        d.process(&tone(b), &mut out);
        b += 1;
    }
    let steady = peak(&out[0]);
    assert!((steady - 0.4).abs() < 0.03, "{steady}");
    for point in [InsertPoint::Pre, InsertPoint::Post] {
        s.channels[0].insert_point = point;
        d.set(s.clone(), false);
        for k in 0..10 {
            d.process(&tone(b), &mut out);
            b += 1;
            let p = peak(&out[0]);
            assert!((p - steady).abs() < 0.03, "{point:?}, block {k}: {p}");
        }
    }
}

/// The round trip (§M.28.2): output 1 looped back to input 2 through 500 samples of
/// delay (and a block, as the loop runs) measures that; with nothing coming back, it gives up; a noisy input, too.
#[test]
fn the_round_trip_is_measured_through_a_loop() {
    let run_loop = |delay: Option<usize>, noise: bool| {
        let mut d = Desk::new(2);
        d.start_round_trip(1, 2).unwrap();
        let mut line: std::collections::VecDeque<f32> = vec![0.0; delay.unwrap_or(0)].into();
        let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
        let mut back = vec![0.0; BLOCK];
        for b in 0..(3.0 * d.rate()) as usize / BLOCK {
            let input = vec![
                vec![0.0; BLOCK],
                if noise {
                    sine(300.0, 0.5, b * BLOCK)
                } else {
                    back.clone()
                },
            ];
            d.process(&input, &mut out);
            for (k, v) in out[0].iter().enumerate() {
                back[k] = match delay {
                    Some(_) => {
                        line.push_back(*v);
                        line.pop_front().unwrap()
                    }
                    None => 0.0,
                };
            }
            if !d.round_trip_active() {
                break;
            }
        }
        d.round_trip()
    };
    match run_loop(Some(500), false) {
        // (Plus the loop's own block: each block's output is the next block's input.)
        RoundTrip::Done { samples, .. } => assert_eq!(samples, 500 + BLOCK),
        other => panic!("{other:?}"),
    }
    assert!(
        matches!(run_loop(None, false), RoundTrip::Failed(e) if e.contains("didn't come back"))
    );
    assert!(matches!(run_loop(Some(500), true), RoundTrip::Failed(e) if e.contains("quiet")));
    let mut d = Desk::new(2);
    assert!(d.start_round_trip(0, 1).is_err());
    assert!(d.start_round_trip(1, 999).is_err());
}

/// A second round trip asked for while one runs is refused (it took the
/// first's place, and both callers got its result); once the first ends, it may start.
#[test]
fn a_second_round_trip_waits_for_the_first() {
    let mut d = Desk::new(2);
    d.start_round_trip(1, 2).unwrap();
    assert!(d.start_round_trip(2, 1).is_err());
    assert!(matches!(
        d.round_trip(),
        RoundTrip::Asked {
            output: 0,
            input: 1,
            ..
        }
    ));
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    for _ in 0..(3.0 * d.rate()) as usize / BLOCK {
        d.process(&[vec![0.0; BLOCK], vec![0.0; BLOCK]], &mut out);
        if !d.round_trip_active() {
            break;
        }
    }
    assert!(matches!(d.round_trip(), RoundTrip::Failed(_)));
    assert!(d.start_round_trip(2, 1).is_ok());
}

/// The last block's plugin results waited for with the desk let go: the same
/// sound, sample for sample, as a block that waits for them itself.
#[test]
fn results_waited_for_with_the_desk_let_go_sound_the_same() {
    let make = || {
        let mut d = Desk::new(2);
        let s = plain(&d);
        d.set(s, false);
        let fake = Arc::new(Fake {
            latency: 10,
            ..Default::default()
        });
        let _ = d.set_plugins(Some(fake), BTreeMap::from([(channel_chain(0), 10)]));
        d
    };
    let (mut here, mut ahead) = (make(), make());
    let mut o1 = vec![vec![0.0; BLOCK]; OUTPUTS];
    let mut o2 = vec![vec![0.0; BLOCK]; OUTPUTS];
    for b in 0..20 {
        let x = vec![sine(440.0, 0.5, b * BLOCK), sine(330.0, 0.25, b * BLOCK)];
        here.process(&x, &mut o1);
        let fetched = ahead.plugin_ask().map(PluginAsk::wait);
        assert_eq!(
            fetched.is_some(),
            b > 0,
            "a block with the host from the second on"
        );
        let fetched = fetched.map(|(f, host)| {
            ahead.give_back(host);
            f
        });
        ahead.process_fetched(&x, &mut o2, fetched);
        assert_eq!(o1, o2, "block {b}");
    }
    assert!(peak(&o1[0]) > 0.1, "sound through the plugin");
}

/// The plugins get every block, in order, also the ones after an answer that came late: a
/// block left out was a block cut out of what a send plugin sends on.
#[test]
fn the_plugins_get_every_block_after_a_late_answer() {
    let mut d = Desk::new(1);
    let fake = Arc::new(Fake::default());
    let _ = d.set_plugins(Some(fake.clone()), BTreeMap::from([(channel_chain(0), 0)]));
    let first = d.next_block();
    let _ = run(&mut d, 4, |b| vec![sine(440.0, 0.5, b * BLOCK)]);
    fake.drop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = run(&mut d, 3, |b| vec![sine(440.0, 0.5, (4 + b) * BLOCK)]);
    fake.drop.store(false, std::sync::atomic::Ordering::Relaxed);
    let _ = run(&mut d, 4, |b| vec![sine(440.0, 0.5, (7 + b) * BLOCK)]);
    let given = fake.given.lock_ok().clone();
    assert_eq!(given, (first..first + 11).collect::<Vec<_>>());
    assert!(d.meters().channel_late[0] >= 3, "the late ones are counted");
}

/// Each block's plugin results, done with, go back to the host to be filled again, not
/// freed on the clock thread with the desk's lock held.
#[test]
fn plugin_results_go_back_to_the_host() {
    let mut d = Desk::new(1);
    let fake = Arc::new(Fake::default());
    let _ = d.set_plugins(Some(fake.clone()), BTreeMap::from([(channel_chain(0), 0)]));
    let _ = run(&mut d, 10, |b| vec![sine(440.0, 0.5, b * BLOCK)]);
    // Results for every block from the second on, each handed back.
    let recycled = fake.recycled.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(recycled, 9);
}

/// The chains' blocks to the plugins, and the list of those expected back, have their room
/// made with the chains set: the clock thread grows neither at a chain's first block (bug
/// run 2026-12).
#[test]
fn room_for_the_chains_blocks_is_made_with_the_chains() {
    let mut d = Desk::new(4);
    let chains = BTreeMap::from([
        (channel_chain(0), 0),
        (channel_chain(1), 0),
        (MAIN_CHAIN, 0),
    ]);
    let _ = d.set_plugins(Some(Arc::new(Fake::default())), chains);
    assert!(
        d.inserts.outgoing.len() >= 3,
        "{}",
        d.inserts.outgoing.len()
    );
    assert!(
        d.inserts
            .outgoing
            .iter()
            .all(|c| c.data.capacity() >= 2 * BLOCK)
    );
    assert!(d.inserts.expect.capacity() >= 3);
    let (outgoing, expect) = (d.inserts.outgoing.as_ptr(), d.inserts.expect.as_ptr());
    let data: Vec<_> = d.inserts.outgoing.iter().map(|c| c.data.as_ptr()).collect();
    let _ = run(&mut d, 3, |b| vec![sine(440.0, 0.5, b * BLOCK); 4]);
    assert_eq!(d.inserts.outgoing.as_ptr(), outgoing);
    assert_eq!(d.inserts.expect.as_ptr(), expect);
    let now: Vec<_> = d.inserts.outgoing.iter().map(|c| c.data.as_ptr()).collect();
    assert_eq!(now, data);
}

/// A plugin change while the clock thread waits on the host: the results of
/// the host let go of aren't used, and that host is kept by the desk (its last drop, which
/// stops its process, isn't on the clock thread) until the next change hands it back.
#[test]
fn a_host_let_go_of_during_the_wait_is_handed_back_later() {
    let mut d = Desk::new(2);
    let s = plain(&d);
    d.set(s, false);
    let first: Arc<dyn Inserts> = Arc::new(Fake::default());
    let chains = || BTreeMap::from([(channel_chain(0), 0)]);
    let _ = d.set_plugins(Some(first.clone()), chains());
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    let x = vec![sine(440.0, 0.5, 0), sine(440.0, 0.5, 0)];
    d.process(&x, &mut out);
    let (fetched, host) = d.plugin_ask().expect("a block with the host").wait();
    // A plugin change meanwhile.
    let second: Arc<dyn Inserts> = Arc::new(Fake::default());
    let old = d.set_plugins(Some(second.clone()), chains());
    drop(old);
    d.give_back(host);
    assert_eq!(Arc::strong_count(&first), 2, "kept by the desk");
    // Not the new host's results: the block asks the new host (which has none: dry).
    d.process_fetched(&x, &mut out, Some(fetched));
    assert_eq!(
        d.meters().channel_late[0],
        1,
        "{:?}",
        d.meters().channel_late
    );
    let old = d.set_plugins(Some(second), chains());
    assert_eq!(Arc::strong_count(&first), 2, "in the hosts handed back");
    drop(old);
    assert_eq!(Arc::strong_count(&first), 1);
}

/// A settings change with its parts made with the desk let go: the same
/// sound, sample for sample, as one made under the lock, through changes of an FX bus's
/// effect (a unit made only for a new kind) and of the IEM flow's channels.
#[test]
fn a_change_made_ahead_sounds_the_same() {
    use crate::fx::EffectKind;
    let (mut here, mut ahead) = (Desk::new(2), Desk::new(2));
    let mut s = here.settings().clone();
    s.channels[0].fx_sends[0] = SendTo {
        on: true,
        level: 0.0,
        ..Default::default()
    };
    here.set(s.clone(), false);
    ahead.set(s.clone(), false);
    let mut o1 = vec![vec![0.0; BLOCK]; OUTPUTS];
    let mut o2 = vec![vec![0.0; BLOCK]; OUTPUTS];
    let kinds = [EffectKind::Reverb, EffectKind::Delay, EffectKind::Chorus];
    for (round, kind) in kinds.into_iter().enumerate() {
        s.fx[0].effect.kind = kind;
        s.channels[0].iem = round == 1;
        let (n, outputs) = ahead.shape();
        let norm = s.clone().normalised(n, outputs);
        let (nr, fx) = (ahead.denoisers_needed(&norm), ahead.fx_needed(&norm));
        let made = Prepared::make(&norm, outputs, ahead.rate_hz(), nr, fx);
        assert_eq!(
            made.fx.len(),
            usize::from(round > 0),
            "a unit for a new kind only"
        );
        let old = ahead.set_normalised_with(norm, false, made);
        drop(old);
        here.set(s.clone(), false);
        assert_eq!(here.iem_channels(), ahead.iem_channels());
        for b in 0..50 {
            let x = vec![sine(440.0, 0.5, b * BLOCK), vec![0.0; BLOCK]];
            here.process(&x, &mut o1);
            ahead.process(&x, &mut o2);
            assert_eq!(o1, o2, "round {round}, block {b}");
        }
    }
    assert!(peak(&o1[0]) > 0.0);
}

/// Plugins on the channels taken off, then put on again minutes later: the channels'
/// line-up delays start silent, not with the sound from when they last ran (
/// every channel without the plugin played its old sound first).
#[test]
fn channel_inserts_back_again_replay_nothing_old() {
    let mut d = Desk::new(2);
    let s = plain(&d);
    d.set(s, false);
    let chains = || BTreeMap::from([(channel_chain(0), 10)]);
    let fake = || {
        Arc::new(Fake {
            latency: 10,
            ..Default::default()
        })
    };
    let _ = d.set_plugins(Some(fake()), chains());
    let tone = |b: usize| vec![sine(440.0, 0.5, b * BLOCK), sine(330.0, 0.5, b * BLOCK)];
    assert!(peak(&run(&mut d, 20, tone)[0]) > 0.1);
    let _ = d.set_plugins(None, BTreeMap::new());
    let silence = |_: usize| vec![vec![0.0; BLOCK]; 2];
    assert!(peak(&run(&mut d, 100, silence)[0]) < 1e-4);
    let _ = d.set_plugins(Some(fake()), chains());
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    for b in 0..4 {
        d.process(&silence(b), &mut out);
        assert!(peak(&out[0]) < 1e-4, "block {b}: {:?}", &out[0][..16]);
    }
}

/// A bus stage's plugins taken off, then put on again: its buses' last block and delay
/// lines start silent, not with the sound from when the stage last ran.
#[test]
fn bus_inserts_back_again_replay_nothing_old() {
    let mut d = Desk::new(1);
    let mut s = plain(&d);
    s.channels[0].sends[0] = SendTo {
        on: true,
        level: 0.0,
        ..Default::default()
    };
    d.set(s, false);
    let chains = || BTreeMap::from([(MAIN_CHAIN, 10)]);
    let fake = || {
        Arc::new(Fake {
            latency: 10,
            ..Default::default()
        })
    };
    let _ = d.set_plugins(Some(fake()), chains());
    let tone = |b: usize| vec![sine(440.0, 0.5, b * BLOCK)];
    let out = run(&mut d, 20, tone);
    assert!(peak(&out[0]) > 0.1 && peak(&out[2]) > 0.1);
    let _ = d.set_plugins(None, BTreeMap::new());
    let silence = |_: usize| vec![vec![0.0; BLOCK]];
    let out = run(&mut d, 100, silence);
    assert!(peak(&out[0]) < 1e-4 && peak(&out[2]) < 1e-4);
    let _ = d.set_plugins(Some(fake()), chains());
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    for b in 0..4 {
        d.process(&silence(b), &mut out);
        assert!(peak(&out[0]) < 1e-4, "main, block {b}: {:?}", &out[0][..16]);
        assert!(
            peak(&out[2]) < 1e-4,
            "aux 1, block {b}: {:?}",
            &out[2][..16]
        );
    }
}
