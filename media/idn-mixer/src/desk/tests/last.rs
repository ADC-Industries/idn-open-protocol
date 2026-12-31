//! The outputs' last stage: its delay told, a bus's two sides turned down together.

use super::*;

fn late(d: &Desk) -> Vec<usize> {
    let mut l = Vec::new();
    d.outputs_late(&mut l);
    l
}

/// Where the impulse of block 0 leaves output `o`, counted in samples from the start.
fn leaves_at(d: &mut Desk, o: usize) -> Option<usize> {
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    let mut at = None;
    for b in 0..4 {
        d.process(&impulse_at(0, 0)(b), &mut out);
        let here = out[o].iter().position(|x| x.abs() > 0.1);
        at = at.or(here.map(|i| b * BLOCK + i));
    }
    at
}

/// With the last stage every output is later by its look-ahead, and says so; without it,
/// and with it turned off, nothing is later.
#[test]
fn every_output_is_later_by_the_look_ahead_and_says_so() {
    let mut without = Desk::new(2);
    without.set(plain(&without), false);
    let mut with = Desk::new(2);
    with.last_stage_runs(true);
    with.set(plain(&with), false);
    assert_eq!(without.last_delay(), 0);
    assert_eq!(with.last_delay(), 48, "1 ms at 48 kHz");
    let (a, b) = (late(&without), late(&with));
    assert!(a.iter().zip(&b).all(|(a, b)| a + 48 == *b), "{a:?} {b:?}");
    let (plain_at, later_at) = (leaves_at(&mut without, 0), leaves_at(&mut with, 0));
    assert_eq!(later_at, plain_at.map(|i| i + 48));
    assert_eq!(with.said().last_delay(), 48);
    // Turned off in the settings: as without.
    let mut s = with.settings().clone();
    s.last_stage.on = false;
    with.set(s, false);
    assert_eq!(with.last_delay(), 0);
    assert_eq!(late(&with), a);
    // Not told to run: the setting alone makes none.
    assert!(without.settings().last_stage.on);
}

/// A bus over full scale leaves at the ceiling, its other side turned down with it; an
/// output of its own that is under the ceiling leaves as it is.
#[test]
fn a_bus_over_full_scale_leaves_at_the_ceiling_with_both_sides_together() {
    let mut d = Desk::new(3);
    d.last_stage_runs(true);
    let mut s = plain(&d);
    // Channels 1 and 2 hard left, 0.8 each: 1.6 on main L. Channel 3 hard right, 0.3.
    s.channels[2].pan = 1.0;
    s.outputs[2] = "post:3".into();
    d.set(s, false);
    let ceiling = 10f32.powf(-1.0 / 20.0);
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    let (mut left, mut right, mut own) = (0f32, 0f32, 0f32);
    let blocks = 48_000 / BLOCK;
    for b in 0..blocks {
        let input = vec![
            sine(1000.0, 0.8, b * BLOCK),
            sine(1000.0, 0.8, b * BLOCK),
            sine(440.0, 0.3, b * BLOCK),
        ];
        d.process(&input, &mut out);
        left = left.max(peak(&out[0]));
        // (Once the gain has settled.)
        if b > blocks / 2 {
            right = right.max(peak(&out[1]));
            own = own.max(peak(&out[2]));
        }
    }
    assert!(left <= ceiling + 1e-4, "left peaks at {left}");
    assert!(left > 0.8, "left peaks at {left}");
    // The right side at the left's gain (about a half), not at its own.
    assert!((0.13..0.18).contains(&right), "right peaks at {right}");
    assert!((own - 0.3).abs() < 0.01, "its own output peaks at {own}");
    let m = d.said().meters();
    assert_eq!(m.last.len(), OUTPUTS);
    assert!(m.last[0].0 >= 1 && m.last[0].1 > 4.0, "{:?}", m.last[0]);
    assert_eq!(m.last[0], m.last[1]);
    assert_eq!(m.last[2], (0, 0.0, 0));
}

/// A longer look-ahead while a tone plays: every output is later by the difference from there
/// on, and nothing of the tone is left out. The time that is added has no sound of its own:
/// silence, or again what was given last.
#[test]
fn a_longer_look_ahead_leaves_nothing_out() {
    let mut without = Desk::new(2);
    without.set(plain(&without), false);
    let mut with = Desk::new(2);
    with.last_stage_runs(true);
    with.set(plain(&with), false);
    let (mut as_it_is, mut later) = (Vec::new(), Vec::new());
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    for b in 0..40 {
        if b == 20 {
            let mut s = with.settings().clone();
            s.last_stage.look_ahead_ms = 2.0;
            with.set(s, false);
            assert_eq!(with.last_delay(), 96);
        }
        let input = vec![sine(440.0, 0.2, b * BLOCK); 2];
        without.process(&input, &mut out);
        as_it_is.extend_from_slice(&out[0]);
        with.process(&input, &mut out);
        later.extend_from_slice(&out[0]);
    }
    let change = 20 * BLOCK;
    assert!(as_it_is.iter().any(|x| x.abs() > 0.1));
    for (i, x) in later.iter().enumerate().skip(96) {
        let late = if i < change { 48 } else { 96 };
        let y = as_it_is[i - late];
        if (change..change + 48).contains(&i) && *x == 0.0 {
            continue;
        }
        assert!((x - y).abs() < 1e-6, "sample {i}: {x}, not {y}");
    }
}
