//! A recording read through an edit list (§M.37): as recorded with a new list, the
//! timeline's sound after edits, and a list taken while playing.

use super::edit::play::Plan;
use super::edit::{EditList, Op, ops};
use super::*;

const RATE: u32 = 48_000;
const BLOCK: usize = 256;
const LEN: usize = 48_000;

/// A recording of mono float tracks (`01.wav`, `02.wav`…: desk inputs 1, 2…).
fn recording(name: &str, tracks: &[Vec<f32>]) -> idn_common::testing::TempDir {
    crate::testkit::tracks_alone(&format!("mixer-edited-{name}"), RATE, tracks)
}

/// A ramp from `first`: every sample different and exact in f32.
fn ramp(first: usize, len: usize) -> Vec<f32> {
    (first..first + len).map(|k| k as f32 / 65_536.0).collect()
}

/// A list of the recording with `ops` done, made ready to play with cut fades of
/// `fade` samples.
fn plan(s: &Session, ops: &[Value], fade: u64) -> Arc<Plan> {
    let g = s.ground();
    let mut l = EditList::new("t", RATE, &g);
    let ops: Vec<Op> = ops.iter().map(|o| Op::parse(o, RATE).unwrap()).collect();
    ops::apply(&mut l, &ops, &g).unwrap();
    Arc::new(Plan::new(&l, &g, fade))
}

/// Everything a session plays from its start, by desk input.
fn all(s: &mut Session, inputs: usize) -> Vec<Vec<f32>> {
    let mut out = vec![Vec::new(); inputs];
    s.seek(0).unwrap();
    while let Some(b) = s.read(BLOCK, inputs).unwrap() {
        for (i, v) in b {
            out[i].extend_from_slice(&v);
        }
    }
    for o in &mut out {
        o.truncate(s.frames as usize);
    }
    out
}

#[test]
fn a_new_list_reads_as_the_recording() {
    let (a, b) = (ramp(0, LEN), ramp(100_000, LEN));
    let dir = recording("new", &[a.clone(), b.clone()]);
    let mut s = Session::open(&dir).unwrap();
    assert_eq!(s.lanes(), [(1, LEN as u64), (2, LEN as u64)]);
    let p = plan(&s, &[], 240);
    s.set_plan(Some(p));
    assert_eq!(s.frames, LEN as u64);
    assert_eq!(all(&mut s, 2), [a.clone(), b.clone()]);
    // (A split and a place in the middle: the samples themselves still.)
    let p = plan(
        &s,
        &[json!({"op": "split", "at": 1000, "lanes": "all"})],
        240,
    );
    s.set_plan(Some(p));
    s.seek(900).unwrap();
    let got = s.read(200, 2).unwrap().unwrap();
    assert_eq!(got[0].1, a[900..1100]);
    assert_eq!(got[1].1, b[900..1100]);
    // (And as recorded again.)
    s.set_plan(None);
    assert_eq!(all(&mut s, 2), [a, b]);
}

#[test]
fn edits_are_read_on_the_timeline() {
    let (a, b) = (ramp(0, LEN), ramp(100_000, LEN));
    let dir = recording("cut", &[a.clone(), b.clone()]);
    let mut s = Session::open(&dir).unwrap();
    // (A second cut away on every track; then track 1's first 100 samples moved to the
    // end, over what is there.)
    let p = plan(
        &s,
        &[
            json!({"op": "delete", "from": 10_000, "to": 20_000, "lanes": "all", "ripple": true}),
            json!({"op": "insert", "lane": 1, "in": 0, "out": 100, "at": 37_900}),
        ],
        0,
    );
    s.set_plan(Some(p));
    assert_eq!(s.frames, LEN as u64 - 10_000);
    assert_eq!(s.recorded(), LEN as u64);
    let got = all(&mut s, 2);
    assert_eq!(got[0].len(), LEN - 10_000);
    assert_eq!(got[0][..10_000], a[..10_000]);
    assert_eq!(got[0][10_000..37_900], a[20_000..47_900]);
    assert_eq!(got[0][37_900..], a[..100]);
    assert_eq!(got[1][10_000..], b[20_000..]);
    // (A hole: silence. A gain: heard.)
    let p = plan(
        &s,
        &[
            json!({"op": "delete", "from": 500, "to": 600, "lanes": [2]}),
            json!({"op": "set", "region": "r2", "gain_db": -6.0206}),
        ],
        0,
    );
    s.set_plan(Some(p));
    let got = all(&mut s, 2);
    assert!(got[1][500..600].iter().all(|x| *x == 0.0));
    assert_eq!(got[1][600], b[600]);
    assert!((got[0][4000] / a[4000] - 0.5).abs() < 1e-4);
    // (Only the inputs the desk has.)
    s.seek(0).unwrap();
    assert_eq!(s.read(BLOCK, 1).unwrap().unwrap().len(), 1);
}

/// `f`'s answer, waited for.
fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "not in time");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_soundcheck_plays_through_a_list_taken_while_it_plays() {
    let a = ramp(0, LEN * 4);
    let dir = recording("playing", std::slice::from_ref(&a));
    let s = Session::open(&dir).unwrap();
    let sc = Soundcheck::open(&dir, BLOCK, 1, RATE).unwrap();
    assert_eq!(sc.status()["seconds"], 4.0);
    // (Paused: the list's length at once, and its sound from the start.)
    let cut = plan(
        &s,
        &[json!({"op": "delete", "from": 0, "to": LEN, "lanes": "all", "ripple": true})],
        0,
    );
    sc.set_plan(Some(cut), &[]);
    wait_for(|| (sc.frames() == LEN as u64 * 3).then_some(()));
    assert_eq!(sc.status()["seconds"], 3.0);
    assert!(sc.plan().is_some());
    sc.transport(Transport::Play);
    let first = wait_for(|| sc.next());
    assert_eq!(
        first[0].1[0], a[LEN],
        "the timeline's start is the second second"
    );
    // (Playing: as recorded again, what plays there moved a second later. The place
    // goes with the sound, and the sound goes on without a jump.)
    let mut last = first[0].1[BLOCK - 1];
    let was = sc.place(RATE).0;
    sc.set_plan(None, &[(0, LEN as i64)]);
    assert_eq!(sc.place(RATE).0, was + LEN as u64, "at once");
    let stretch = sc.place_in(RATE).2;
    let mut jumps = 0;
    for _ in 0..40 {
        let b = wait_for(|| sc.next());
        let v = &b[0].1;
        for x in v {
            // (A ramp: each sample one step on, but in the few crossfaded.)
            if (*x - last - 1.0 / 65_536.0).abs() > 1e-6 {
                jumps += 1;
            }
            last = *x;
        }
    }
    assert!(jumps <= 2 * 240 + 2, "{jumps} samples off the ramp");
    wait_for(|| (sc.frames() == LEN as u64 * 4).then_some(()));
    let at = sc.status()["position"].as_f64().unwrap();
    let heard = f64::from(last) * 65_536.0 / f64::from(RATE);
    assert!((heard - at).abs() < 0.05, "at {at}, hearing {heard}");
    assert!(at > 1.0, "a second on with the sound: {at}");
    // (One stretch so far; a locate begins another, the one before ended where it was.)
    let (at, _, now) = sc.place_in(RATE);
    assert_eq!(now, stretch);
    sc.transport(Transport::Locate(0.5));
    let (from, _, now) = sc.place_in(RATE);
    assert_ne!(now, stretch);
    assert_eq!(sc.stretches(RATE), [(stretch, at), (now, from)]);
    wait_for(|| sc.next());
    assert_eq!(sc.place_in(RATE).2, now);
}

/// A 440 Hz sine, `len` frames.
fn sine(len: usize) -> Vec<f32> {
    (0..len)
        .map(|k| (0.5 * (std::f64::consts::TAU * 440.0 * k as f64 / f64::from(RATE)).sin()) as f32)
        .collect()
}

/// Upward zero crossings in `x`.
fn crossings(x: &[f32]) -> usize {
    x.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count()
}

#[test]
fn a_stretched_region_plays_slower_with_its_pitch_kept() {
    let a = sine(LEN * 2);
    let dir = recording("stretch", std::slice::from_ref(&a));
    let mut s = Session::open(&dir).unwrap();
    // (The second second at 0.8: a quarter longer, what follows moved along.)
    let p = plan(
        &s,
        &[
            json!({"op": "split", "at": LEN, "lanes": [1]}),
            json!({"op": "stretch", "region": "r3", "speed": 0.8, "ripple": true}),
        ],
        0,
    );
    s.set_plan(Some(p));
    assert_eq!(s.frames as usize, LEN + LEN * 5 / 4);
    let got = all(&mut s, 1).remove(0);
    assert_eq!(got[..LEN], a[..LEN], "before it: the samples themselves");
    let slow = &got[LEN + 4800..LEN + LEN * 5 / 4 - 4800];
    let secs = slow.len() as f64 / f64::from(RATE);
    let hz = crossings(slow) as f64 / secs;
    assert!((hz - 440.0).abs() < 5.0, "{hz} Hz");
    let peak = slow.iter().fold(0f32, |m, x| m.max(x.abs()));
    assert!((0.4..0.6).contains(&peak), "its level kept: {peak}");
    // (From a place in the middle of it: the same pitch, no silence.)
    s.seek(LEN as u64 + 20_000).unwrap();
    let mut part = Vec::new();
    while part.len() < 9600 {
        part.extend(s.read(BLOCK, 1).unwrap().unwrap().remove(0).1);
    }
    let hz = crossings(&part[2400..]) as f64 / ((part.len() - 2400) as f64 / f64::from(RATE));
    assert!((hz - 440.0).abs() < 10.0, "{hz} Hz from the middle");
}

/// Cut fades of 5 ms.
const FADE: u64 = 240;

/// A tone of `hz` Hz, amplitude 0.5, `len` frames.
fn tone(hz: f64, len: usize) -> Vec<f32> {
    (0..len)
        .map(|k| (0.5 * (std::f64::consts::TAU * hz * k as f64 / f64::from(RATE)).sin()) as f32)
        .collect()
}

/// A list of the recording cut at one and two seconds on `lane` (the cut lane: every
/// lane), the part between stretched to `speed` with what follows moved along, made
/// ready to play with cut fades of [`FADE`]; and that part's length on the timeline.
fn stretched_middle(s: &Session, lane: edit::Lane, speed: f64) -> (Arc<Plan>, usize) {
    let g = s.ground();
    let mut l = EditList::new("t", RATE, &g);
    let lanes = match lane {
        edit::Lane::All => json!("all"),
        edit::Lane::Track(n) => json!([n]),
    };
    let cuts: Vec<Op> = [LEN, 2 * LEN]
        .iter()
        .map(|t| Op::parse(&json!({"op": "split", "at": t, "lanes": lanes}), RATE).unwrap())
        .collect();
    ops::apply(&mut l, &cuts, &g).unwrap();
    let id = l
        .lane(lane)
        .iter()
        .find(|r| r.at == LEN as u64)
        .unwrap()
        .id
        .clone();
    let op = json!({"op": "stretch", "region": id, "speed": speed, "ripple": true});
    ops::apply(&mut l, &[Op::parse(&op, RATE).unwrap()], &g).unwrap();
    let len = l
        .lane(lane)
        .iter()
        .find(|r| r.id == id)
        .and_then(|r| r.len)
        .unwrap();
    assert_eq!(len, (LEN as f64 / speed).round() as u64);
    (Arc::new(Plan::new(&l, &g, FADE)), len as usize)
}

/// A tone of `hz` Hz (amplitude 0.5) heard through a stretched region at `at..end` of
/// the timeline, a cut fade of [`FADE`] at each edge: no step at either edge larger
/// than the tone's own, its first and last samples faded to nearly nothing, its level
/// through the fades what they make of the tone's, and in its middle the tone's.
fn faded_tone(got: &[f32], hz: f64, at: usize, end: usize, what: &str) {
    let amp = 0.5;
    let w = std::f64::consts::TAU * hz / f64::from(RATE);
    // (The tone's own steepest step, with room for the fades' slope.)
    let limit = 1.5 * amp * w;
    for (from, to) in [(at - 600, at + 1200), (end - 1200, end + 600)] {
        let (i, worst) = got[from..to]
            .windows(2)
            .map(|x| f64::from((x[1] - x[0]).abs()))
            .enumerate()
            .fold((0, 0.0), |m, (i, d)| if d > m.1 { (i, d) } else { m });
        assert!(
            worst <= limit,
            "{what}: a step of {worst} at {} (limit {limit})",
            from + i
        );
    }
    let (first, last) = (got[at], got[end - 1]);
    assert!(
        first.abs() < 0.01 && last.abs() < 0.01,
        "{what}: edges not faded: {first}, {last}"
    );
    // (A sine's level at a sample, from it and its neighbours.)
    let level = |i: usize| {
        let d = f64::from(got[i + 1] - got[i - 1]) / (2.0 * w.sin());
        (f64::from(got[i]).powi(2) + d * d).sqrt()
    };
    let (fade, len) = (FADE as f64, (end - at) as f64);
    let ms = RATE as usize / 1000;
    for i in (at + 1..at + 20 * ms).chain(end - 20 * ms..end - 1) {
        let k = (i - at) as f64;
        let want = amp * ((k + 0.5) / fade).min((len - k - 0.5) / fade).min(1.0);
        let have = level(i);
        assert!(
            (have - want).abs() < 0.15 * amp,
            "{what}: a level of {have} {} samples into it, {want} wanted",
            i - at
        );
    }
    let mid = &got[at + (end - at) / 4..end - (end - at) / 4];
    let rms = (mid.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / mid.len() as f64).sqrt();
    let db = 20.0 * (rms / (amp / 2f64.sqrt())).log10();
    assert!(db.abs() < 0.2, "{what}: {db} dB in its middle");
}

#[test]
fn a_stretched_region_is_its_sound_from_edge_to_edge() {
    let a = tone(440.0, LEN * 3);
    let dir = recording("stretch-edges", std::slice::from_ref(&a));
    let mut s = Session::open(&dir).unwrap();
    for speed in [0.5, 0.8, 1.25, 1.5] {
        let (p, len) = stretched_middle(&s, edit::Lane::Track(1), speed);
        assert!(p.groups().is_empty());
        s.set_plan(Some(p));
        // (The other lanes are as long as they were: a track made shorter alone
        // doesn't shorten the timeline.)
        assert_eq!(s.frames as usize, (LEN * 3).max(LEN * 2 + len));
        let got = all(&mut s, 1).remove(0);
        assert_eq!(got[..LEN - FADE as usize], a[..LEN - FADE as usize]);
        faded_tone(&got, 440.0, LEN, LEN + len, &format!("{speed}×"));
    }
}

#[test]
fn a_span_stretched_on_every_track_is_its_sound_from_edge_to_edge() {
    let tones = [440.0, 550.0];
    let tracks: Vec<Vec<f32>> = tones.iter().map(|&hz| tone(hz, LEN * 3)).collect();
    let dir = recording("stretch-group-edges", &tracks);
    let mut s = Session::open(&dir).unwrap();
    for speed in [0.5, 0.8, 1.25, 1.5] {
        let (p, len) = stretched_middle(&s, edit::Lane::All, speed);
        assert_eq!(p.groups().len(), 1);
        s.set_plan(Some(p));
        assert_eq!(s.frames as usize, LEN * 2 + len);
        let got = all(&mut s, 2);
        for (k, (y, hz)) in got.iter().zip(tones).enumerate() {
            faded_tone(y, hz, LEN, LEN + len, &format!("{speed}×, track {}", k + 1));
        }
    }
}

/// The amplitude of a tone of `hz` Hz in `x` (through a Hann window).
fn level_of(x: &[f32], hz: f64) -> f64 {
    let n = x.len() as f64;
    let (mut re, mut im, mut sum) = (0.0, 0.0, 0.0);
    for (k, &v) in x.iter().enumerate() {
        let w = 0.5 - 0.5 * (std::f64::consts::TAU * k as f64 / n).cos();
        let p = std::f64::consts::TAU * hz * k as f64 / f64::from(RATE);
        re += f64::from(v) * w * p.cos();
        im -= f64::from(v) * w * p.sin();
        sum += w;
    }
    2.0 * re.hypot(im) / sum
}

#[test]
fn nothing_from_outside_a_stretched_region_is_heard_in_it() {
    // (The region holds a 440 Hz tone; right outside it on both sides the recording
    // has a loud 1 kHz one: none of that may come into the region's edges.)
    let mut a: Vec<f32> = tone(1000.0, LEN * 3).iter().map(|v| v * 2.0).collect();
    a[LEN..2 * LEN].copy_from_slice(&tone(440.0, LEN * 3)[LEN..2 * LEN]);
    let dir = recording("stretch-outside", std::slice::from_ref(&a));
    let mut s = Session::open(&dir).unwrap();
    let edge = 20 * RATE as usize / 1000;
    for lane in [edit::Lane::Track(1), edit::Lane::All] {
        for speed in [0.5, 0.8, 1.25, 1.5] {
            let (p, len) = stretched_middle(&s, lane, speed);
            s.set_plan(Some(p));
            let got = all(&mut s, 1).remove(0);
            let (head, tail) = (&got[LEN..LEN + edge], &got[LEN + len - edge..LEN + len]);
            for (what, x) in [("start", head), ("end", tail)] {
                let (out, own) = (level_of(x, 1000.0), level_of(x, 440.0));
                assert!(out < 0.002, "{lane:?} {speed}×, its {what}: 1 kHz at {out}");
                assert!(own > 0.4, "{lane:?} {speed}×, its {what}: its own at {own}");
            }
        }
    }
}

#[test]
fn a_span_stretched_on_every_track_goes_through_one_stretcher() {
    // (Track 2 is track 1 a little later: what one stretcher for both keeps.)
    let a = sine(LEN * 2);
    let mut b = vec![0f32; 24];
    b.extend_from_slice(&a[..LEN * 2 - 24]);
    let dir = recording("group", &[a.clone(), b]);
    let mut s = Session::open(&dir).unwrap();
    let g = s.ground();
    let mut l = EditList::new("t", RATE, &g);
    let ops = [
        json!({"op": "split", "at": LEN, "lanes": "all"}),
        json!({"op": "stretch", "region": "r4", "speed": 1.25, "ripple": true}),
    ];
    let ops: Vec<Op> = ops.iter().map(|o| Op::parse(o, RATE).unwrap()).collect();
    ops::apply(&mut l, &ops, &g).unwrap();
    // (The second second, on every lane: four fifths as long.)
    for lane in [edit::Lane::All, edit::Lane::Track(1), edit::Lane::Track(2)] {
        let on = l.lane(lane);
        assert_eq!(on.len(), 2, "{lane:?}");
        assert_eq!(
            (on[1].at, on[1].len),
            (LEN as u64, Some(LEN as u64 * 4 / 5))
        );
    }
    let p = Arc::new(Plan::new(&l, &g, 0));
    assert_eq!(p.groups().len(), 1);
    assert!(p.lane(edit::Lane::Track(2))[1].group.is_some());
    s.set_plan(Some(p));
    assert_eq!(s.frames as usize, LEN + LEN * 4 / 5);
    let got = all(&mut s, 2);
    assert_eq!(got[0][..LEN], a[..LEN]);
    let fast = |x: &[f32]| x[LEN + 4800..LEN + LEN * 4 / 5 - 4800].to_vec();
    let (x, y) = (fast(&got[0]), fast(&got[1]));
    let hz = crossings(&x) as f64 / (x.len() as f64 / f64::from(RATE));
    assert!((hz - 440.0).abs() < 5.0, "{hz} Hz");
    // (Track 2 is still track 1 a little later: the lag that fits best is the 24
    // samples it had, the pitch kept so the lag is too.)
    let err = |lag: usize| -> f32 {
        x[..x.len() - 64]
            .iter()
            .zip(&y[lag..])
            .map(|(p, q)| (p - q).abs())
            .sum()
    };
    let best = (0..64).min_by(|i, j| err(*i).total_cmp(&err(*j))).unwrap();
    assert!((22..=26).contains(&best), "a lag of {best} samples");
}
