//! Resting and timing: silent desks and banks resting and waking, mutes at rest, every
//! block size, mute ramps, delay changes without a gap.

use super::*;

/// A desk silent for long enough rests (its chains not run); a sample or a setting wakes
/// it at once, and what it outputs then is what it would have.
#[test]
fn a_silent_desk_rests_and_wakes_at_once() {
    let mut d = Desk::new(4);
    let silence = |_| vec![vec![0.0; BLOCK]; 4];
    // A tone, then silence: the tail dies away before the count starts.
    run(&mut d, 50, |b| vec![sine(1000.0, 0.5, b * BLOCK)]);
    run(&mut d, REST_AFTER as usize + 2000, silence);
    assert!(d.rest.quiet_blocks >= REST_AFTER, "{}", d.rest.quiet_blocks);
    // At rest: silence out, the count held.
    let out = run(&mut d, 10, silence);
    assert!(out.iter().all(|o| o.iter().all(|&v| v == 0.0)));
    // A sample wakes it in the same block.
    let out = run(&mut d, 1, |b| vec![sine(1000.0, 0.5, b * BLOCK + 7)]);
    assert!(peak(&out[0]) > 0.01, "{}", peak(&out[0]));
    assert_eq!(d.rest.quiet_blocks, 0);
    // A setting changed during a rest wakes it too.
    run(&mut d, REST_AFTER as usize + 2000, silence);
    assert!(d.rest.quiet_blocks >= REST_AFTER);
    let mut s = d.settings().clone();
    s.channels[0].fader = -10.0;
    d.set(s, false);
    run(&mut d, 1, silence);
    assert_eq!(d.rest.quiet_blocks, 0);
}

/// The inputs are silent after 10 s of exact silence, a setting changed meanwhile or not; a
/// sample on any of them ends it.
#[test]
fn inputs_are_silent_after_ten_seconds_of_silence() {
    let mut d = Desk::new(4);
    let silence = |_| vec![vec![0.0; BLOCK]; 4];
    assert!(!d.inputs_silent(), "not known yet");
    run(&mut d, REST_AFTER as usize - 1, silence);
    let mut s = d.settings().clone();
    s.channels[0].fader = -10.0;
    d.set(s, false);
    assert!(!d.inputs_silent());
    run(&mut d, 1, silence);
    assert!(d.inputs_silent());
    let mut one = silence(0);
    one[3][5] = 1e-6;
    run(&mut d, 1, |_| one.clone());
    assert!(!d.inputs_silent());
}

/// A plugin host whose plugins sound by themselves while `on`, whatever they are given.
#[derive(Default)]
struct Sounding {
    on: std::sync::atomic::AtomicBool,
    given: std::sync::Mutex<BTreeMap<u64, Vec<ChainAudio>>>,
}

impl Inserts for Sounding {
    fn submit(&self, seq: u64, chains: &[ChainAudio]) {
        self.given.lock_ok().insert(seq, chains.to_vec());
    }

    fn take(&self, seq: u64, _wait: Duration) -> Option<Vec<ChainAudio>> {
        let mut chains = self.given.lock_ok().remove(&seq)?;
        if self.on.load(std::sync::atomic::Ordering::Relaxed) {
            for v in chains
                .iter_mut()
                .flat_map(|c| c.data.chunks_mut(32).step_by(2))
            {
                v.fill(0.25);
            }
        }
        Some(chains)
    }
}

/// What a desk puts out is silent after 10 s of exact silence with plugins on it too, and a
/// setting changed meanwhile; a plugin that sounds by itself is sound, on an output or only
/// in the IEM flow, with every input silent.
#[test]
fn outputs_are_silent_with_silent_plugins_and_not_with_sounding_ones() {
    use std::sync::atomic::Ordering;
    let silence = |_| vec![vec![0.0; BLOCK]; 4];
    let long = REST_AFTER as usize + 2000;
    for (mute, iem) in [(false, false), (true, true), (true, false)] {
        let mut d = Desk::new(4);
        let mut s = d.settings().clone();
        s.channels[0].mute = mute;
        s.channels[0].iem = iem;
        d.set(s, false);
        run(&mut d, 100, silence);
        let host = Arc::new(Sounding::default());
        let _ = d.set_plugins(Some(host.clone()), BTreeMap::from([(channel_chain(0), 0)]));
        run(&mut d, REST_AFTER as usize / 2, silence);
        assert!(!d.outputs_silent(), "not long enough");
        let mut s = d.settings().clone();
        s.channels[1].fader = -10.0;
        d.set(s, false);
        run(&mut d, long, silence);
        assert!(d.inputs_silent() && d.outputs_silent(), "{mute} {iem}");
        host.on.store(true, Ordering::Relaxed);
        run(&mut d, 5, silence);
        assert!(d.inputs_silent());
        // (Muted and not in the flow, nobody gets it.)
        assert_eq!(d.outputs_silent(), mute && !iem, "{mute} {iem}");
        host.on.store(false, Ordering::Relaxed);
        run(&mut d, long, silence);
        assert!(d.outputs_silent(), "{mute} {iem}: over");
    }
}

/// Banks of four (§M.24): channels 5–8 silent rest while 1–4 play; a sample into one of
/// them wakes its bank in the same block, at full level (it rested silent: nothing to fade).
#[test]
fn a_silent_bank_rests_and_wakes_at_once() {
    let mut d = Desk::new(8);
    let tone_on = |chans: &'static [usize]| {
        move |b: usize| {
            (0..8)
                .map(|c| {
                    if chans.contains(&c) {
                        sine(1000.0, 0.5, b * BLOCK)
                    } else {
                        vec![0.0; BLOCK]
                    }
                })
                .collect::<Vec<_>>()
        }
    };
    run(&mut d, REST_AFTER as usize + 50, tone_on(&[0]));
    assert_eq!(d.resting_banks(), 1, "channels 5-8 rest, 1-4 don't");
    assert!((4..8).all(|i| d.rest.resting[i]) && (0..4).all(|i| !d.rest.resting[i]));
    // Channel 6 speaks: its bank wakes in that block, its sound out at once.
    let before = run(&mut d, 1, tone_on(&[0]));
    let out = run(&mut d, 1, tone_on(&[0, 5]));
    assert!((4..8).all(|i| !d.rest.resting[i]), "woken");
    assert!(
        peak(&out[0]) > peak(&before[0]) * 1.2,
        "channel 6 heard in the waking block: {} vs {}",
        peak(&out[0]),
        peak(&before[0])
    );
}

/// A muted bank rests after half a second though its inputs have sound: its input meters
/// still read; unmuted, it plays again (from a fresh strip, faded in).
#[test]
fn a_muted_bank_rests_meters_and_comes_back() {
    let mut d = Desk::new(8);
    let all = |b: usize| {
        (0..8)
            .map(|_| sine(1000.0, 0.5, b * BLOCK))
            .collect::<Vec<_>>()
    };
    let mut s = d.settings().clone();
    for c in &mut s.channels[4..8] {
        c.mute = true;
    }
    d.set(s, false);
    let with_mute = run(&mut d, MUTE_REST as usize + 20, all);
    assert_eq!(d.resting_banks(), 1, "channels 5-8 muted rest");
    assert!(
        d.metering.meters.channel_in[5].peak > 0.1,
        "input still metered: {}",
        d.metering.meters.channel_in[5].peak
    );
    let muted_level = peak(&with_mute[0]);
    // Its strip's lists and delay line as they are at rest: kept when it wakes afresh
    // (a new strip made, and the old one freed, on the clock thread).
    let held = |d: &Desk| {
        (
            d.chans.strips[5].gains.as_ptr(),
            d.chans.strips[5].delay.buf.as_ptr(),
        )
    };
    let at_rest = held(&d);
    let mut s = d.settings().clone();
    for c in &mut s.channels[4..8] {
        c.mute = false;
    }
    d.set(s, false);
    let out = run(&mut d, 50, all);
    assert_eq!(d.resting_banks(), 0);
    assert!(held(&d) == at_rest, "the strip woke in place");
    assert!(
        peak(&out[0]) > muted_level * 1.5,
        "unmuted heard: {} vs {muted_level}",
        peak(&out[0])
    );
}

/// A muted channel that keys another's gate keeps its bank awake: the
/// music still ducks under the muted voice long after the half second a muted bank
/// waits before it rests.
#[test]
fn a_muted_gate_key_keeps_its_bank_awake() {
    let music = |b: usize| sine(300.0, 0.3, b * BLOCK);
    let feed = move |voice: bool| {
        move |b: usize| {
            (0..8)
                .map(|c| match c {
                    0 => music(b),
                    4 if voice => sine(1000.0, 0.3, b * BLOCK),
                    _ => vec![0.0; BLOCK],
                })
                .collect::<Vec<_>>()
        }
    };
    let mut d = Desk::new(8);
    let mut s = d.settings().clone();
    s.channels[0].gate = Gate {
        on: true,
        threshold: -30.0,
        range: 12.0,
        attack: 1.0,
        release: 50.0,
        mode: GateMode::Ducker,
        key: 5,
        ..Default::default()
    };
    for c in &mut s.channels[4..8] {
        c.mute = true;
    }
    d.set(s, false);
    let quiet = peak(&run(&mut d, 60, feed(false))[0]);
    let ducked = peak(&run(&mut d, MUTE_REST as usize + 100, feed(true))[0]);
    assert!(!d.rest.resting[4], "the key's bank stays awake");
    let down = to_db(quiet) - to_db(ducked);
    assert!(
        (down - 12.0).abs() < 1.0,
        "still ducked by its range past the mute rest: {down}"
    );
}

/// A channel muted while its bank rests silent: its sound coming soon after doesn't slip
/// through on waking (gains frozen at rest), and its input is metered (review 2026-11-08).
#[test]
fn a_channel_muted_at_rest_stays_muted() {
    let mut d = Desk::new(8);
    let tone_on = |chans: &'static [usize]| {
        move |b: usize| {
            (0..8)
                .map(|c| {
                    if chans.contains(&c) {
                        sine(1000.0, 0.5, b * BLOCK)
                    } else {
                        vec![0.0; BLOCK]
                    }
                })
                .collect::<Vec<_>>()
        }
    };
    run(&mut d, REST_AFTER as usize + 50, tone_on(&[]));
    assert_eq!(d.resting_banks(), 2, "a silent desk rests");
    let mut s = d.settings().clone();
    s.channels[5].mute = true;
    d.set(s, false);
    run(&mut d, 2, tone_on(&[]));
    // Its sound comes 4 ms after the mute (well within MUTE_REST): nothing of it out.
    let out = run(&mut d, 3, tone_on(&[5]));
    assert!(
        peak(&out[0]) < 1e-4,
        "muted channel heard: {}",
        peak(&out[0])
    );
    // Again at rest, silent; muted (channel 7) and kept silent past MUTE_REST, so the
    // bank never wakes; then its sound: still at rest, its input metered.
    let mut s = d.settings().clone();
    s.channels[5].mute = false;
    d.set(s, false);
    run(&mut d, REST_AFTER as usize + 50, tone_on(&[]));
    assert_eq!(d.resting_banks(), 2);
    let mut s = d.settings().clone();
    s.channels[6].mute = true;
    d.set(s, false);
    run(&mut d, MUTE_REST as usize + 20, tone_on(&[]));
    run(&mut d, 20, tone_on(&[6]));
    assert_eq!(
        d.resting_banks(),
        2,
        "a muted channel's sound doesn't wake its bank"
    );
    assert!(
        d.metering.meters.channel_in[6].peak > 0.1,
        "input metered: {}",
        d.metering.meters.channel_in[6].peak
    );
}

/// A 32-channel desk, tones on 1–4, 5–8 silent and resting; channel 6 muted;
/// then sound into channel 6: nothing of it on main.
#[test]
fn lab_445c_muted_channel_into_a_resting_bank() {
    let mut d = Desk::new(32);
    let feed = |with6: bool| {
        move |b: usize| {
            (0..32)
                .map(|c| {
                    if c < 4 {
                        sine(300.0 + 50.0 * c as f32, 0.25, b * BLOCK)
                    } else if c == 5 && with6 {
                        sine(500.0, 0.5, b * BLOCK)
                    } else {
                        vec![0.0; BLOCK]
                    }
                })
                .collect::<Vec<_>>()
        }
    };
    run(&mut d, REST_AFTER as usize + 50, feed(false));
    assert!(d.rest.resting[5], "channels 5–8 rest");
    let before = run(&mut d, 20, feed(false));
    let mut s = d.settings().clone();
    s.channels[5].mute = true;
    d.set(s, false);
    run(&mut d, MUTE_REST as usize + 20, feed(false));
    let out = run(&mut d, 200, feed(true));
    let (a, b) = (peak(&before[0]), peak(&out[0]));
    assert!(
        (b - a).abs() < 0.02,
        "main grew from {a} to {b}: the muted channel is heard"
    );
}

/// 64-sample blocks: the same levels as 96, its buffers and rest
/// counters by its own block; an unknown size is taken as the default.
#[test]
fn a_desk_runs_every_block_size() {
    for bs in BLOCKS {
        let mut d = Desk::with_block(4, 4, OUTPUTS, bs);
        assert_eq!(d.block(), bs);
        assert_eq!(d.rest_after, (10.0 * d.rate()) as u32 / bs as u32);
        let sine = |b: usize| {
            (0..bs)
                .map(|i| {
                    0.5 * (2.0 * std::f32::consts::PI * 1000.0 * (b * bs + i) as f32 / DEFAULT_RATE)
                        .sin()
                })
                .collect::<Vec<f32>>()
        };
        let mut out = vec![vec![0.0; bs]; OUTPUTS];
        // 100 ms of tone, whatever the block.
        for b in 0..4800 / bs {
            d.process(&[sine(b)], &mut out);
        }
        assert_eq!(out[0].len(), bs);
        // Centre pan: −3 dB each side, at every block size.
        let l = to_db(peak(&out[0])) - to_db(0.5);
        assert!((l + 3.0).abs() < 0.3, "{bs}: {l}");
    }
    // Not one of them (96 was the default before 2026-11-08): this machine's default.
    assert_eq!(Desk::with_block(2, 2, OUTPUTS, 96).block(), default_block());
    assert_eq!(
        Desk::with_block(2, 2, OUTPUTS, 100).block(),
        default_block()
    );
}

/// At 32 samples a block, a mute takes about 2 ms, not one block's 0.67 ms (a bug run,
/// 3-3b): the first block after it still carries most of the sound, and by about the
/// fourth it is gone.
#[test]
fn a_mute_at_block_32_ramps_over_about_two_ms() {
    let mut d = Desk::with_block(1, 1, OUTPUTS, 32);
    let dc = |_: usize| vec![vec![0.5f32; 32]];
    let mut out = vec![vec![0.0; 32]; OUTPUTS];
    for _ in 0..200 {
        d.process(&dc(0), &mut out);
    }
    let before = out[0][31].abs();
    assert!(before > 0.1, "{before}");
    let mut s = d.settings().clone();
    s.channels[0].mute = true;
    d.set(s, false);
    d.process(&dc(0), &mut out);
    let after_one = out[0][31].abs();
    assert!(
        after_one > before * 0.5,
        "one block in: {after_one} of {before}"
    );
    for _ in 0..6 {
        d.process(&dc(0), &mut out);
    }
    assert!(out[0][31].abs() < before * 0.05, "{}", out[0][31]);
}

/// A delay's new length crossfades from the old: a steady signal stays steady when a
/// channel's line-up grows by noise suppression's 20 ms or shrinks back (a bug
/// round: a 20 ms gap of silence, then a skip, on every channel).
#[test]
fn a_delay_change_has_no_gap_or_jump() {
    let mut d = super::super::Delay::new(48_000);
    let mut block = [1.0f32; 64];
    for _ in 0..40 {
        block.fill(1.0);
        d.run(&mut block, 0);
    }
    for len in [idn_dsp::denoise::LATENCY, 0, 480, idn_dsp::denoise::LATENCY] {
        for _ in 0..4 {
            block.fill(1.0);
            d.run(&mut block, len);
            assert!(
                block.iter().all(|v| (v - 1.0).abs() < 1e-6),
                "len {len}: {block:?}"
            );
        }
    }
    // An impulse comes out the new length late once the fade is over.
    let mut d = super::super::Delay::new(48_000);
    let mut x = vec![0.0f32; 4096];
    d.run(&mut x[..256], 100);
    x.fill(0.0);
    x[0] = 1.0;
    d.run(&mut x, 100);
    assert_eq!(x.iter().position(|v| *v == 1.0), Some(100));
}

/// A delay line with its room made ahead (at set-up, or mid-run where a setting asks for
/// it), or restarted, plays exactly what one grown as it goes plays, sample for sample;
/// with its room made it makes nothing more.
#[test]
fn a_delay_with_room_made_ahead_plays_the_same() {
    use super::super::Delay;
    // Lengths growing past the ring's first size and back; no two samples alike.
    let lens = [0usize, 300, 2000, 5000, 100, 4000, 9000, 0, 9000];
    let play = |d: &mut Delay, reserve_at: Option<usize>| {
        let mut out = Vec::new();
        let mut t = 0usize;
        for (k, &len) in lens.iter().enumerate() {
            if reserve_at == Some(k) {
                d.reserve(9000);
            }
            for _ in 0..40 {
                let mut x: Vec<f32> = (t..t + 128)
                    .map(|i| (i as f32 * 0.37).sin() + i as f32 * 1e-4)
                    .collect();
                t += 128;
                d.run(&mut x, len);
                out.extend_from_slice(&x);
            }
        }
        out
    };
    let same = |a: &[f32], b: &[f32]| {
        assert_eq!(a.len(), b.len());
        let at = a
            .iter()
            .zip(b)
            .position(|(x, y)| x.to_bits() != y.to_bits());
        assert_eq!(at, None, "the first sample that differs");
    };
    let grown = play(&mut Delay::new(48_000), None);
    same(&grown, &play(&mut Delay::with_room(48_000, 9000), None));
    same(&grown, &play(&mut Delay::new(48_000), Some(3)));
    same(&grown, &play(&mut Delay::with_room(48_000, 0), Some(6)));
    // Restarted: as a new one, in the same ring.
    let mut d = Delay::with_room(48_000, 9000);
    play(&mut d, None);
    let ring = (d.buf.as_ptr(), d.buf.len());
    d.restart();
    same(&grown, &play(&mut d, None));
    assert!((d.buf.as_ptr(), d.buf.len()) == ring, "nothing made");
}

/// A delay line plays and keeps the same samples at no length (where the sound is only
/// kept) as sample by sample: against the whole sound so far, with delays that come, change
/// and go, blocks of several lengths, and the ring gone round many times.
#[test]
fn a_delay_line_at_no_length_keeps_its_sound() {
    let hz = 48_000;
    let mut d = super::super::Delay::with_room(hz, 0);
    let fade_len = d.fade_len();
    let mut heard: Vec<f32> = Vec::new();
    let (mut len, mut from, mut fade) = (0usize, 0usize, 0usize);
    for b in 0..400usize {
        // Mostly none; a delay now and then, two at once in the fade of the one before.
        let want = match b % 40 {
            17..=20 => 300,
            21 => 900,
            30 => 1,
            _ => 0,
        };
        let n = [64, 96, 1, 441, 1024, 1500][b % 6];
        let x: Vec<f32> = (0..n)
            .map(|k| ((heard.len() + k) as f32 * 0.37).sin())
            .collect();
        if want != len {
            (from, len, fade) = (len, want, fade_len);
        }
        let mut expect = Vec::with_capacity(n);
        for &v in &x {
            heard.push(v);
            let back = |by: usize| heard.len().checked_sub(by + 1).map_or(0.0, |i| heard[i]);
            expect.push(if fade > 0 {
                let t = (fade_len - fade) as f32 / fade_len as f32;
                fade -= 1;
                back(from) + (back(len) - back(from)) * t
            } else {
                back(len)
            });
        }
        let mut y = x;
        d.run(&mut y, want);
        assert_eq!(y, expect, "block {b}");
    }
}
