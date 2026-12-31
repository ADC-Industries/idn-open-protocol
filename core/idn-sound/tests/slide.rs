//! A source that names this machine's clock while its own slides away from it, or is set
//! wrong and right again, in pretend time: it is heard all along, and as long after it was
//! taken as the playing end says.
//!
//! Each sample of the source tells when it was taken, so the delay heard is read off what
//! the playing card gets, not worked out.

use idn_sound::convert::Settings as Convert;
use idn_sound::delay::{HoldSettings, LearnSettings, NetWait, Part};
use idn_sound::ends::{CardOut, Grade, NetIn};
use idn_sound::fit::FitSettings;
use idn_sound::play::{Edge, PlaySettings};
use idn_sound::ring::ring;
use idn_sound::take::TakeSettings;
use idn_sound::time::{Account, Clock, Ns, start_of};
use idn_sound_bench::rng::Rng;

/// (Half the usual rate, and a short filter where sound is converted: minutes are played
/// here, and it is times that are looked at, not how it sounds.)
const RATE: u32 = 24_000;
const FILTER: usize = 16;
/// Samples a second, in a block from the source (5 ms), and in one of the playing card.
const SECOND: i64 = RATE as i64;
const LEN: i64 = SECOND / 200;
const BLOCK: usize = 32;
const SITE: Clock = Clock::Site(0x51DE);
/// The site's sample as a run begins.
const START: i64 = 100 * SECOND;
const MS: f64 = 1e6;

/// What a slide does to a source.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Numbers {
    /// They are the count of its samples, and those come at the pace of the clock that
    /// slides.
    Counted,
    /// Its samples come as they should, and their numbers are moved.
    Moved,
}

/// The sound at the site's sample `n` (counted from the start): it rises from 1 to 2 in each
/// second, so half of it is never silence, and it tells its time.
fn sound(n: f64) -> f32 {
    1.0 + (n.rem_euclid(SECOND as f64) / SECOND as f64) as f32
}

/// One second at the playing card.
#[derive(Clone, Copy, Debug)]
struct Second {
    /// Samples that were not there when they were to be played, and the longest stretch with
    /// nothing to hear.
    missing: u64,
    silent: usize,
    /// In the middle of the second, in ms: the delay the playing end says, and the one heard.
    said: f64,
    heard: f64,
    grade: Option<&'static str>,
    anew: u64,
}

impl Second {
    fn apart(&self) -> f64 {
        (self.said - self.heard).abs()
    }
}

/// Plays a source for `seconds`. At `t` seconds its clock is `ahead(t)` nanoseconds ahead of
/// the site's (it begins with 0), and a block takes `way(t, rng)` nanoseconds.
fn listen(
    numbers: Numbers,
    seconds: i64,
    ahead: impl Fn(f64) -> f64,
    way: impl Fn(f64, &mut Rng) -> f64,
) -> Vec<Second> {
    listen_over(None, numbers, seconds, ahead, way)
}

/// The same with a round trip of `trip_ns` told once a second.
fn listen_over(
    trip_ns: Option<i64>,
    numbers: Numbers,
    seconds: i64,
    ahead: impl Fn(f64) -> f64,
    way: impl Fn(f64, &mut Rng) -> f64,
) -> Vec<Second> {
    listen_waiting(NetWait::Auto, trip_ns, numbers, seconds, ahead, way)
}

/// The same where the network is waited for as `wait` says.
fn listen_waiting(
    wait: NetWait,
    trip_ns: Option<i64>,
    numbers: Numbers,
    seconds: i64,
    ahead: impl Fn(f64) -> f64,
    way: impl Fn(f64, &mut Rng) -> f64,
) -> Vec<Second> {
    let convert = Convert {
        zero_crossings: FILTER,
        ..Convert::default()
    };
    let (writer, reader) = ring(1 << 15);
    let mut net = NetIn::new(
        RATE,
        vec![writer],
        LearnSettings {
            wait,
            ..LearnSettings::default()
        },
        FitSettings::default(),
        TakeSettings {
            convert,
            ..TakeSettings::default()
        },
    );
    let mut out = CardOut::new(
        Edge::Site,
        RATE,
        RATE,
        vec![reader],
        FitSettings::default(),
        PlaySettings {
            convert,
            ..PlaySettings::default()
        },
        HoldSettings::default(),
    )
    .expect("a playing end");
    // The site's sample as the source takes its sample `n`.
    let taken = |n: i64| -> f64 {
        let clock = n as f64 / SECOND as f64;
        let mut t = clock;
        if numbers == Numbers::Counted {
            for _ in 0..6 {
                t = clock - ahead(t) * 1e-9;
            }
        }
        t * SECOND as f64
    };
    let mut rng = Rng::new(11);
    let mut arrived = 0;
    // Block `i`: when it arrives, its first number, and when its samples were taken.
    let mut block = |i: i64| {
        let (from, to) = (taken(i * LEN), taken((i + 1) * LEN));
        let moved = match numbers {
            Numbers::Counted => 0,
            Numbers::Moved => (ahead(from / SECOND as f64) * SECOND as f64 * 1e-9).round() as i64,
        };
        let whole = to / SECOND as f64;
        let at = start_of(START, RATE) + (whole * 1e9 + way(whole, &mut rng)) as Ns;
        // (In order: held up by the one before it too.)
        arrived = at.max(arrived);
        (arrived, START + i * LEN + moved, from, to)
    };
    let (mut next, mut count) = (block(0), 0);
    let (mut anew, mut missing, mut silent) = (0, 0, 0);
    let mut all = Vec::new();
    let mut second = Second {
        missing: 0,
        silent: 0,
        said: 0.0,
        heard: 0.0,
        grade: None,
        anew: 0,
    };
    for k in 0..seconds * SECOND / BLOCK as i64 {
        // The first sample of the card's block is heard one block after the call.
        let heard = k * BLOCK as i64;
        let now = start_of(START + heard - BLOCK as i64, RATE);
        while next.0 <= now {
            let (at, first, from, to) = next;
            let samples: Vec<f32> = (0..LEN)
                .map(|i| sound(from + (to - from) * i as f64 / LEN as f64))
                .collect();
            if count % 200 == 0 {
                net.round_trip(trip_ns, at);
            }
            let account = Account::taken(first, RATE, SITE).after(5_000_000);
            net.arrived(&account, &[samples], at, SITE);
            count += 1;
            next = block(count);
        }
        let mut got = [0.0f32; BLOCK];
        if net.wrote() {
            if net.taken_anew() != anew {
                anew = net.taken_anew();
                out.delay_anew();
            }
            let needs = net.needs(now).with(Part::Safety, 300_000);
            let latency = 1_000_000_000 * BLOCK as i64 / SECOND;
            out.block(&mut [&mut got[..]], now, latency, SITE, needs);
        }
        for x in got {
            silent = if x < 0.5 { silent + 1 } else { 0 };
            second.silent = second.silent.max(silent);
        }
        if heard % SECOND == SECOND / 2 {
            second.said = out.delay_ns() as f64 / MS;
            second.heard = (0.5 - (f64::from(got[0]) - 1.0)) * 1e3;
        }
        if (heard + BLOCK as i64) % SECOND == 0 {
            let so_far = out.player().missing(0).map_or(0, |m| m.missing_samples);
            second.missing = so_far - missing;
            missing = so_far;
            second.grade = net.grade().map(Grade::name);
            second.anew = net.taken_anew();
            all.push(second);
            second.silent = 0;
        }
    }
    all
}

/// A network that takes 1 to 2 ms.
fn quiet(_: f64, rng: &mut Rng) -> f64 {
    (1.0 + rng.unit()) * MS
}

/// The longest there may be nothing to hear, in samples: 10 ms.
const SILENT: usize = RATE as usize / 100;

/// Checks what holds in every second of every slide: no moment of silence once the source is
/// heard, and nothing missing but in the seconds `rough`, in which the way it is taken
/// changes: no more than a tenth of each then.
fn is_heard(all: &[Second], rough: &[std::ops::RangeInclusive<usize>], what: &str) {
    for (i, s) in all.iter().enumerate().skip(1) {
        assert!(s.silent < SILENT, "{what}, second {i}: {s:?}");
        let most = if rough.iter().any(|r| r.contains(&i)) {
            RATE as u64 / 10
        } else {
            0
        };
        assert!(s.missing <= most, "{what}, second {i}: {s:?}");
    }
}

/// A clock that falls behind by 10 ms a second, and one that runs ahead by 2 ms a second,
/// for a minute: not believed within four seconds, and from then on whole, at a delay as
/// short as before, which is the one that is said.
fn a_fast_slide(pace: f64) {
    for numbers in [Numbers::Counted, Numbers::Moved] {
        let what = format!("{pace} ms a second, {numbers:?}");
        let all = listen(numbers, 65, |t| (t - 5.0).max(0.0) * pace * MS, quiet);
        is_heard(&all, std::slice::from_ref(&(5..=9)), &what);
        for (i, s) in all.iter().enumerate().skip(1) {
            match i {
                ..5 => {
                    assert_eq!(s.grade, Some("measured"), "{what}, second {i}");
                    assert!(s.apart() < 0.1, "{what}, second {i}: {s:?}");
                }
                5..10 => assert!(s.heard < 60.0, "{what}, second {i}: {s:?}"),
                _ => {
                    assert_eq!(s.grade, Some("not_believed"), "{what}, second {i}");
                    assert!(s.apart() < 1.0, "{what}, second {i}: {s:?}");
                    assert!(s.heard < 20.0, "{what}, second {i}: {s:?}");
                }
            }
        }
        assert_eq!(all[64].anew, 1, "{what}");
    }
}

#[test]
fn a_clock_that_falls_behind_fast_is_heard_whole_at_the_delay_that_is_said() {
    a_fast_slide(-10.0);
}

#[test]
fn a_clock_that_runs_ahead_fast_is_heard_whole_at_the_delay_that_is_said() {
    a_fast_slide(2.0);
}

/// A clock left to a crystal that is a hundred parts in a million off, for minutes: the
/// delay said and the one heard never part by much more than a millisecond, neither grows,
/// and nothing is missing but one short moment as the source is no longer believed.
fn a_slow_slide(pace: f64, numbers: Numbers, seconds: i64) {
    let what = format!("{pace} ms a second, {numbers:?}");
    let all = listen(numbers, seconds, |t| (t - 5.0).max(0.0) * pace * MS, quiet);
    is_heard(&all, std::slice::from_ref(&(5..=25)), &what);
    // (A number that is moved by one leaves a sample out, some times a second.)
    let missing: u64 = all[1..].iter().map(|s| s.missing).sum();
    assert!(missing <= RATE as u64 / 80, "{what}: {missing} samples");
    for (i, s) in all.iter().enumerate().skip(1) {
        assert!(s.apart() < 1.5, "{what}, second {i}: {s:?}");
        assert!(s.heard < 15.0, "{what}, second {i}: {s:?}");
        if i >= 25 {
            assert_eq!(s.grade, Some("not_believed"), "{what}, second {i}");
            assert!(s.apart() < 0.5, "{what}, second {i}: {s:?}");
        }
    }
    assert_eq!(all.last().map(|s| s.anew), Some(1), "{what}");
}

#[test]
fn a_crystal_that_is_fast_never_parts_the_delay_said_from_the_one_heard() {
    a_slow_slide(0.1, Numbers::Counted, 150);
}

#[test]
fn a_crystal_that_is_slow_never_parts_the_delay_said_from_the_one_heard() {
    a_slow_slide(-0.1, Numbers::Counted, 150);
}

#[test]
fn numbers_moved_slowly_never_part_the_delay_said_from_the_one_heard() {
    for pace in [0.1, -0.1] {
        a_slow_slide(pace, Numbers::Moved, 60);
    }
}

/// A clock that falls behind for ten seconds, stays there, and is brought back as fast: it
/// is heard all along. While it stays off it is not believed, however steady it is: its
/// numbers are wrong by a tenth of a second. Once it is right again for some seconds it is.
#[test]
fn a_slide_that_stops_is_believed_again_when_the_clock_is_right() {
    let ahead = |t: f64| {
        let off = match t {
            ..5.0 => 0.0,
            ..15.0 => t - 5.0,
            ..30.0 => 10.0,
            ..40.0 => 40.0 - t,
            _ => 0.0,
        };
        -10.0 * off * MS
    };
    for numbers in [Numbers::Counted, Numbers::Moved] {
        let all = listen(numbers, 65, ahead, quiet);
        let what = format!("{numbers:?}");
        // (A slide that begins or ends is known after some seconds each time.)
        is_heard(&all, &[5..=9, 15..=20, 30..=52], &what);
        for (i, s) in all.iter().enumerate().skip(1) {
            let grade = match i {
                ..5 | 53.. => "measured",
                10..44 => "not_believed",
                _ => continue,
            };
            assert_eq!(s.grade, Some(grade), "{what}, second {i}");
            if matches!(i, 10..15 | 21..30 | 53..) {
                assert!(s.apart() < 1.0, "{what}, second {i}: {s:?}");
                assert!(s.heard < 20.0, "{what}, second {i}: {s:?}");
            }
        }
        let names: Vec<_> = all[1..].iter().map(|s| s.grade).collect();
        let changes = names.windows(2).filter(|w| w[0] != w[1]).count();
        assert_eq!(changes, 2, "{what}: once each way");
    }
}

/// A network that takes up to 30 ms more at random and holds everything back for 100 ms now
/// and then: the source stays believed, and nothing is begun anew.
#[test]
fn a_bad_network_is_no_slide() {
    let way = |t: f64, rng: &mut Rng| {
        // (Half a block on, so that each stall is as long as the others.)
        let stall = (100.0 - (t + 0.0025).rem_euclid(7.3) * 1e3).max(0.0);
        (1.0 + stall.max(rng.unit() * 30.0)) * MS
    };
    let all = listen(Numbers::Counted, 150, |_| 0.0, way);
    for (i, s) in all.iter().enumerate().skip(1) {
        assert_eq!(s.grade, Some("measured"), "second {i}");
        assert_eq!(s.anew, 0, "second {i}");
        assert!(i < 30 || s.apart() < 0.1, "second {i}: {s:?}");
    }
    // (Learned within the first stalls: from then on it is heard whole.)
    is_heard(&all[30..], &[], "a bad network");
}

/// Checks a source whose sound is to go on through a change of its clock: never a moment of
/// silence, and in no second more missing than a short hole that is covered.
fn goes_on(all: &[Second], what: &str) {
    for (i, s) in all.iter().enumerate().skip(1) {
        assert!(s.silent < SILENT, "{what}, second {i}: {s:?}");
        assert!(s.missing <= RATE as u64 / 100, "{what}, second {i}: {s:?}");
    }
}

/// A clock that is right for ten seconds, wrong for ten, by a little or by seconds either
/// way, and then put right: the sound goes on through both, at the delay it had. While the
/// clock is wrong the source is not believed, within half a second to five, and ten seconds
/// after it is right it is again.
fn a_clock_set_wrong_and_right(ahead_ms: f64, trip_ns: Option<i64>) {
    let what = format!("{ahead_ms} ms ahead, a round trip of {trip_ns:?}");
    let ahead = |t: f64| {
        if (10.0..20.0).contains(&t) {
            ahead_ms * MS
        } else {
            0.0
        }
    };
    let all = listen_over(trip_ns, Numbers::Moved, 36, ahead, quiet);
    goes_on(&all, &what);
    let missing: u64 = all[1..].iter().map(|s| s.missing).sum();
    assert!(
        missing <= RATE as u64 * 3 / 200,
        "{what}: {missing} samples"
    );
    for (i, s) in all.iter().enumerate().skip(1) {
        assert!(s.apart() < 1.0, "{what}, second {i}: {s:?}");
        assert!(s.heard < 20.0, "{what}, second {i}: {s:?}");
        let grade = match i {
            ..10 | 32.. => "measured",
            15..30 => "not_believed",
            _ => continue,
        };
        assert_eq!(s.grade, Some(grade), "{what}, second {i}");
    }
    assert_eq!(all[35].anew, 2, "{what}: once each way");
}

/// (The round trip says nothing of a clock that is ahead.)
#[test]
fn sound_goes_on_through_a_clock_that_is_set_ahead_and_right_again() {
    for (ahead_ms, trip_ns) in [(100.0, None), (500.0, Some(300_000)), (3_000.0, None)] {
        a_clock_set_wrong_and_right(ahead_ms, trip_ns);
    }
}

#[test]
fn sound_goes_on_through_a_clock_that_is_set_back_and_right_again() {
    let known = Some(300_000);
    for (ahead_ms, trip_ns) in [
        (-100.0, known),
        (-100.0, None),
        (-500.0, None),
        (-3_000.0, known),
    ] {
        a_clock_set_wrong_and_right(ahead_ms, trip_ns);
    }
}

/// A clock that is wrong for a moment, shorter than it takes to find that out: nothing is
/// begun anew, and nothing is missing.
#[test]
fn a_clock_that_is_wrong_for_a_moment_changes_nothing() {
    for (ahead_ms, seconds) in [(500.0, 0.2), (-500.0, 0.3), (-100.0, 2.0)] {
        let what = format!("{ahead_ms} ms ahead for {seconds} s");
        let ahead = |t: f64| {
            if (10.0..10.0 + seconds).contains(&t) {
                ahead_ms * MS
            } else {
                0.0
            }
        };
        let trip_ns = Some(300_000);
        let all = listen_over(trip_ns, Numbers::Moved, 20, ahead, quiet);
        is_heard(&all, &[], &what);
        assert_eq!(all[19].anew, 0, "{what}");
        assert_eq!(all[19].grade, Some("measured"), "{what}");
    }
}

/// Numbers that become 80 ms older and stay so, over a connection whose round trip is as long
/// or longer: they may well be right, and are taken as they are, once each way. So is a way
/// that takes that long from the first.
#[test]
fn numbers_the_way_explains_are_taken() {
    for trip_ns in [160_000_000, 80_000_000] {
        let what = format!("a round trip of {trip_ns} ns");
        let ahead = |t: f64| {
            if (10.0..20.0).contains(&t) {
                -80.0 * MS
            } else {
                0.0
            }
        };
        let all = listen_over(Some(trip_ns), Numbers::Moved, 26, ahead, quiet);
        goes_on(&all, &what);
        for (i, s) in all.iter().enumerate().skip(1) {
            assert_eq!(s.grade, Some("measured"), "{what}, second {i}");
        }
        assert!(
            (80.0..95.0).contains(&all[15].said),
            "{what}: {:?}",
            all[15]
        );
        assert!(all[24].said < 20.0, "{what}: {:?}", all[24]);
        assert_eq!(all[25].anew, 2, "{what}: once each way");
        let far = |t: f64, rng: &mut Rng| 78.0 * MS + quiet(t, rng);
        let all = listen_over(Some(trip_ns), Numbers::Counted, 20, |_| 0.0, far);
        assert_eq!(all[19].grade, Some("measured"), "{what}");
        assert_eq!(all[19].anew, 0, "{what}");
        assert!(all[19].apart() < 0.1, "{what}: {:?}", all[19]);
    }
}

/// Numbers that are too old from the first, by less than anything that is far off: not
/// believed after five seconds where the round trip says they can't be right, however little
/// it is, and heard at the delay the way needs from then on.
#[test]
fn numbers_older_than_the_way_explains_are_not_believed() {
    for old_ms in [100.0, 20.0] {
        let what = format!("{old_ms} ms too old");
        let ahead = |_: f64| -old_ms * MS;
        let all = listen_over(Some(300_000), Numbers::Moved, 20, ahead, quiet);
        goes_on(&all, &what);
        for (i, s) in all.iter().enumerate().skip(1) {
            match i {
                ..4 => assert_eq!(s.grade, Some("measured"), "{what}, second {i}"),
                4 => {}
                _ => {
                    assert_eq!(s.grade, Some("not_believed"), "{what}, second {i}");
                    assert!(s.heard < 20.0, "{what}, second {i}: {s:?}");
                }
            }
        }
        assert_eq!(all[19].anew, 1, "{what}");
    }
}

type Way = fn(f64, &mut Rng) -> f64;
const WAYS: [(&str, Way); 2] = [("quiet", quiet), ("uneven", uneven)];

/// A network that takes 1 to 11 ms: its blocks are waited for.
fn uneven(_: f64, rng: &mut Rng) -> f64 {
    (1.0 + 10.0 * rng.unit()) * MS
}

/// The clock of a source is `off_ms` ahead from the first and moves by `step_ms` more at `at`
/// seconds, once: how many samples are missing from the second before on, over `way`. The
/// longest silence is that of a seam, and what a step ahead leaves out by itself.
fn one_step(off_ms: f64, step_ms: f64, at: f64, way: Way) -> u64 {
    let what = format!("{off_ms} ms ahead, and {step_ms} more");
    let ahead = |t: f64| (off_ms + if t >= at { step_ms } else { 0.0 }) * MS;
    // (Until its numbers are taken again, and a second more.)
    let seconds = at as i64 + 5;
    let all = listen_over(Some(300_000), Numbers::Moved, seconds, ahead, way);
    let before = at as usize - 1;
    let grade = if off_ms == 0.0 {
        "measured"
    } else {
        "not_believed"
    };
    assert_eq!(all[before].grade, Some(grade), "{what}");
    let hole = (step_ms.max(0.0) * f64::from(RATE) / 1e3) as usize;
    for (i, s) in all.iter().enumerate().skip(before) {
        assert!(s.silent < SILENT + hole, "{what}, second {i}: {s:?}");
    }
    all[before..].iter().map(|s| s.missing).sum()
}

/// A step back of the numbers, of any size, costs one short seam, whether the source is
/// believed or not and whatever its blocks are waited for: the sound itself goes on.
fn a_step_back_is_one_seam(off_ms: f64, at: f64, way: Way) {
    for back_ms in [1.0, 2.0, 5.0, 6.0, 8.0, 10.0, 15.0, 19.0, 20.0, 25.0] {
        let missing = one_step(off_ms, -back_ms, at, way);
        assert!(
            missing <= RATE as u64 / 200,
            "{back_ms} ms back from {off_ms}: {missing} samples"
        );
    }
}

#[test]
fn a_step_back_of_a_believed_source_is_one_seam() {
    a_step_back_is_one_seam(0.0, 4.2, quiet);
}

#[test]
fn a_step_back_of_a_believed_source_that_is_waited_for_is_one_seam() {
    a_step_back_is_one_seam(0.0, 4.2, uneven);
}

#[test]
fn a_step_back_of_a_source_that_is_not_believed_is_one_seam() {
    a_step_back_is_one_seam(-100.0, 7.2, quiet);
}

#[test]
fn a_step_back_of_a_source_not_believed_that_is_waited_for_is_one_seam() {
    a_step_back_is_one_seam(-100.0, 7.2, uneven);
}

/// A step ahead that is too small to be told from lost sound leaves out as much as it is
/// long, and a seam. Where a source is not believed its numbers count for nothing; a network
/// that is as uneven as the step is long hides for a few blocks which of the two it was, and
/// it costs no more there either.
#[test]
fn a_step_ahead_costs_no_more_than_itself() {
    for step_ms in [5.0, 10.0, 15.0, 19.0, 25.0] {
        let seam = RATE as u64 / 200;
        let long = (step_ms * f64::from(RATE) / 1e3) as u64;
        let missing = one_step(0.0, step_ms, 4.2, quiet);
        assert!(missing <= long + seam, "{step_ms} ms: {missing} samples");
        let missing = one_step(-100.0, step_ms, 7.2, quiet);
        assert!(missing <= seam, "{step_ms} ms: {missing}, not believed");
        let missing = one_step(-100.0, step_ms, 7.2, uneven);
        assert!(
            missing <= long + seam,
            "{step_ms} ms: {missing}, not believed, uneven"
        );
    }
}

/// A clock that falls behind in steps for ten seconds, each of `step_ms` and `every`
/// seconds after the one before: whole until that is found, within five seconds, and from
/// then on, at the delay that is said.
fn slides_in_steps(step_ms: f64, every: f64) {
    let ahead = |t: f64| match t {
        ..5.0 => 0.0,
        _ => -step_ms * MS * (1.0 + ((t.min(15.0) - 5.0) / every + 1e-9).floor()),
    };
    for (name, way) in WAYS {
        let what = format!("{step_ms} ms every {every} s, {name}");
        let all = listen_over(Some(300_000), Numbers::Moved, 19, ahead, way);
        for (i, s) in all.iter().enumerate().skip(2) {
            assert!(s.silent < SILENT, "{what}, second {i}: {s:?}");
            if i >= 10 {
                assert_eq!(s.grade, Some("not_believed"), "{what}, second {i}");
                assert!(s.apart() < 1.0, "{what}, second {i}: {s:?}");
                assert!(s.heard < 30.0, "{what}, second {i}: {s:?}");
            }
        }
        // (As it is found, what blocks need is learned from the last seconds only: over an
        // uneven network a few may come late then.)
        let missing: u64 = all[2..].iter().map(|s| s.missing).sum();
        assert!(missing <= RATE as u64 / 25, "{what}: {missing} samples");
    }
}

#[test]
fn a_clock_that_falls_behind_in_many_small_steps_is_heard_whole() {
    slides_in_steps(2.0, 0.2);
}

#[test]
fn a_clock_that_falls_behind_in_a_few_larger_steps_is_heard_whole() {
    slides_in_steps(8.4, 0.83);
}

/// Ten milliseconds ahead from the first, not believed for it, and put right later: the
/// sound goes on through that, and through being believed again.
#[test]
fn a_clock_a_little_ahead_that_is_put_right_is_heard_whole() {
    let ahead = |t: f64| if t < 8.2 { 10.0 * MS } else { 0.0 };
    for (name, way) in WAYS {
        let all = listen_over(Some(300_000), Numbers::Moved, 23, ahead, way);
        assert_eq!(all[7].grade, Some("not_believed"), "{name}");
        assert_eq!(all[22].grade, Some("measured"), "{name}");
        for (i, s) in all.iter().enumerate().skip(7) {
            assert!(s.silent < SILENT, "{name}, second {i}: {s:?}");
        }
        let missing: u64 = all[7..].iter().map(|s| s.missing).sum();
        assert!(missing <= RATE as u64 / 50, "{name}: {missing} samples");
    }
}

/// A network that is 10 ms later than ever for one second, with numbers that go on without
/// a break: that is no clock, and moves nothing. The source stays believed, at the delay it
/// had, and is whole again afterwards.
#[test]
fn one_late_second_of_the_network_moves_nothing() {
    let way = |t: f64, rng: &mut Rng| {
        let late = if (6.0..7.0).contains(&t) { 10.0 } else { 0.0 };
        quiet(t, rng) + late * MS
    };
    let all = listen_over(Some(300_000), Numbers::Counted, 12, |_| 0.0, way);
    for (i, s) in all.iter().enumerate().skip(1) {
        assert_eq!(s.grade, Some("measured"), "second {i}");
        assert_eq!(s.anew, 0, "second {i}");
        assert!((s.said - all[5].said).abs() < 0.1, "second {i}: {s:?}");
        if !(6..=7).contains(&i) {
            assert_eq!(s.missing, 0, "second {i}: {s:?}");
        }
    }
}

/// The waits set by hand that are tried below, and how long each is, in ms.
const WAITS: [(NetWait, f64); 3] = [
    (NetWait::Fixed(5_000_000), 5.0),
    (NetWait::Fixed(10_000_000), 10.0),
    (NetWait::Ceiling(10_000_000), 10.0),
];

/// A clock that is too old from the first, by less than anything that is known to be wrong by
/// itself, where the network is waited for no longer than is set: by such numbers all sound
/// would come too late, for good. It is heard from the first moments on, and the source is
/// said not to be believed after two seconds. One that comes in time all the same is taken as
/// it is.
#[test]
fn a_clock_older_than_is_waited_for_is_heard_and_not_believed() {
    for (wait, wait_ms) in WAITS {
        for trip_ns in [None, Some(300_000)] {
            for old_ms in [8.0, 20.0, 40.0] {
                let what = format!("{old_ms} ms too old, {wait:?}, a round trip of {trip_ns:?}");
                let ahead = |_: f64| -old_ms * MS;
                let all = listen_waiting(wait, trip_ns, Numbers::Moved, 8, ahead, quiet);
                goes_on(&all, &what);
                let missing: u64 = all[1..].iter().map(|s| s.missing).sum();
                assert!(missing <= RATE as u64 / 50, "{what}: {missing} samples");
                // (The way takes up to 2 ms.)
                let in_time = old_ms + 2.0 <= wait_ms;
                let grade = if in_time { "measured" } else { "not_believed" };
                for (i, s) in all.iter().enumerate().skip(3) {
                    assert_eq!(s.grade, Some(grade), "{what}, second {i}");
                }
            }
        }
    }
}

/// With nothing set it is waited for as long as it takes: such a clock is believed as far as
/// the way may take that long, and heard at that delay.
#[test]
fn with_no_wait_set_an_old_clock_is_waited_for() {
    for old_ms in [8.0, 20.0, 40.0] {
        let ahead = |_: f64| -old_ms * MS;
        let all = listen(Numbers::Moved, 8, ahead, quiet);
        goes_on(&all[2..], "waited for");
        assert_eq!(all[7].grade, Some("measured"), "{old_ms} ms");
        assert_eq!(all[7].anew, 0, "{old_ms} ms");
        assert!(all[7].said > old_ms, "{old_ms} ms: {:?}", all[7]);
    }
}

/// A clock that is set back by more than is waited for while the source plays, and right
/// again later: the sound goes on through both, not believed in between.
#[test]
fn a_clock_set_older_than_is_waited_for_and_right_again_goes_on() {
    for (wait, _) in WAITS {
        let ahead = |t: f64| {
            if (5.2..10.2).contains(&t) {
                -20.0 * MS
            } else {
                0.0
            }
        };
        let what = format!("{wait:?}");
        let all = listen_waiting(wait, None, Numbers::Moved, 25, ahead, quiet);
        goes_on(&all, &what);
        assert_eq!(all[4].grade, Some("measured"), "{what}");
        assert_eq!(all[9].grade, Some("not_believed"), "{what}");
        assert_eq!(all[24].grade, Some("measured"), "{what}");
    }
}

/// A right clock whose sound comes in time in part only, for good: the shortest way 1 ms
/// under what is waited or 4 ms, and up to 6 ms more. It is taken by its arrivals before the
/// third second and stays so, and is whole from there on (under a ceiling once it is learned
/// how long it takes).
#[test]
fn a_right_clock_that_misses_the_wait_in_part_is_heard_whole() {
    for wait in [NetWait::Fixed(10_000_000), NetWait::Ceiling(10_000_000)] {
        for least_ms in [9.0, 6.0] {
            let what = format!("{wait:?}, {least_ms} ms at least");
            let way = |_: f64, rng: &mut Rng| (least_ms + rng.unit() * 6.0) * MS;
            let all = listen_waiting(wait, None, Numbers::Moved, 30, |_| 0.0, way);
            assert!(all[1].missing <= RATE as u64 / 10, "{what}: {:?}", all[1]);
            for (i, s) in all.iter().enumerate().skip(2) {
                let learns = i < 8 && wait != NetWait::Fixed(10_000_000);
                let most = if learns { RATE as u64 / 100 } else { 0 };
                assert!(s.missing <= most, "{what}, second {i}: {s:?}");
                assert_eq!(s.anew, all[2].anew, "{what}, second {i}");
                assert!(s.silent < SILENT, "{what}, second {i}: {s:?}");
                assert_eq!(s.grade, Some("not_believed"), "{what}, second {i}");
            }
        }
    }
}
