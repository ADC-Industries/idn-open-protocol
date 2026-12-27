//! Plugins on a silent strip asleep: when, how they wake, and the sound's place in time.

use super::*;
use std::collections::BTreeSet;

/// Blocks in `secs` seconds, rounded up.
fn blocks(secs: f32) -> usize {
    (secs * DEFAULT_RATE / BLOCK as f32).ceil() as usize
}

/// A desk of one channel (its sound as it came, on main L) through a chain of `latency`
/// samples, told it may sleep with a tail of `tail` samples (`None`: not told); silent
/// strips' plugins sleep after 2 s.
fn desk(latency: u32, tail: Option<u32>) -> (Desk, Arc<Fake>) {
    let mut d = Desk::new(1);
    let mut s = plain(&d);
    s.plugins_sleep_after_s = 2.0;
    d.set(s, false);
    let fake = Arc::new(Fake {
        latency,
        ..Default::default()
    });
    let id = channel_chain(0);
    let _ = d.set_plugins(Some(fake.clone()), BTreeMap::from([(id, latency)]));
    let tails: BTreeMap<u32, u32> = tail.map(|t| (id, t)).into_iter().collect();
    d.set_sleepers(&tails, &BTreeSet::new());
    // (A clock runs it.)
    d.next_due(Some(Instant::now()));
    (d, fake)
}

fn given(f: &Fake) -> usize {
    f.given.lock_ok().len()
}

fn silence(_: usize) -> Vec<Vec<f32>> {
    vec![vec![0.0; BLOCK]]
}

fn tone(b: usize) -> Vec<Vec<f32>> {
    vec![sine(440.0, 0.5, b * BLOCK)]
}

/// Main L over the blocks `f` gives.
fn heard(d: &mut Desk, n: usize, f: impl Fn(usize) -> Vec<Vec<f32>>) -> Vec<f32> {
    let mut out = vec![vec![0.0; BLOCK]; OUTPUTS];
    let mut all = Vec::new();
    for b in 0..n {
        d.process(&f(b), &mut out);
        all.extend_from_slice(&out[0]);
    }
    all
}

/// Not before its time, then nothing is sent; the first block with sound is sent, and the
/// sound comes out sample for sample as from a chain that never slept.
#[test]
fn a_silent_chain_sleeps_and_wakes_with_the_sound() {
    for latency in [0, 300] {
        let (mut d, fake) = desk(latency, Some(0));
        let (mut awake, _) = desk(latency, None);
        let play = |d: &mut Desk| {
            let mut all = heard(d, 10, tone);
            all.extend(heard(d, blocks(2.0) - 1, silence));
            all
        };
        assert_eq!(play(&mut d), play(&mut awake));
        assert!(d.sleeping().is_empty(), "not yet");
        assert_eq!(heard(&mut d, 5, silence), heard(&mut awake, 5, silence));
        assert_eq!(d.sleeping(), [channel_chain(0)]);
        let before = given(&fake);
        let quiet = blocks(1.0);
        assert_eq!(
            heard(&mut d, quiet, silence),
            heard(&mut awake, quiet, silence)
        );
        assert_eq!(given(&fake), before, "nothing sent");
        assert!(d.plugin_ask().is_none(), "nor waited for");
        assert_eq!(d.meters().channel_late[0], 0, "nor late");
        assert_eq!(d.plugin_latency(), BLOCK as u32 + latency, "as before");
        // Sound in the middle of a block: that block is the first sent.
        let click = impulse_at(0, 77);
        let first = heard(&mut d, 1, |b| click(b)[..1].to_vec());
        assert_eq!(given(&fake), before + 1);
        assert!(d.sleeping().is_empty());
        let mut got = first;
        got.extend(heard(&mut d, 20, tone));
        let mut want = heard(&mut awake, 1, |b| click(b)[..1].to_vec());
        want.extend(heard(&mut awake, 20, tone));
        assert_eq!(got, want);
        let at = got.iter().position(|v| v.abs() > 1e-6);
        assert_eq!(at, Some(BLOCK + latency as usize + 77), "in its place");
    }
}

/// Asleep, a strip's sound (too quiet to wake it) is as late as the chain makes it.
#[test]
fn a_sleeping_chain_delays_by_its_latency() {
    let (mut d, _) = desk(300, Some(0));
    let _ = heard(&mut d, blocks(3.0), silence);
    assert_eq!(d.sleeping().len(), 1);
    let quiet = |b: usize| {
        let mut x = vec![0.0; BLOCK];
        x[5] = if b == 0 { 5e-7 } else { 0.0 };
        vec![x]
    };
    let out = heard(&mut d, 6, quiet);
    assert_eq!(d.sleeping().len(), 1, "still silence to it");
    let at = out.iter().position(|v| v.abs() > 1e-9);
    assert_eq!(at, Some(BLOCK + 300 + 5));
}

/// A chain not told it may (a plugin reporting no tail, not marked) never sleeps; none does
/// with the desk's setting off, or while no clock runs the desk; turned off, one asleep runs
/// again.
#[test]
fn a_chain_that_may_not_sleep_runs() {
    let (mut d, fake) = desk(0, None);
    let n = blocks(5.0);
    let _ = heard(&mut d, n, silence);
    assert!(d.sleeping().is_empty());
    assert_eq!(given(&fake), n);
    let (mut d, fake) = desk(0, Some(0));
    d.next_due(None);
    let _ = heard(&mut d, n, silence);
    assert_eq!(given(&fake), n, "an export");
    d.next_due(Some(Instant::now()));
    let _ = heard(&mut d, n, silence);
    assert_eq!(d.sleeping().len(), 1);
    let mut s = d.settings().clone();
    s.plugins_sleep = false;
    d.set(s, false);
    let before = given(&fake);
    let _ = heard(&mut d, n, silence);
    assert!(d.sleeping().is_empty());
    assert_eq!(given(&fake), before + n, "off");
}

/// A tail longer than the time is waited out; a chain that still gives sound, or whose
/// results don't come, isn't put to sleep; one whose plugins changed runs again.
#[test]
fn a_chain_sleeps_once_its_tail_is_over() {
    let (mut d, _) = desk(0, Some(4 * DEFAULT_RATE as u32));
    let _ = heard(&mut d, blocks(3.9), silence);
    assert!(d.sleeping().is_empty(), "its tail");
    let _ = heard(&mut d, blocks(0.2), silence);
    assert_eq!(d.sleeping().len(), 1);
    let id = channel_chain(0);
    d.set_sleepers(&BTreeMap::from([(id, 0)]), &BTreeSet::from([id]));
    let _ = heard(&mut d, 2, silence);
    assert!(d.sleeping().is_empty(), "changed");
    // Results that never come.
    let (mut d, fake) = desk(0, Some(0));
    fake.drop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = heard(&mut d, blocks(5.0), silence);
    assert!(d.sleeping().is_empty(), "not known to be silent");
    // Sound given for 2.5 s though the strip is silent: asleep a second after it ends.
    let (mut d, fake) = desk(0, Some(0));
    for ch in 0..2 {
        let sounding = vec![0.25; (2.5 * DEFAULT_RATE) as usize];
        fake.lines.lock_ok().insert((id, ch), sounding.into());
    }
    let _ = heard(&mut d, blocks(3.3), silence);
    assert!(d.sleeping().is_empty(), "sounding until a moment ago");
    let _ = heard(&mut d, blocks(0.4), silence);
    assert_eq!(d.sleeping().len(), 1);
}
