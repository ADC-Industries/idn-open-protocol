//! Feedback detection's tests: synthetic signals through a bus's analysis (a growing tone
//! is a ring, music, noise and speech-like sound are not), the notches on a desk's bus.

use super::*;
use crate::desk::{BLOCK, OUTPUTS, SendTo};
use crate::dsp::to_db;
use std::f64::consts::TAU;

const RATE: u32 = 48_000;

/// A repeatable noise source (xorshift), uniform in −1…1.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0
    }
}

/// `x` scaled to `rms_db` dBFS RMS.
fn scaled(mut x: Vec<f32>, rms_db: f32) -> Vec<f32> {
    let rms = (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt();
    let g = db(rms_db) / rms.max(1e-12);
    for v in &mut x {
        *v *= g;
    }
    x
}

/// Pink noise (white noise through a −3 dB an octave filter), `secs` long, at `rms_db`
/// dBFS RMS.
fn pink(secs: f64, rms_db: f32, seed: u64) -> Vec<f32> {
    let n = (secs * f64::from(RATE)) as usize;
    let mut w = Noise(seed);
    let mut b = [0f32; 7];
    let x = (0..n)
        .map(|_| {
            let white = w.next();
            b[0] = 0.99886 * b[0] + white * 0.055_517_9;
            b[1] = 0.99332 * b[1] + white * 0.075_075_9;
            b[2] = 0.969 * b[2] + white * 0.153_852;
            b[3] = 0.8665 * b[3] + white * 0.310_485_6;
            b[4] = 0.55 * b[4] + white * 0.532_952_2;
            b[5] = -0.7616 * b[5] - white * 0.016_898;
            let p = b.iter().sum::<f32>() + white * 0.5362;
            b[6] = white * 0.115_926;
            p
        })
        .collect();
    scaled(x, rms_db)
}

/// `x` with a sine at `hz` added, its level at time t (s) `level(t)` dBFS.
fn with_tone(mut x: Vec<f32>, hz: f64, level: impl Fn(f64) -> f32) -> Vec<f32> {
    for (i, v) in x.iter_mut().enumerate() {
        let t = i as f64 / f64::from(RATE);
        *v += db(level(t)) * (TAU * hz * t).sin() as f32;
    }
    x
}

/// Notes (Hz) each with `partials` partials at 1/h of its level, together `peak_db` dBFS
/// at their loudest, shaped by `envelope(t)` (0–1), `secs` long.
fn notes(
    freqs: &[f64],
    partials: usize,
    secs: f64,
    peak_db: f32,
    envelope: impl Fn(f64) -> f64,
) -> Vec<f32> {
    let n = (secs * f64::from(RATE)) as usize;
    let x: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f64 / f64::from(RATE);
            let mut v = 0.0;
            for (j, f) in freqs.iter().enumerate() {
                for h in 1..=partials {
                    // (Each partial its own phase, as an instrument's are.)
                    let phase = 0.7 * (j * 7 + h) as f64;
                    v += (TAU * f * h as f64 * t + phase).sin() / h as f64;
                }
            }
            (v * envelope(t)) as f32
        })
        .collect();
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    x.into_iter().map(|v| v / peak * db(peak_db)).collect()
}

fn mixed(a: Vec<f32>, b: &[f32]) -> Vec<f32> {
    a.into_iter().zip(b).map(|(x, y)| x + y).collect()
}

/// `x` through one bus's analysis frame by frame, as the desk's thread runs it (a frame
/// every half frame): each change with when it was said (s), and the analysis after.
fn analyse(x: &[f32], t: &FeedbackSettings, mode: FeedbackMode) -> (Vec<(f32, Change)>, Detector) {
    let (n, hop) = (frame_len(RATE), hop(RATE));
    let tm = Timing::new(t, RATE);
    let mut an = Analyser::new(RATE);
    let mut det = Detector::default();
    let (mut out, mut one) = (Vec::new(), Vec::new());
    let mut end = n;
    while end <= x.len() {
        let peaks = an.peaks(&x[end - n..end], t);
        det.frame(peaks, t, &tm, mode, &mut one);
        out.extend(one.drain(..).map(|c| (end as f32 / RATE as f32, c)));
        end += hop;
    }
    (out, det)
}

/// The rings found: (when, Hz, notch depth).
fn rings(changes: &[(f32, Change)]) -> Vec<(f32, f32, Option<f32>)> {
    changes
        .iter()
        .filter_map(|(when, c)| match c {
            Change::Ring { hz, notch_db, .. } => Some((*when, *hz, *notch_db)),
            Change::Over { .. } => None,
        })
        .collect()
}

/// A pure tone growing 20 dB a second from −50 dBFS over pink noise at −40 dBFS (a
/// monitor bus starting to ring) is found within a second, within 1 % of its frequency,
/// and only it; in detect mode nothing is notched.
#[test]
fn a_growing_tone_is_found_at_its_frequency_within_a_second() {
    let x = with_tone(pink(3.0, -40.0, 1), 2500.0, |t| {
        (-50.0 + 20.0 * t as f32).min(-6.0)
    });
    let (changes, det) = analyse(&x, &FeedbackSettings::default(), FeedbackMode::Detect);
    let found = rings(&changes);
    assert!(!found.is_empty(), "nothing found: {changes:?}");
    let (when, hz, notch) = found[0];
    assert!(when <= 1.0, "found after {when} s");
    assert!((hz - 2500.0).abs() / 2500.0 < 0.01, "at {hz} Hz");
    assert_eq!(notch, None, "detect mode notches nothing");
    assert!(
        found.iter().all(|r| (r.1 - 2500.0).abs() / 2500.0 < 0.01),
        "another ring: {found:?}"
    );
    assert_eq!(det.rings().count(), 1);
    assert_eq!(det.notches().count(), 0);
}

/// The same at a low frequency (a lapel microphone's boom) and a high one.
#[test]
fn growing_tones_low_and_high_are_found() {
    for hz in [150.0, 6300.0] {
        let x = with_tone(pink(3.0, -40.0, 2), hz, |t| {
            (-50.0 + 20.0 * t as f32).min(-6.0)
        });
        let (changes, _) = analyse(&x, &FeedbackSettings::default(), FeedbackMode::Detect);
        let found = rings(&changes);
        assert!(!found.is_empty(), "{hz} Hz: nothing found: {changes:?}");
        let (when, got, _) = found[0];
        assert!(when <= 1.5, "{hz} Hz: found after {when} s");
        assert!(
            (f64::from(got) - hz).abs() / hz < 0.02,
            "{hz} Hz: found at {got} Hz"
        );
    }
}

/// A sustained chord (A, C♯, E, each with six partials, equal-tempered: some partials
/// beat) is music, not feedback.
#[test]
fn a_sustained_chord_is_not_feedback() {
    let chord = notes(&[220.0, 277.18, 329.63], 6, 4.0, -12.0, |t| {
        (t / 0.03).min(1.0)
    });
    let x = mixed(pink(4.0, -60.0, 3), &chord);
    let (changes, _) = analyse(&x, &FeedbackSettings::default(), FeedbackMode::Detect);
    assert!(rings(&changes).is_empty(), "{changes:?}");
}

/// A note with its partials swelling 20 dB a second (as a ring grows) is still a note:
/// each peak has its family around it.
#[test]
fn a_swelling_note_with_partials_is_not_feedback() {
    let note = notes(&[220.0], 8, 3.0, -10.0, |t| {
        f64::from(db((-40.0 + 20.0 * t as f32).min(0.0)))
    });
    let x = mixed(pink(3.0, -60.0, 4), &note);
    let (changes, _) = analyse(&x, &FeedbackSettings::default(), FeedbackMode::Detect);
    assert!(rings(&changes).is_empty(), "{changes:?}");
}

/// Pink noise is not feedback.
#[test]
fn pink_noise_is_not_feedback() {
    let x = pink(4.0, -20.0, 5);
    let (changes, _) = analyse(&x, &FeedbackSettings::default(), FeedbackMode::Detect);
    assert!(rings(&changes).is_empty(), "{changes:?}");
}

/// Speech-like sound (noise in syllables, four a second, rising and falling) is not
/// feedback.
#[test]
fn speech_like_noise_is_not_feedback() {
    let x: Vec<f32> = pink(4.0, -20.0, 6)
        .into_iter()
        .enumerate()
        .map(|(i, v)| {
            let t = i as f64 / f64::from(RATE);
            let syllable = (0.5 - 0.5 * (TAU * 4.0 * t).cos()).powi(2);
            v * syllable as f32
        })
        .collect();
    let (changes, _) = analyse(&x, &FeedbackSettings::default(), FeedbackMode::Detect);
    assert!(rings(&changes).is_empty(), "{changes:?}");
}

/// A steady tone switched on (a test tone) doesn't grow: not feedback, though the first
/// frames that hear it read it rising.
#[test]
fn a_steady_tone_switched_on_is_not_feedback() {
    let x = with_tone(pink(3.0, -50.0, 7), 1000.0, |t| {
        if t < 0.5 { -144.0 } else { -20.0 }
    });
    let (changes, _) = analyse(&x, &FeedbackSettings::default(), FeedbackMode::Detect);
    assert!(rings(&changes).is_empty(), "{changes:?}");
}

/// In notch mode a ring found gets a notch of the set depth at its frequency; when it
/// stops, the ring is over after the release and the notch stays (no hold); clearing
/// lets it go.
#[test]
fn a_ring_gets_a_notch_kept_until_cleared() {
    let t = FeedbackSettings::default();
    let mut x = with_tone(pink(2.0, -40.0, 8), 2500.0, |t| {
        (-50.0 + 20.0 * t as f32).min(-6.0)
    });
    // Then 2 s of the noise alone: the ring has stopped.
    x.extend(pink(2.0, -40.0, 9));
    let (changes, mut det) = analyse(&x, &t, FeedbackMode::Notch);
    let found = rings(&changes);
    assert_eq!(found.len(), 1, "{changes:?}");
    assert_eq!(found[0].2, Some(t.notch_db));
    let over: Vec<_> = changes
        .iter()
        .filter(|(_, c)| matches!(c, Change::Over { .. }))
        .collect();
    assert_eq!(over.len(), 1, "{changes:?}");
    assert!(over[0].0 > 2.0, "over before the ring stopped: {changes:?}");
    assert_eq!(det.rings().count(), 0);
    let notches: Vec<_> = det.notches().collect();
    assert_eq!(notches.len(), 1);
    assert!((notches[0].0 - 2500.0).abs() / 2500.0 < 0.01);
    assert!(notches[0].1 >= t.notch_db);
    let mut out = Vec::new();
    det.clear(&mut out);
    assert!(out.is_empty(), "no ring left to end: {out:?}");
    assert_eq!(det.notches().count(), 0);
    assert!(det.dirty);
}

/// With a hold, a notch whose ring has gone is let go after it.
#[test]
fn a_notch_with_a_hold_is_let_go_after_it() {
    let t = FeedbackSettings {
        notch_hold_s: 1.0,
        ..Default::default()
    };
    let mut x = with_tone(pink(2.0, -40.0, 10), 2500.0, |t| {
        (-50.0 + 20.0 * t as f32).min(-6.0)
    });
    x.extend(pink(3.0, -40.0, 11));
    let (changes, det) = analyse(&x, &t, FeedbackMode::Notch);
    assert_eq!(rings(&changes).len(), 1, "{changes:?}");
    assert_eq!(det.notches().count(), 0, "kept past its hold");
}

/// Clearing a ring still sounding ends it (`over`) and lets its notch go.
#[test]
fn clearing_ends_the_rings_and_lets_the_notches_go() {
    let x = with_tone(pink(2.0, -40.0, 12), 2500.0, |t| {
        (-50.0 + 20.0 * t as f32).min(-6.0)
    });
    let (changes, mut det) = analyse(&x, &FeedbackSettings::default(), FeedbackMode::Notch);
    assert_eq!(rings(&changes).len(), 1, "{changes:?}");
    assert_eq!(det.rings().count(), 1);
    let mut out = Vec::new();
    det.clear(&mut out);
    assert!(
        matches!(out.as_slice(), [Change::Over { hz }] if (hz - 2500.0).abs() < 25.0),
        "{out:?}"
    );
    assert_eq!(det.rings().count(), 0);
    assert_eq!(det.notches().count(), 0);
    assert_eq!(det.targets(), [None; MAX_NOTCHES]);
}

/// A notch cuts a tone at its frequency by its depth, a tone an octave away hardly at
/// all, and glides in and out (no step).
#[test]
fn a_notch_cuts_its_frequency_by_its_depth() {
    let rate = RATE as f32;
    let level = |bank: &mut NotchBank, hz: f64| {
        let mut peak = 0f32;
        let mut buf = vec![0f32; BLOCK];
        for b in 0..200 {
            for (i, v) in buf.iter_mut().enumerate() {
                let t = (b * BLOCK + i) as f64 / f64::from(RATE);
                *v = (TAU * hz * t).sin() as f32;
            }
            let mut right = buf.clone();
            bank.run(rate, &mut buf, &mut right);
            if b >= 150 {
                peak = buf.iter().fold(peak, |m, v| m.max(v.abs()));
            }
        }
        to_db(peak)
    };
    let mut bank = NotchBank::new(rate);
    let mut targets = [None; MAX_NOTCHES];
    targets[2] = Some((2500.0, 12.0));
    bank.set(&targets, 30.0);
    let at = level(&mut bank, 2500.0);
    assert!((at + 12.0).abs() < 1.0, "at its frequency: {at} dB");
    let off = level(&mut bank, 5000.0);
    assert!(off > -0.5, "an octave up: {off} dB");
    assert_eq!(bank.now()[2], (2500.0, 12.0));
    // Glides: one block later it has moved only part of the way out.
    bank.set(&[None; MAX_NOTCHES], 30.0);
    let mut l = vec![0f32; BLOCK];
    let mut r = vec![0f32; BLOCK];
    bank.run(rate, &mut l, &mut r);
    let now = bank.now()[2].1;
    assert!(now > 0.0 && now < 12.0, "after a block: {now} dB");
    let back = level(&mut bank, 2500.0);
    assert!(back.abs() < 0.2, "let go: {back} dB");
}

/// Plays `blocks` blocks of a sine at `hz` (its level at time t (s) `level(t)` dBFS,
/// counted from sample `at`) into channel 1 of `d`, analysing every half frame with `w`
/// when given (as the desk's thread does). The changes found go to `changes`; the peak
/// of output 3 over the last ten blocks, dBFS.
fn play(
    d: &mut Desk,
    mut w: Option<&mut Watch>,
    at: &mut usize,
    blocks: usize,
    hz: f64,
    level: impl Fn(f64) -> f32,
    changes: &mut Vec<(usize, Change)>,
) -> f32 {
    let rate = crate::desk::rate_hz();
    let per_hop = hop(rate) / BLOCK;
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    let mut peak = 0f32;
    for b in 0..blocks {
        let x: Vec<f32> = (0..BLOCK)
            .map(|i| {
                let t = (*at + i) as f64 / f64::from(rate);
                db(level(t)) * (TAU * hz * t).sin() as f32
            })
            .collect();
        d.process(&[x], &mut out);
        *at += BLOCK;
        if b + 10 >= blocks {
            peak = out[2].iter().fold(peak, |m, v| m.max(v.abs()));
        }
        if let Some(w) = w.as_deref_mut()
            && (b + 1) % per_hop == 0
        {
            w.take(d);
            let s = d.settings_arc();
            changes.extend(w.analyse(&s));
            w.apply(d);
        }
    }
    to_db(peak)
}

/// A desk with channel 1 sent at 0 dB to aux 1 (its EQ and the channel's off), aux 1 on
/// output 3 and watched in `mode`.
fn desk_on_aux(mode: FeedbackMode, notch_db: f32) -> Desk {
    let mut d = Desk::new(1);
    let mut s = d.settings().clone();
    s.channels[0].eq_on = false;
    s.channels[0].sends[0] = SendTo {
        on: true,
        level: 0.0,
        ..Default::default()
    };
    s.aux[0].eq_on = false;
    s.aux[0].feedback = mode;
    s.feedback.notch_db = notch_db;
    s.feedback.notch_max_db = notch_db;
    s.outputs[2] = "bus:2".into();
    d.set(s, false);
    d
}

/// On a desk: a tone growing on an aux bus in notch mode is found, notched by the set
/// depth (its level on the bus's output down by about that), and clearing lifts it.
#[test]
fn a_desk_bus_ring_is_notched_by_its_depth_and_cleared() {
    let rate = crate::desk::rate_hz();
    let blocks_s = rate as usize / BLOCK;
    let mut d = desk_on_aux(FeedbackMode::Notch, 12.0);
    let mut w = Watch::new(rate);
    // Grows 20 dB a second from −50 dBFS, held at −10 from 2 s.
    let level = |t: f64| (-50.0 + 20.0 * t as f32).min(-10.0);
    let (mut at, mut changes) = (0, Vec::new());
    let notched = play(
        &mut d,
        Some(&mut w),
        &mut at,
        3 * blocks_s,
        2500.0,
        level,
        &mut changes,
    );
    let found: Vec<_> = changes
        .iter()
        .filter_map(|(k, c)| match c {
            Change::Ring { hz, notch_db, .. } => Some((*k, *hz, *notch_db)),
            Change::Over { .. } => None,
        })
        .collect();
    assert!(!found.is_empty(), "nothing found: {changes:?}");
    assert_eq!(found[0].0, 1, "on aux 1: {found:?}");
    assert!((found[0].1 - 2500.0).abs() / 2500.0 < 0.01, "{found:?}");
    assert_eq!(found[0].2, Some(12.0));
    let playing = d.feedback_notches(1);
    assert!(
        playing
            .iter()
            .any(|(f, cut)| (f - 2500.0).abs() < 25.0 && (cut - 12.0).abs() < 1e-3),
        "{playing:?}"
    );
    let v = w.view(d.settings());
    let aux = v.buses.iter().find(|b| b.strip == 1).expect("aux 1 shown");
    assert_eq!((aux.bus.as_str(), aux.mode), ("aux 1", FeedbackMode::Notch));
    assert_eq!(aux.notches.len(), 1);
    assert_eq!(aux.rings.len(), 1);
    // Cleared: the notch glides out, the tone back at its level (12 dB up).
    let ended = w.clear(Some(1));
    assert!(
        matches!(ended.as_slice(), [(1, Change::Over { .. })]),
        "{ended:?}"
    );
    assert!(w.apply(&mut d));
    let cleared = play(
        &mut d,
        None,
        &mut at,
        blocks_s / 4,
        2500.0,
        level,
        &mut changes,
    );
    assert!(
        (cleared - notched - 12.0).abs() < 1.5,
        "notched {notched} dBFS, cleared {cleared} dBFS"
    );
    assert!(d.feedback_notches(1).iter().all(|(_, cut)| *cut == 0.0));
    let v = w.view(d.settings());
    let aux = v.buses.iter().find(|b| b.strip == 1).expect("aux 1 shown");
    assert!(aux.notches.is_empty() && aux.rings.is_empty());
}

/// A bus not watched has nothing written for it; a bus turned off ends its rings and
/// lets its notches go.
#[test]
fn a_bus_turned_off_ends_its_rings_and_notches() {
    let rate = crate::desk::rate_hz();
    let blocks_s = rate as usize / BLOCK;
    let mut d = desk_on_aux(FeedbackMode::Notch, 9.0);
    let mut w = Watch::new(rate);
    let level = |t: f64| (-50.0 + 20.0 * t as f32).min(-10.0);
    let (mut at, mut changes) = (0, Vec::new());
    play(
        &mut d,
        Some(&mut w),
        &mut at,
        2 * blocks_s,
        1500.0,
        level,
        &mut changes,
    );
    assert_eq!(d.feedback_written(0), 0, "main isn't watched");
    assert!(d.feedback_written(1) > 0);
    let rings = changes
        .iter()
        .filter(|(k, c)| *k == 1 && matches!(c, Change::Ring { .. }))
        .count();
    assert_eq!(rings, 1, "{changes:?}");
    assert!(d.feedback_notches(1).iter().any(|(_, cut)| *cut > 0.0));
    let mut s = d.settings().clone();
    s.aux[0].feedback = FeedbackMode::Off;
    d.set(s, false);
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    d.process(&[vec![0.0; BLOCK]], &mut out);
    assert_eq!(d.feedback_written(1), 0);
    w.take(&d);
    let ended = w.analyse(&d.settings_arc());
    assert!(
        matches!(ended.as_slice(), [(1, Change::Over { .. })]),
        "{ended:?}"
    );
    assert!(w.apply(&mut d));
    assert!(w.view(d.settings()).buses.iter().all(|b| b.strip != 1));
}

/// The settings held to their ranges; the words for a frequency.
#[test]
fn settings_are_bounded_and_frequencies_said() {
    let t = FeedbackSettings {
        min_level_db: f32::NAN,
        notch_db: 50.0,
        notch_max_db: 1.0,
        notches: 0,
        ..Default::default()
    }
    .bounded();
    assert_eq!(t.min_level_db, -50.0);
    assert_eq!(t.notch_db, 30.0);
    assert_eq!(t.notch_max_db, 30.0);
    assert_eq!(t.notches, 1);
    assert_eq!(hz_text(2500.0), "2.5 kHz");
    assert_eq!(hz_text(2000.0), "2 kHz");
    assert_eq!(hz_text(12_480.0), "12.48 kHz");
    assert_eq!(hz_text(125.4), "125 Hz");
}
