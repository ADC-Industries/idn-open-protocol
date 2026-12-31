//! Changes as events on the sample timeline: the sample they begin at, the same sound at any
//! block size, those that wait, no click.

use super::*;

/// A change of the settings: the sample it begins at, whether it is slow, what it does.
type Change<'a> = (i64, bool, &'a dyn Fn(&mut Settings));

/// `change` made on what is said of the settings, as a command does, at sample `at`.
fn change(d: &mut Desk, at: Option<i64>, slow: bool, change: &dyn Fn(&mut Settings)) {
    let (n, outputs) = d.shape();
    let mut s = (*d.said().settings()).clone();
    change(&mut s);
    let s = Arc::new(s.normalised(n, outputs));
    drop(d.set_shared_at(at, s, slow, Prepared::default(), &mut Room::default()));
}

/// Four channels, each with sound of its own, and every bus on its own output.
fn desk(block: usize) -> Desk {
    let mut d = Desk::with_block(4, 4, OUTPUTS, block);
    let mut s = plain(&d);
    s.channels[1].pan = 0.3;
    s.channels[2].link = true;
    d.set(s, false);
    d
}

/// Input `ch` at sample `n`: a whole part of nothing, never exactly silent.
fn sound(ch: usize, n: usize) -> f32 {
    0.3 * (0.013 * (ch + 1) as f32 * n as f32 + 0.5).sin() + 0.1
}

/// `samples` samples of `d`, `input` in; each output in one piece.
fn play(d: &mut Desk, samples: usize, input: impl Fn(usize, usize) -> f32) -> Vec<Vec<f32>> {
    let block = d.block();
    let mut out = vec![vec![0.0; block]; OUTPUTS];
    let mut all = vec![Vec::new(); OUTPUTS];
    for b in 0..samples / block {
        let x: Vec<Vec<f32>> = (0..4)
            .map(|ch| (0..block).map(|k| input(ch, b * block + k)).collect())
            .collect();
        d.process(&x, &mut out);
        for (a, o) in all.iter_mut().zip(&out) {
            a.extend_from_slice(o);
        }
    }
    all
}

/// The first sample at which two sounds differ.
fn parts_at(a: &[f32], b: &[f32]) -> Option<usize> {
    a.iter().zip(b).position(|(a, b)| a != b)
}

/// The same changes on the same input give the same sound to the last bit at every block
/// size: faders, mutes, pans, sends, trims, groups, a matrix mix, an FX return, talkback, dim
/// and mono; several in one block, a mute by hand inside a recall's fade.
#[test]
fn the_same_changes_sound_the_same_at_every_block_size() {
    let on = |level: f32| SendTo {
        on: true,
        level,
        ..Default::default()
    };
    let changes: [Change; 10] = [
        (5, false, &|s| s.channels[0].fader = -9.0),
        (300, false, &|s| s.channels[1].mute = true),
        (301, false, &|s| s.channels[0].pan = 0.5),
        (330, false, &|s| {
            s.channels[0].sends[0] = on(-3.0);
            s.channels[2].groups[1] = true;
            s.channels[2].trim = 4.0;
        }),
        (1000, true, &|s| {
            for c in &mut s.channels {
                (c.fader, c.mute) = (-20.0, false);
                c.fx_sends[0] = on(0.0);
            }
            s.main.fader = -4.0;
            s.matrix[0].sources[0] = on(-2.0);
            s.fx[0].aux_sends[1] = on(-1.0);
        }),
        (1777, false, &|s| s.channels[1].mute = true),
        (2111, false, &|s| {
            (s.main.dim, s.main.mono) = (true, true);
        }),
        (2112, false, &|s| {
            s.talkback = Talkback {
                channel: 4,
                on: true,
                level: -6.0,
                aux: (0..AUX).map(|k| k == 2).collect(),
                dim_main: -5.0,
                ..Default::default()
            };
        }),
        (3000, false, &|s| s.groups[1].to_main = false),
        (3001, false, &|s| s.talkback.on = false),
    ];
    let play_at = |block: usize| {
        let mut d = desk(block);
        for (at, slow, f) in &changes {
            change(&mut d, Some(*at), *slow, *f);
        }
        play(&mut d, 16_384, sound)
    };
    let at_32 = play_at(32);
    assert!(peak(&at_32[0]) > 0.05 && peak(&at_32[4]) > 0.0);
    for block in [64, 128, 256] {
        for (o, (a, b)) in at_32.iter().zip(&play_at(block)).enumerate() {
            assert_eq!(parts_at(a, b), None, "output {o}, blocks of {block}");
        }
    }
}

/// A change begins to be heard at exactly its sample, wherever in a block that is, and one
/// that names none, or one gone by, at the next block's first.
#[test]
fn a_change_begins_at_exactly_its_sample() {
    let fader = |s: &mut Settings| s.channels[0].fader = -12.0;
    for block in BLOCKS {
        let as_it_was = play(&mut desk(block), 1024, sound);
        for at in [1, 31, 256, 299, 511] {
            let mut d = desk(block);
            change(&mut d, Some(at), false, &fader);
            let out = play(&mut d, 1024, sound);
            assert_eq!(parts_at(&out[0], &as_it_was[0]), Some(at as usize));
        }
        for at in [None, Some(3)] {
            let mut d = desk(block);
            let before = play(&mut d, 512, sound);
            assert_eq!(d.next_sample(), 512);
            change(&mut d, at, false, &fader);
            let out = play(&mut d, 512, |ch, n| sound(ch, 512 + n));
            assert_eq!(parts_at(&before[0], &as_it_was[0]), None);
            assert_eq!(parts_at(&out[0], &as_it_was[0][512..]), Some(0));
        }
    }
}

/// All a scene changes begins at one sample: every channel's fader and sends, the buses'.
#[test]
fn a_scene_begins_at_one_sample() {
    let scene = |s: &mut Settings| {
        for (i, c) in s.channels.iter_mut().enumerate() {
            c.fader = -5.0 * (i + 1) as f32;
        }
        for b in &mut s.aux {
            b.fader = -8.0;
        }
    };
    let desk = || {
        let mut d = desk(128);
        change(&mut d, None, false, &|s| {
            for c in &mut s.channels {
                c.link = false;
                for sd in &mut c.sends {
                    (sd.on, sd.pre) = (true, Some(true));
                }
            }
            // The channels after their faders on the first outputs, then the aux buses.
            for (i, o) in s.outputs.iter_mut().enumerate().take(4 + AUX) {
                *o = if i < 4 {
                    format!("post:{}", i + 1)
                } else {
                    format!("bus:{}", 2 * (i - 4) + 2)
                };
            }
        });
        d
    };
    let level = |_: usize, _: usize| 0.25;
    let as_it_was = play(&mut desk(), 1024, level);
    let mut d = desk();
    change(&mut d, Some(333), true, &scene);
    let out = play(&mut d, 1024, level);
    for (o, (a, b)) in out.iter().zip(&as_it_was).enumerate().take(4 + AUX) {
        assert_eq!(parts_at(a, b), Some(333), "output {o}");
    }
}

/// A mute takes the desk's `level_ramp_ms`, 2 ms unless set, at every block size: no sample
/// steps by more than its share, and it is silent after.
#[test]
fn a_mute_never_steps() {
    for block in BLOCKS {
        for (ms, samples) in [(None, 96), (Some(10.0), 480)] {
            let mut d = desk(block);
            if let Some(ms) = ms {
                change(&mut d, None, false, &|s| s.level_ramp_ms = ms);
            }
            for i in 1..4 {
                change(&mut d, None, false, &|s| s.channels[i].main = false);
            }
            change(&mut d, Some(1000), false, &|s| s.channels[0].mute = true);
            let left = &play(&mut d, 2048, |_, _| 0.5)[0];
            assert!((left[999] - 0.5).abs() < 1e-6, "{}", left[999]);
            let step = left[999..]
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0, f32::max);
            assert!(step <= 0.5 / samples as f32 * 1.01, "{block}: {step}");
            assert!(left[1000 + samples - 2] > 0.0);
            assert!(left[1000 + samples - 1..].iter().all(|&v| v == 0.0));
        }
    }
}

/// With no change every sample is what it was: a level that stands is that level, and what the
/// desk works out once a block (audio follows video here) goes straight across the block.
#[test]
fn without_a_change_levels_are_as_they_were() {
    let mut d = Desk::new(1);
    let mut s = plain(&d);
    s.afv = Afv {
        on: true,
        switcher: "HOST (Switcher)".into(),
        off: -144.0,
        fade: 40.0,
    };
    s.channels[0].follows = "Cam 1".into();
    s.channels[0].fader = -7.0;
    d.set(s, false);
    d.set_on_air(Some(["Cam 1".to_owned()].into()));
    let _ = run(&mut d, 4, |b| vec![sine(500.0, 0.5, b * BLOCK)]);
    d.set_on_air(Some(["Cam 2".to_owned()].into()));
    let mut before = db(-7.0);
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    for b in 4..30 {
        let x = sine(500.0, 0.5, b * BLOCK);
        d.process(std::slice::from_ref(&x), &mut out);
        let auto = d.meters().channel_auto[0];
        let want = db((-7.0 + auto).max(-144.0));
        let step = (want - before) / BLOCK as f32;
        for (k, (&o, &x)) in out[0].iter().zip(&x).enumerate() {
            let gain = if want == before {
                want
            } else {
                before + step * (k + 1) as f32
            };
            assert_eq!(o, x * gain, "block {b}, sample {k}");
        }
        before = want;
    }
    assert!(before < 1e-6, "{before}");
}

/// A change that waits is in what is said of the settings at once, so the next is made on
/// top of it. One that begins later leaves it be; one that begins sooner, with it not given
/// again after it, has it in it.
#[test]
fn a_waiting_change_is_never_lost() {
    let mut d = desk(128);
    let fader = |d: &Desk, ch: usize| d.settings().channels[ch].fader;
    change(&mut d, Some(400), false, &|s| s.channels[0].fader = -10.0);
    assert_eq!(d.said().settings().channels[0].fader, -10.0);
    assert_eq!(fader(&d, 0), 0.0, "it waits");
    change(&mut d, Some(900), false, &|s| s.channels[1].fader = -11.0);
    let _ = play(&mut d, 512, sound);
    assert_eq!((fader(&d, 0), fader(&d, 1)), (-10.0, 0.0));
    assert_eq!(d.said().settings().channels[1].fader, -11.0);
    // At once: with the one that waited in it.
    change(&mut d, None, false, &|s| s.channels[2].fader = -12.0);
    assert_eq!([0, 1, 2].map(|ch| fader(&d, ch)), [-10.0, -11.0, -12.0]);
    let _ = play(&mut d, 1024, sound);
    assert_eq!([0, 1, 2].map(|ch| fader(&d, ch)), [-10.0, -11.0, -12.0]);
}

/// Those that wait on `d` given again with `f` in each, as whoever makes a change does.
fn with_those_after(d: &Desk, at: Option<i64>, f: &dyn Fn(&mut Settings)) -> Room {
    let mut timeline = Timeline::default();
    d.timeline_into(&mut timeline);
    let mut room = Room::default();
    for l in timeline.waiting {
        if at.is_none_or(|n| l.at > n) {
            let mut s = (*l.s).clone();
            f(&mut s);
            let s = Arc::new(s);
            room.then(Later { s, ..l }, Prepared::default());
        }
    }
    room
}

/// A change made at once, or for a sooner sample, while others wait: it begins at its own,
/// and they at theirs, to the sample; what is said has all of them from the first.
#[test]
fn a_sooner_change_leaves_those_waiting_to_their_samples() {
    for (block, at) in [(32, None), (128, None), (128, Some(-56)), (256, Some(134))] {
        let mut d = desk(block);
        // (Each heard on its own output.)
        for ch in 0..3 {
            change(&mut d, None, false, &move |s| {
                s.outputs[ch] = format!("post:{}", ch + 1);
                s.channels[2].link = false;
            });
        }
        // (Each level arrived; samples are counted from here.)
        let before = play(&mut d, 2048, |_, _| 0.25);
        let at = at.map(|n: i64| 2048 + n);
        change(&mut d, Some(2048 + 444), false, &|s| {
            s.channels[0].fader = -10.0
        });
        change(&mut d, Some(2048 + 644), false, &|s| {
            s.channels[1].fader = -11.0
        });
        let new = |s: &mut Settings| s.channels[2].fader = -12.0;
        let mut room = with_those_after(&d, at, &new);
        let mut s = d.settings().clone();
        new(&mut s);
        let made = Prepared::default();
        drop(d.set_shared_at(at, Arc::new(s), false, made, &mut room));
        let said = d.said().settings();
        assert_eq!(
            [0, 1, 2].map(|ch| said.channels[ch].fader),
            [-10.0, -11.0, -12.0]
        );
        let out = play(&mut d, 1024, |_, _| 0.25);
        let moves = |o: usize| out[o].windows(2).position(|w| w[0] != w[1]).map(|k| k + 1);
        assert_eq!(moves(0), Some(444), "blocks of {block}, at {at:?}");
        assert_eq!(moves(1), Some(644), "blocks of {block}, at {at:?}");
        // (One gone by: as at once, with the first sample.)
        let level = before[2].last();
        let begins = out[2].iter().position(|v| Some(v) != level);
        let want = at.map_or(0, |n| (n - 2048).max(0)) as usize;
        assert_eq!(begins, Some(want), "blocks of {block}, at {at:?}");
        assert!(Arc::ptr_eq(&d.said().settings(), &d.settings_arc()));
    }
}

/// The samples of those given again may go by while the change is on its way: the last of
/// them is in force at once then, with the change in it, and the others wait on.
#[test]
fn one_whose_sample_went_by_on_the_way_is_in_force() {
    let mut d = desk(128);
    change(&mut d, None, false, &|s| s.channels[2].link = false);
    let fader = |ch: usize, to: f32| move |s: &mut Settings| s.channels[ch].fader = to;
    for (at, ch) in [(50, 0), (100, 1), (600, 3)] {
        change(&mut d, Some(at), false, &fader(ch, -9.0));
    }
    let new = fader(2, -12.0);
    let mut room = with_those_after(&d, None, &new);
    let mut s = d.settings().clone();
    new(&mut s);
    let _ = play(&mut d, 256, sound);
    drop(d.set_shared_at(None, Arc::new(s), false, Prepared::default(), &mut room));
    let faders = |s: &Settings| [0, 1, 2, 3].map(|ch| s.channels[ch].fader);
    assert_eq!(faders(d.settings()), [-9.0, -9.0, -12.0, 0.0]);
    let _ = play(&mut d, 512, sound);
    assert_eq!(faders(d.settings()), [-9.0, -9.0, -12.0, -9.0]);
}

/// All places taken and a change for a sample among those that wait: it comes with the next
/// after it, later than asked, and none is in force before its sample.
#[test]
fn with_no_place_left_a_change_between_comes_with_the_next() {
    let mut d = desk(32);
    for k in 0..EVENTS as i64 {
        let fader = -(k as f32) - 1.0;
        change(&mut d, Some(100 * (k + 1)), false, &move |s| {
            s.channels[0].fader = fader;
        });
    }
    let at = Some(250);
    let new = |s: &mut Settings| s.main.fader = -5.0;
    let mut room = with_those_after(&d, at, &new);
    let s = Arc::new(d.settings().clone());
    drop(d.set_shared_at(at, s, false, Prepared::default(), &mut room));
    let _ = play(&mut d, 288, sound);
    let faders = |d: &Desk| (d.settings().channels[0].fader, d.settings().main.fader);
    assert_eq!(faders(&d), (-2.0, 0.0));
    let _ = play(&mut d, 32, sound);
    assert_eq!(faders(&d), (-3.0, -5.0));
    let _ = play(&mut d, 1600, sound);
    assert_eq!(faders(&d), (-(EVENTS as f32), -5.0));
}

/// More changes than there are places: the newest takes the last one's, with its values; each
/// is in force in the end, and the places are those made with the desk.
#[test]
fn with_no_place_left_the_newest_takes_the_last() {
    let mut d = desk(32);
    let many = EVENTS as i64 + 5;
    for k in 0..many {
        let fader = -(k as f32) - 1.0;
        change(&mut d, Some(100 + 10 * k), false, &move |s| {
            s.channels[k as usize % 4].fader = fader;
        });
    }
    let faders = |s: &Settings| [0, 1, 2, 3].map(|ch| s.channels[ch].fader);
    let newest = faders(&d.said().settings());
    assert_eq!(newest.iter().copied().fold(0.0, f32::min), -(many as f32));
    let _ = play(&mut d, 1024, sound);
    assert_eq!(faders(d.settings()), newest);
    assert!(Arc::ptr_eq(&d.said().settings(), &d.settings_arc()));
}

/// Numbers that go back (another clock) leave no change waiting for a time that never comes.
#[test]
fn a_change_does_not_wait_for_numbers_that_went_back() {
    let mut d = desk(128);
    d.begins_at(1_000_000);
    change(&mut d, Some(1_000_500), false, &|s| s.main.fader = -3.0);
    d.begins_at(2_000);
    let _ = play(&mut d, 128, sound);
    assert_eq!(d.settings().main.fader, -3.0);
    assert_eq!(d.next_sample(), 2_128);
}

/// A level changed while its bank rests is there when the bank wakes: its first sound is at the
/// new level from its first sample.
#[test]
fn a_level_changed_at_rest_is_there_on_waking() {
    let mut d = desk(BLOCK);
    let _ = run(&mut d, REST_AFTER as usize + 50, |_| {
        vec![vec![0.0; BLOCK]; 4]
    });
    assert_eq!(d.resting_banks(), 1);
    change(&mut d, None, false, &|s| {
        s.channels[0].fader = -6.0;
        s.channels[0].trim = -6.0;
    });
    let _ = play(&mut d, 1024, |_, _| 0.0);
    let out = play(&mut d, 128, |ch, _| if ch == 0 { 0.5 } else { 0.0 });
    let want = 0.5 * db(-6.0) * db(-6.0);
    for v in &out[0] {
        assert!((v - want).abs() < 1e-6, "{v} for {want}");
    }
}
