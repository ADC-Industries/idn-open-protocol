//! A whole path in pretend time with cards as they are: each on its own crystal, called
//! late by its machine, with a network between. The sound comes out without a step, and
//! as long after it went in as the playing end says.

use idn_sound::convert::Settings as Convert;
use idn_sound::counted::Counted;
use idn_sound::delay::{Delay, HoldSettings, LearnSettings, NetWait, Part, Remembered};
use idn_sound::ends::{CardIn, CardOut, Grade, Judge, Judged, NetIn, SoundJudge, TrustSettings};
use idn_sound::fit::FitSettings;
use idn_sound::play::{Edge, PlaySettings};
use idn_sound::ring::ring;
use idn_sound::still::Still;
use idn_sound::take::TakeSettings;
use idn_sound::time::{Account, Clock, Trip, sample_at};
use idn_sound_bench::card::{Card, CardConfig, Wake};
use idn_sound_bench::measure::delay::delay as measured_delay;
use idn_sound_bench::net::{Link, NetConfig};
use idn_sound_bench::rng::Rng;
use idn_sound_bench::sim::{SECOND, Sim};
use std::cell::RefCell;
use std::f64::consts::TAU;
use std::rc::Rc;
use std::sync::Arc;

const RATE: u32 = 48_000;
const BLOCK: usize = 64;
const SITE: Clock = Clock::Site(0x51DE);

/// A 440 Hz tone at half height: a step in it shows.
fn tone(seconds: f64) -> f64 {
    0.5 * (TAU * 440.0 * seconds).sin()
}

/// Forty tones with no common measure between 200 Hz and 6 kHz: wide enough that one
/// delay fits best, and known at every moment, also between samples.
fn many(seconds: f64) -> f64 {
    let mut z = 0x2545_F491_4F6C_DD1Du64;
    let mut sum = 0.0;
    for _ in 0..40 {
        z ^= z << 13;
        z ^= z >> 7;
        z ^= z << 17;
        let hz = 200.0 + (z >> 11) as f64 / (1u64 << 53) as f64 * 5_800.0;
        z ^= z << 13;
        z ^= z >> 7;
        z ^= z << 17;
        let phase = (z >> 11) as f64 / (1u64 << 53) as f64 * TAU;
        sum += 0.02 * (TAU * hz * seconds + phase).sin();
    }
    sum
}

/// One path and how it is set up.
struct Setup {
    sound: fn(f64) -> f64,
    /// Whether the cards run on the site clock themselves.
    edge: Edge,
    in_ppm: f64,
    out_ppm: f64,
    /// The clock the source numbers its sound by.
    source_clock: Clock,
    net: NetConfig,
    seconds: u64,
    /// Frames in one block of the playing card.
    out_block: usize,
    /// The playing card says its delay as of the last tick of a timer this long, in
    /// nanoseconds, as a card without a clock of its own does. 0: as it is now.
    out_tick_ns: i64,
}

/// What the playing side did.
struct Heard {
    /// Each sample played in the last seconds: the true time it was heard, and the sample.
    tape: Vec<(u64, f32)>,
    played_ns: i64,
    stated: Delay,
    /// Samples that were missing and rises of the delay, after the first ten seconds.
    missing: u64,
    rises: u64,
    out_drift: f64,
    early: (u64, u64),
}

fn run(setup: Setup) -> Heard {
    let mut sim = Sim::new();
    let (writer, reader) = ring(1 << 16);
    let net_in = Rc::new(RefCell::new(NetIn::new(
        RATE,
        vec![writer],
        LearnSettings::default(),
        FitSettings::default(),
        TakeSettings::default(),
    )));

    type Packet = ([u8; 25], Vec<f32>);
    let arrivals = net_in.clone();
    let link: Link<Packet> = Link::new(
        setup.net,
        move |sim: &mut Sim, (bytes, samples): Packet, _| {
            let account = Account::from_bytes(&bytes).expect("an account");
            arrivals
                .borrow_mut()
                .arrived(&account, &[&samples], i128::from(sim.now()), SITE);
        },
    );

    let mut card_in = CardIn::new(
        setup.edge,
        RATE,
        RATE,
        1,
        FitSettings::default(),
        TakeSettings::default(),
    )
    .expect("a taking end");
    let source = CardConfig::new(RATE, BLOCK)
        .with_ppm(setup.in_ppm)
        .with_wake(Wake::quiet())
        .with_seed(1);
    let (sound, source_clock) = (setup.sound, setup.source_clock);
    Card::start(&mut sim, source, move |sim, cb| {
        let block: Vec<f32> = (0..cb.frames)
            .map(|i| sound(cb.captured_at(i) as f64 / 1e9) as f32)
            .collect();
        if let Some((account, rows)) = card_in.block(&[&block], i128::from(sim.now()), source_clock)
        {
            link.send(sim, (account.to_bytes(), rows[0].clone()));
        }
    });

    let mut card_out = CardOut::new(
        setup.edge,
        RATE,
        RATE,
        vec![reader],
        FitSettings::default(),
        PlaySettings::default(),
        HoldSettings::default(),
    )
    .expect("a playing end");
    let heard = Rc::new(RefCell::new(Heard {
        tape: Vec::new(),
        played_ns: 0,
        stated: Delay::none(),
        missing: 0,
        rises: 0,
        out_drift: 0.0,
        early: (0, 0),
    }));
    let block = setup.out_block;
    let player = CardConfig::new(RATE, block)
        .with_ppm(setup.out_ppm)
        .with_latency(0, block)
        .with_wake(Wake::quiet())
        .with_seed(2);
    let h = heard.clone();
    let tape_from = (setup.seconds - 4) * SECOND;
    // The card says its delay as cards do: by its nominal rate.
    let latency_ns = 1_000_000_000 * block as i64 / i64::from(RATE);
    let tick = setup.out_tick_ns;
    Card::start(&mut sim, player, move |sim, cb| {
        let now = i128::from(sim.now());
        let needs = net_in.borrow_mut().needs(now).with(Part::Safety, 300_000);
        let mut out = vec![0.0f32; block];
        // (Since the tick, the card has played on without saying so.)
        let stale = if tick > 0 { sim.now() as i64 % tick } else { 0 };
        let stated = card_out.block(&mut [&mut out[..]], now, latency_ns + stale, SITE, needs);
        let mut h = h.borrow_mut();
        h.stated = stated;
        h.played_ns = card_out.delay_ns();
        let missing = card_out
            .player()
            .missing(0)
            .expect("a channel")
            .missing_samples;
        let rises = card_out.player().stats().rises;
        if sim.now() < 10 * SECOND {
            h.early = (missing, rises);
        }
        h.missing = missing - h.early.0;
        h.rises = rises - h.early.1;
        h.out_drift = card_out.drift_ppm();
        if sim.now() >= tape_from {
            for (i, x) in out.iter().enumerate() {
                h.tape.push((cb.heard_at(i), *x));
            }
        }
    });

    sim.run_until(setup.seconds * SECOND);
    drop(sim);
    Rc::try_unwrap(heard)
        .ok()
        .expect("the run is over")
        .into_inner()
}

/// How long after it was at the source the taped sound was heard, in nanoseconds: found
/// as a recording would be, by laying it over the sound at the source.
fn measured_ns(h: &Heard, sound: fn(f64) -> f64, out_ppm: f64) -> f64 {
    let sent: Vec<f32> = h
        .tape
        .iter()
        .map(|(at, _)| sound(*at as f64 / 1e9) as f32)
        .collect();
    let tape: Vec<f32> = h.tape.iter().map(|(_, x)| *x).collect();
    let found = measured_delay(&sent, &tape, 4_096).expect("the sound is found");
    // In samples of the playing card, which is a little off its rate (fast above 0).
    (found.samples as f64 + found.fraction) / f64::from(RATE) * 1e9 * (1.0 - out_ppm * 1e-6)
}

/// The largest bend in the tape (see the playing end's tests).
fn roughest(h: &Heard) -> f32 {
    let tape: Vec<f32> = h.tape.iter().map(|(_, x)| *x).collect();
    tape.windows(3)
        .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
        .fold(0.0, f32::max)
}

/// A source card `in_ppm` fast and a playing card `out_ppm` fast, on a cable.
fn setup(sound: fn(f64) -> f64, edge: Edge, in_ppm: f64, out_ppm: f64) -> Setup {
    Setup {
        sound,
        edge,
        in_ppm,
        out_ppm,
        source_clock: SITE,
        net: NetConfig::wired().with_seed(3),
        seconds: 60,
        out_block: BLOCK,
        out_tick_ns: 0,
    }
}

#[test]
fn two_cards_on_their_own_crystals_and_the_delay_said_is_the_delay_heard() {
    let h = run(setup(many, Edge::Foreign, 70.0, -55.0));
    let measured = measured_ns(&h, many, -55.0);
    println!(
        "own crystals: played {} ns, measured {measured:.0} ns, {:?}",
        h.played_ns, h.stated
    );
    // The playing card is 55 parts in a million slow, and is found so.
    assert!((h.out_drift - 55.0).abs() < 1.0, "{}", h.out_drift);
    assert_eq!((h.missing, h.rises), (0, 0));
    let off = measured - h.played_ns as f64;
    assert!(off.abs() < 5_000.0, "off by {off} ns");
    // 1.3 ms for each of: the source's block, its converter, the player's converter,
    // its block, its card. And the network and the safety.
    let ms = h.stated.total_ns() as f64 / 1e6;
    assert!((6.9..8.0).contains(&ms), "{ms} ms: {:?}", h.stated);
}

#[test]
fn two_cards_on_their_own_crystals_and_a_tone_comes_out_without_a_step() {
    let h = run(setup(tone, Edge::Foreign, 70.0, -55.0));
    let bend = roughest(&h);
    assert!(bend < 0.004, "{bend}");
    assert_eq!((h.missing, h.rises), (0, 0));
}

#[test]
fn a_source_on_another_clock_is_fitted_by_its_arrivals() {
    let h = run(Setup {
        source_clock: Clock::Own(7),
        ..setup(many, Edge::Foreign, 70.0, -55.0)
    });
    let measured = measured_ns(&h, many, -55.0);
    println!(
        "another clock: played {} ns, measured {measured:.0} ns, {:?}",
        h.played_ns, h.stated
    );
    assert_eq!(h.rises, 0);
    assert!(h.stated.part(Part::Converter) > 2_600_000, "{:?}", h.stated);
    // Nothing says when that source took its sound: the delay heard is the delay said
    // and what the way here takes at least.
    let off = measured - h.played_ns as f64;
    assert!((0.0..3_000_000.0).contains(&off), "off by {off} ns");

    let h = run(Setup {
        source_clock: Clock::Own(7),
        ..setup(tone, Edge::Foreign, 70.0, -55.0)
    });
    let bend = roughest(&h);
    assert!(bend < 0.004, "{bend}");
}

#[test]
fn two_cards_on_the_site_clock_pay_for_no_converter() {
    let h = run(setup(many, Edge::Site, 0.0, 0.0));
    let measured = measured_ns(&h, many, 0.0);
    println!(
        "site clock: played {} ns, measured {measured:.0} ns, {:?}",
        h.played_ns, h.stated
    );
    assert_eq!(h.stated.part(Part::Converter), 0);
    assert_eq!((h.missing, h.rises), (0, 0));
    // Whole samples all the way.
    let off = measured - h.played_ns as f64;
    assert!(off.abs() < 1_000.0, "off by {off} ns");
    let ms = h.stated.total_ns() as f64 / 1e6;
    assert!((4.2..5.3).contains(&ms), "{ms} ms: {:?}", h.stated);
}

/// A card that is driven by a coarse timer says a stale delay at most calls, by a share
/// that slides as the card drifts and then springs back. The fit lies under all of it.
#[test]
fn a_card_on_a_coarse_timer_is_followed_without_a_step() {
    // (The share is a millisecond at most: at 100 it springs back every 10 s, at 30 every 33 s.
    // So each run sees it at least twice after its first ten seconds.)
    for (ppm, seconds) in [(100.0, 60), (-100.0, 60), (30.0, 90)] {
        let timer = |sound| Setup {
            out_block: 240,
            out_tick_ns: 4_000_000,
            seconds,
            ..setup(sound, Edge::Foreign, 0.0, ppm)
        };
        let h = run(timer(tone));
        let bend = roughest(&h);
        println!(
            "timer card {ppm:+} ppm: drift {:.1}, rises {}, missing {}, bend {bend}, {:?}",
            h.out_drift, h.rises, h.missing, h.stated
        );
        // (At 30 the share springs back only twice a minute: the fit sees a part of the
        // drift and the player finds the rest.)
        if ppm.abs() > 50.0 {
            assert!((h.out_drift + ppm).abs() < 5.0, "{ppm}: {}", h.out_drift);
        }
        assert_eq!((h.missing, h.rises), (0, 0), "{ppm}");
        assert!(bend < 0.004, "{ppm}: {bend}");
    }
}

/// A card that lost frames (its machine stood still for a moment) says so, and its
/// sound is numbered by the time again from then on: not earlier by what was lost, which
/// would make all of it arrive that much late for good.
#[test]
fn a_card_that_lost_frames_numbers_its_sound_by_the_time_again() {
    let own = Clock::Own(7);
    let mut card = CardIn::new(
        Edge::Foreign,
        RATE,
        RATE,
        1,
        FitSettings::default(),
        TakeSettings::default(),
    )
    .expect("a taking end");
    let block = [vec![0.25f32; BLOCK]];
    let step = i128::from(SECOND) * BLOCK as i128 / i128::from(RATE);
    // How far a block's numbers lie from the time its last frame was at the card.
    let off = |card: &mut CardIn, at: i128| -> Option<i64> {
        let (account, rows) = card.block(&block, at, own)?;
        let end = account.first + rows[0].len() as i64;
        let due = idn_sound::time::sample_at(at, RATE);
        Some(end - due)
    };
    let mut now = 10 * i128::from(SECOND);
    let mut last = None;
    for _ in 0..3 * RATE as usize / BLOCK {
        now += step;
        last = off(&mut card, now).or(last);
    }
    let before = last.expect("sound after three seconds");
    assert!(before.abs() <= BLOCK as i64, "{before} samples off before");
    // 93 ms in which the card was not served: those frames are gone.
    now += 93 * i128::from(SECOND) / 1_000;
    card.card_fault();
    let mut heard = Vec::new();
    for _ in 0..RATE as usize / BLOCK {
        now += step;
        heard.extend(off(&mut card, now));
    }
    // A twentieth of a second only tells the time; then sound again, by the time.
    assert!(
        heard.len() > RATE as usize / BLOCK * 9 / 10,
        "{}",
        heard.len()
    );
    let worst = heard.iter().map(|o| (o - before).abs()).max().unwrap();
    assert!(worst <= 8, "{worst} samples from where it was");
    assert_eq!(card.starts(), 2);
}

/// A source says it is on this machine's clock, and its numbers are three seconds old
/// when they arrive (its clock is behind), or lie three seconds ahead. Believed, it
/// would be played seconds late or never. It is played by when its sound arrives
/// instead, at a usual delay, and says how far off it is; a tenth of a minute after its
/// numbers are right again it is believed again. A path that is merely slow is believed
/// all along.
#[test]
fn a_source_whose_clock_is_wrong_is_played_by_its_arrivals() {
    const LEN: usize = 240;
    let step = i128::from(SECOND) * LEN as i128 / i128::from(RATE);
    let ms = |ns: i64| ns as f64 / 1e6;
    // Blocks for `seconds`, each numbered as if taken `behind_ns` before it arrives.
    // Gives the time afterwards.
    let feed = |net: &mut NetIn, from: i128, seconds: f64, behind_ns: i128| {
        let mut now = from;
        for _ in 0..(seconds * f64::from(RATE) / LEN as f64) as usize {
            now += step;
            let first = idn_sound::time::sample_at(now - behind_ns, RATE) - LEN as i64;
            let account = Account::taken(first, RATE, SITE);
            net.arrived(&account, &[vec![0.25f32; LEN]], now, SITE);
        }
        now
    };
    let near = |reader: &idn_sound::ring::Reader, at: i128| {
        let newest = reader.newest().expect("sound in the ring");
        (newest - idn_sound::time::sample_at(at, RATE)).abs() < i64::from(RATE) / 10
    };
    for behind_s in [3i128, -3] {
        let behind = behind_s * i128::from(SECOND);
        let (writer, reader) = ring(1 << 16);
        let mut net = NetIn::new(
            RATE,
            vec![writer],
            LearnSettings::default(),
            FitSettings::default(),
            TakeSettings::default(),
        );
        let start = 100 * i128::from(SECOND);
        // The first moments: not yet known whether it lasts. Nothing is played by
        // such numbers.
        let now = feed(&mut net, start, 0.2, behind);
        assert!(!net.wrote(), "{behind_s} s");
        assert_eq!(net.clock_off_ns(), None);
        assert_eq!(net.grade(), None, "nothing taken yet");
        // It lasts: no longer believed, and played by its arrivals.
        let now = feed(&mut net, now, 3.0, behind);
        let off = net.clock_off_ns().expect("not believed");
        assert!(
            (ms(off) - 1e3 * behind_s as f64).abs() < 20.0,
            "{} ms",
            ms(off)
        );
        assert!(net.wrote());
        assert!(near(&reader, now), "its sound is where now is");
        let needs = net.needs(now);
        assert!(ms(needs.total_ns()) < 20.0, "{behind_s} s: {needs:?}");
        // Its clock is set right: after ten seconds it is believed again.
        let now = feed(&mut net, now, 9.0, 0);
        assert!(net.clock_off_ns().is_some(), "not yet");
        let now = feed(&mut net, now, 2.0, 0);
        assert_eq!(net.grade(), Some(Grade::Measured));
        assert!(near(&reader, now));
        assert!(ms(net.needs(now).total_ns()) < 20.0);
    }
    // A slow path, 200 ms, and known to be one: believed, and waited for.
    let (writer, _reader) = ring(1 << 16);
    let mut net = NetIn::new(
        RATE,
        vec![writer],
        LearnSettings::default(),
        FitSettings::default(),
        TakeSettings::default(),
    );
    let slow = i128::from(SECOND) / 5;
    let start = 100 * i128::from(SECOND);
    net.round_trip(Some(250_000_000), start);
    let now = feed(&mut net, start, 20.0, slow);
    assert_eq!(net.grade(), Some(Grade::Measured));
    assert!(net.wrote());
    let needs = ms(net.needs(now).part(Part::Network));
    assert!((199.0..206.0).contains(&needs), "{needs} ms");
}

/// Blocks of 5 ms for `seconds` from `from` on, each numbered as if taken `behind(t)`
/// nanoseconds before it arrives (`t`: seconds since `from`), a few milliseconds more
/// or less from block to block. Gives the time afterwards and how often the way the
/// source is taken changed.
fn wander(net: &mut NetIn, from: i128, seconds: f64, behind: impl Fn(f64) -> f64) -> (i128, usize) {
    const LEN: usize = 240;
    let step = i128::from(SECOND) * LEN as i128 / i128::from(RATE);
    let (mut now, mut changes, mut seed) = (from, 0, 12345u32);
    let mut was = net.grade().map(Grade::name);
    for i in 0..(seconds * f64::from(RATE) / LEN as f64) as usize {
        now += step;
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let jitter = (f64::from(seed >> 8) / f64::from(1u32 << 24) - 0.5) * 10e6;
        let t = i as f64 * LEN as f64 / f64::from(RATE);
        // (Its first sample that long ago: what the block's lateness is counted from.)
        let taken = now - (behind(t) + jitter) as i128;
        let first = idn_sound::time::sample_at(taken, RATE);
        let account = Account::taken(first, RATE, SITE);
        net.arrived(&account, &[vec![0.25f32; LEN]], now, SITE);
        let is = net.grade().map(Grade::name);
        if was.is_some() && is != was {
            changes += 1;
        }
        was = is;
    }
    (now, changes)
}

/// (With a short filter: minutes go through it, and it is times that are looked at.)
fn a_source() -> NetIn {
    let (writer, _reader) = ring(1 << 16);
    let convert = Convert {
        zero_crossings: 16,
        ..Convert::default()
    };
    NetIn::new(
        RATE,
        vec![writer],
        LearnSettings::default(),
        FitSettings::default(),
        TakeSettings {
            convert,
            ..TakeSettings::default()
        },
    )
}

#[test]
fn a_source_at_a_limit_is_taken_one_way_and_loses_no_sound() {
    let start = 100 * i128::from(SECOND);
    // 400 ms late, and 50 ms ahead: each block a few milliseconds to either side.
    for at in [400e6, -50e6] {
        let mut net = a_source();
        let (now, _) = wander(&mut net, start, 5.0, |_| at);
        assert_eq!(
            net.grade().map(Grade::name),
            Some("not_believed"),
            "{at}: decided within seconds"
        );
        let (_, changes) = wander(&mut net, now, 60.0, |_| at);
        assert_eq!(changes, 0, "{at}: and stays so");
        assert_eq!(net.left_out(), 0, "{at}");
        let least = net.late_least_ns().expect("told") as f64;
        assert!((least - at).abs() < 6e6, "{at}: {least}");
    }
}

/// A source that drifts over a limit within 80 s and back to where it is right within 60:
/// all in nanoseconds.
fn drifts_through_a_limit(from: f64, over: f64, back: f64) {
    let start = 100 * i128::from(SECOND);
    let mut net = a_source();
    let (now, changes) = wander(&mut net, start, 80.0, |t| from + (over - from) * t / 80.0);
    assert_eq!(changes, 1, "{from}: out");
    assert!(net.clock_off_ns().is_some());
    let (now, changes) = wander(&mut net, now, 60.0, |t| over + (back - over) * t / 60.0);
    assert!(changes <= 1, "{from}: back, {changes}");
    let (_, more) = wander(&mut net, now, 15.0, |_| back);
    assert_eq!(changes + more, 1, "{from}: back");
    assert_eq!(net.grade(), Some(Grade::Measured));
    assert_eq!(net.left_out(), 0, "{from}");
}

#[test]
fn a_source_that_drifts_through_the_late_limit_changes_once() {
    drifts_through_a_limit(380e6, 420e6, 20e6);
}

#[test]
fn a_source_that_drifts_through_the_early_limit_changes_once() {
    drifts_through_a_limit(-40e6, -60e6, 6e6);
}

#[test]
fn a_sender_that_stood_still_is_still_believed() {
    const LEN: usize = 240;
    let step = i128::from(SECOND) * LEN as i128 / i128::from(RATE);
    let mut net = a_source();
    let (mut now, _) = wander(&mut net, 100 * i128::from(SECOND), 5.0, |_| 6e6);
    assert_eq!(net.grade(), Some(Grade::Measured));
    // Two seconds of nothing, then all of it at once.
    let stood = now;
    now += 2 * i128::from(SECOND);
    for i in 1..=400 {
        now += 10_000;
        let first = idn_sound::time::sample_at(stood + i * step, RATE) - LEN as i64;
        let account = Account::taken(first, RATE, SITE);
        net.arrived(&account, &[vec![0.25f32; LEN]], now, SITE);
        assert_eq!(net.grade(), Some(Grade::Measured), "block {i}");
    }
    assert!(
        net.left_out() > 100,
        "the far too late ones: {}",
        net.left_out()
    );
    let (_, changes) = wander(&mut net, now, 5.0, |_| 6e6);
    assert_eq!(changes, 0);
    assert_eq!(net.taken_anew(), 0, "no step either");
}

#[test]
fn sound_older_than_a_ring_holds_is_left_out_at_every_rate() {
    const HIGH: u32 = 96_000;
    const LEN: usize = 480;
    let step = i128::from(SECOND) * LEN as i128 / i128::from(HIGH);
    // 65,536 samples: 683 ms at this rate, less than twice the limit of 400 ms.
    let (writer, reader) = ring(1 << 16);
    let mut net = NetIn::new(
        HIGH,
        vec![writer],
        LearnSettings::default(),
        FitSettings::default(),
        TakeSettings::default(),
    );
    let mut now = 100 * i128::from(SECOND);
    let behind = i128::from(SECOND) * 7 / 10;
    let mut feed = |net: &mut NetIn, blocks: usize| {
        for _ in 0..blocks {
            now += step;
            let first = idn_sound::time::sample_at(now - behind, HIGH) - LEN as i64;
            let account = Account::taken(first, HIGH, SITE);
            net.arrived(&account, &[vec![0.25f32; LEN]], now, SITE);
        }
        now
    };
    // 700 ms too old: where it would be written, nothing can be read any more.
    feed(&mut net, 100);
    assert_eq!((net.left_out(), net.dropped()), (100, 100));
    assert!(!net.wrote());
    assert_eq!(net.taken_anew(), 0);
    // It lasts: played by its arrivals, where now is.
    let now = feed(&mut net, 600);
    assert_eq!(net.grade().map(Grade::name), Some("not_believed"));
    assert_eq!(net.taken_anew(), 1);
    assert!(net.wrote());
    let newest = reader.newest().expect("sound in the ring");
    let at = idn_sound::time::sample_at(now, HIGH);
    assert!((newest - at).abs() < i64::from(HIGH) / 10, "{newest} {at}");
    assert!(net.needs(now).total_ns() < 20_000_000);
}

/// What the path up to the rings is found to need of the network, in ms.
fn network_ms(net: &mut NetIn, now: i128) -> f64 {
    net.needs(now).part(Part::Network) as f64 / 1e6
}

/// Blocks of 5 ms that arrive one after another, `count` of them, whose numbers go on
/// without a jump from sample `first` on. Block `i` arrives at `at(i)`.
fn in_a_row(net: &mut NetIn, first: i64, count: i64, at: impl Fn(i64) -> i128) {
    const LEN: usize = 240;
    for i in 0..count {
        let account = Account::taken(first + i * LEN as i64, RATE, SITE);
        net.arrived(&account, &[vec![0.25f32; LEN]], at(i), SITE);
    }
}

/// Nothing comes for a while, twice, and then all of it at once: from a source on the site's
/// clock and from one on its own. A dead moment is counted and not learned, a short hold-up
/// is learned, and so is a way that is 30 ms longer after the first dead moment.
#[test]
fn a_dead_network_is_not_waited_for() {
    const LEN: usize = 240;
    let ms = i128::from(SECOND) / 1_000;
    let start = 100 * i128::from(SECOND);
    let begin = sample_at(start, RATE);
    let own = Clock::Own(9);
    // (How long nothing comes, how much longer the way is then, what is waited for, in ms, and
    // how many dead moments there were.)
    for (clock, dead, longer, waited, moments) in [
        (SITE, 700, 0, 0.0..5.0, 2),
        (own, 700, 0, 0.0..10.0, 2),
        (SITE, 150, 0, 140.0..160.0, 0),
        (own, 150, 0, 140.0..160.0, 0),
        (SITE, 700, 30, 30.0..35.0, 2),
    ] {
        let mut net = a_source();
        let what = format!("{clock:?}, {dead} ms, {longer} ms longer");
        let mut now = start;
        for i in 0..4_000 {
            // (When its last sample is taken.)
            let full = 5 * (i + 1);
            let held = [5_000, 10_000].map(|from| (from, from + dead));
            let held = held.iter().find(|(from, to)| (*from..*to).contains(&full));
            let way = if full >= 5_000 + dead { 2 + longer } else { 2 };
            let comes = held.map_or(full + way, |(_, to)| (full + way).max(*to));
            now = (start + i128::from(comes) * ms).max(now);
            let account = Account::taken(begin + i * LEN as i64, RATE, clock).after(5_000_000);
            net.arrived(&account, &[vec![0.25f32; LEN]], now, SITE);
        }
        assert_eq!(net.taken_anew(), 0, "{what}");
        let needs = network_ms(&mut net, now);
        assert!(waited.contains(&needs), "{what}: {needs} ms");
        let told = net.dead_moments();
        assert_eq!(told.count, moments, "{what}");
        if moments > 0 {
            let longest = told.longest_ms();
            assert!((695.0..=710.0).contains(&longest), "{what}: {longest} ms");
        }
    }
}

/// A source inside the limits all along whose clock is set, by some 40 ms either way:
/// what was learned with the old time is forgotten within a second, and the path needs
/// what it needs with the new.
#[test]
fn a_clock_that_is_set_within_the_limits_is_learned_anew() {
    let start = 100 * i128::from(SECOND);
    for (from, to) in [(45e6, 6e6), (6e6, 45e6), (40e6, 5e6), (5e6, 40e6)] {
        let mut net = a_source();
        let (now, _) = wander(&mut net, start, 20.0, |_| from);
        assert_eq!(net.taken_anew(), 0, "{from}: steady");
        let (now, changes) = wander(&mut net, now, 1.0, |_| to);
        assert_eq!(net.taken_anew(), 1, "{from} to {to}: found");
        assert_eq!(changes, 0, "believed all along");
        assert_eq!(net.grade(), Some(Grade::Measured));
        let needs = network_ms(&mut net, now);
        assert!(
            (needs - to / 1e6).abs() < 8.0,
            "{from} to {to}: {needs} ms needed"
        );
        let least = net.late_least_ns().expect("told") as f64;
        assert!((least - to).abs() < 6e6, "{from} to {to}: {least}");
        // Once for each time it is set.
        let (now, _) = wander(&mut net, now, 20.0, |_| to);
        assert_eq!(net.taken_anew(), 1, "{from} to {to}");
        assert!((network_ms(&mut net, now) - to / 1e6).abs() < 8.0);
        wander(&mut net, now, 1.0, |_| from);
        assert_eq!(net.taken_anew(), 2, "{to} back to {from}");
    }
}

/// What a path was found to need another time is needed from its first block on, also
/// when the clock here is changed for another just then. Of a source whose clock is found
/// wrong nothing is left of it, and nothing is there to remember.
#[test]
fn a_remembered_need_counts_from_the_first_block_on() {
    let second = i128::from(SECOND);
    let before = Remembered {
        late_ns: 40_000_000,
        age_ns: 60 * SECOND as i64,
    };
    for (told, here, start) in [
        (100 * second, SITE, 100 * second),
        (5 * second, Clock::Own(1), 100_000 * second),
    ] {
        let mut net = a_source();
        assert!(net.remember(before, told, here));
        let (now, _) = wander(&mut net, start, 1.0, |_| 10e6);
        assert_eq!(network_ms(&mut net, now), 40.0);
        let kept = net.learned().expect("told again");
        assert_eq!(kept.late_ns, before.late_ns);
        let older = kept.age_ns - before.age_ns;
        assert!((0..=2 * SECOND as i64).contains(&older), "{older}");
        assert!(!net.remember(before, now, SITE), "it is heard already");
        // Three seconds behind the clock it says it is on.
        let (now, _) = wander(&mut net, now, 0.2, |_| 3e9);
        assert_eq!(net.learned(), None, "it is being judged");
        let (now, _) = wander(&mut net, now, 8.0, |_| 3e9);
        assert_eq!(net.grade().map(Grade::name), Some("not_believed"));
        assert_eq!(net.learned(), None);
        assert!(network_ms(&mut net, now) < 20.0);
    }
    // Longer than the rings hold: not taken.
    let long = Remembered {
        late_ns: 2 * SECOND as i64,
        ..before
    };
    assert!(!a_source().remember(long, 0, SITE));
}

/// Blocks that name another clock, or another rate, than the ones before: what was
/// learned with those says nothing any more, and whoever plays the source hears of it.
/// The first block of all is no change.
#[test]
fn another_clock_or_rate_in_the_blocks_begins_the_source_anew() {
    const LEN: usize = 240;
    let feed = |net: &mut NetIn, from: i128, late: i128, rate: u32, clock: Clock| {
        let mut now = from;
        for _ in 0..4 * rate as usize / LEN {
            now += i128::from(SECOND) * LEN as i128 / i128::from(rate);
            let first = idn_sound::time::sample_at(now - late, rate) - LEN as i64;
            let account = Account::taken(first, rate, clock);
            net.arrived(&account, &[vec![0.25f32; LEN]], now, SITE);
        }
        now
    };
    let mut net = a_source();
    let late = 40_000_000;
    let now = feed(&mut net, 100 * i128::from(SECOND), late, RATE, SITE);
    assert_eq!(net.taken_anew(), 0);
    assert!(network_ms(&mut net, now) > 39.0);
    assert_eq!(
        net.here(now),
        Some(now),
        "its numbers are taken as they are"
    );
    // Another clock, whose time is another.
    let late = late + 5 * i128::from(SECOND);
    let now = feed(&mut net, now, late, RATE, Clock::Own(7));
    assert_eq!(net.taken_anew(), 1);
    assert_eq!(net.grade(), Some(Grade::Estimated));
    assert!(network_ms(&mut net, now) < 10.0);
    // (The last sample of the last block arrived now; its number says 5.04 s ago.)
    let here = net.here(now - late).expect("fitted");
    assert!((here - now).abs() < 1_000_000, "{}", here - now);
    // The same clock, another rate, and then back to the first of all.
    let now = feed(&mut net, now, late, 44_100, Clock::Own(7));
    assert_eq!(net.taken_anew(), 2);
    let now = feed(&mut net, now, 2_000_000, RATE, SITE);
    assert_eq!(net.taken_anew(), 3);
    assert_eq!(net.grade(), Some(Grade::Measured));
    assert!(network_ms(&mut net, now) < 10.0);
}

/// A playing end that is begun anew plays at what is wanted from then on, not at the
/// long delay it held.
#[test]
fn a_playing_end_begun_anew_lets_go_of_the_delay_it_held() {
    let (mut writer, reader) = ring(1 << 17);
    let mut out = CardOut::new(
        Edge::Site,
        RATE,
        RATE,
        vec![reader],
        FitSettings::default(),
        PlaySettings::default(),
        HoldSettings::default(),
    )
    .expect("a playing end");
    let step = i128::from(SECOND) * 480 / i128::from(RATE);
    let mut now = 100 * i128::from(SECOND);
    writer.write(
        idn_sound::time::sample_at(now, RATE) - RATE as i64,
        &vec![0.25f32; 2 * RATE as usize],
    );
    let mut play = |out: &mut CardOut, blocks: usize, network_ms: i64| {
        for _ in 0..blocks {
            let mut block = [0.0f32; 480];
            let needs = Delay::none().with(Part::Network, network_ms * 1_000_000);
            out.block(&mut [&mut block[..]], now, 0, SITE, needs);
            now += step;
        }
        (out.delay_ns() as f64 / 1e6).round() as i64
    };
    // (Each adds the 10 ms of the card's block.)
    assert_eq!(play(&mut out, 50, 500), 510);
    assert_eq!(play(&mut out, 5, 5), 510, "held");
    out.delay_anew();
    assert_eq!(play(&mut out, 5, 5), 15);
}

/// Jitter, a clock that is slewed (slowly, or as fast as clocks are) and a step under
/// the least that counts are no steps; nor is any with the setting at 0.
#[test]
fn jitter_and_drift_are_no_step() {
    let start = 100 * i128::from(SECOND);
    let mut net = a_source();
    wander(&mut net, start, 60.0, |_| 8e6);
    assert_eq!(net.taken_anew(), 0, "jitter");
    for per_s in [0.5e6, 5e6, 20e6, 50e6] {
        for sign in [1.0, -1.0] {
            let mut net = a_source();
            // (That it slides, or is late for long, is for others to find.)
            net.set_trust(TrustSettings {
                slide_ns_per_s: 0,
                least_late_most_ns: 0,
                ..TrustSettings::default()
            });
            let from = if sign > 0.0 { 5e6 } else { 305e6 };
            wander(&mut net, start, 6.0, |t| from + sign * per_s * t);
            assert_eq!(net.taken_anew(), 0, "{per_s} ns a second, {sign}");
        }
    }
    let mut net = a_source();
    wander(&mut net, start, 20.0, |t| if t < 10.0 { 5e6 } else { 13e6 });
    assert_eq!(net.taken_anew(), 0, "8 ms");
    let mut net = a_source();
    net.set_trust(TrustSettings {
        step_least_ns: 0,
        ..TrustSettings::default()
    });
    wander(&mut net, start, 20.0, |t| if t < 10.0 { 5e6 } else { 45e6 });
    assert_eq!(net.taken_anew(), 0, "switched off");
}

/// Numbers that go on without a jump and then step back, by less than what counts either way:
/// every block is in the ring where the sound goes on, as it arrives. Once they have stood
/// still for some seconds the source is taken by them, once.
#[test]
fn a_small_step_back_leaves_no_sound_out() {
    const LEN: i64 = 240;
    let ms = i128::from(SECOND) / 1_000;
    let start = 100 * i128::from(SECOND);
    let begin = idn_sound::time::sample_at(start, RATE);
    let due = move |i: i64| start + i128::from(i + 1) * 5 * ms + 2 * ms;
    for back_ms in [1, 2, 5, 8, 10, 15, 19] {
        let (writer, reader) = ring(1 << 16);
        let mut net = NetIn::new(
            RATE,
            vec![writer],
            LearnSettings::default(),
            FitSettings::default(),
            TakeSettings::default(),
        );
        in_a_row(&mut net, begin, 1_000, due);
        let set = begin - back_ms * i64::from(RATE) / 1_000;
        for i in 1_000..1_600 {
            in_a_row(&mut net, set + i * LEN, 1, |_| due(i));
            let mut got = [0f32; LEN as usize];
            let there = reader.read(begin + i * LEN, &mut got).whole();
            assert!(there, "{back_ms} ms back, block {i}");
        }
        assert_eq!(net.taken_anew(), 0, "{back_ms} ms back: not yet");
        in_a_row(&mut net, set + 1_600 * LEN, 400, |i| due(1_600 + i));
        assert_eq!(net.taken_anew(), 1, "{back_ms} ms back");
        assert_eq!(net.grade(), Some(Grade::Measured));
    }
}

/// A stage before the source's end that begins to hold the sound back by 1 ms: the numbers go
/// back by as much, and as much more has been added to the sound. They are as right as before,
/// so nothing is put aside or begun anew, and the same as it lets go of it. The same step with
/// nothing added is the source's clock, and found with the first block.
#[test]
fn a_stage_that_holds_the_sound_back_is_no_step_back() {
    const HELD: i64 = 48;
    const ADDED: u32 = 500_000;
    let start = 100 * i128::from(SECOND);
    let begin = sample_at(start, RATE);
    for len in [32, 64, 96, 128, 240, 256, 480] {
        for more in [1_000_000, 0] {
            let what = format!("blocks of {len}, {more} ns more added");
            let (writer, reader) = ring(1 << 16);
            let mut net = NetIn::new(
                RATE,
                vec![writer],
                LearnSettings::default(),
                FitSettings::default(),
                TakeSettings::default(),
            );
            // Block `i`, with its numbers `held` samples back. Gives its first number.
            let give = |net: &mut NetIn, i: i64, held: i64, added: u32| {
                let end = begin + (i + 1) * len;
                let now = idn_sound::time::start_of(end, RATE) + 700_000;
                let first = begin + i * len - held;
                let account = Account::taken(first, RATE, SITE).after(added);
                net.arrived(&account, &[vec![0.25f32; len as usize]], now, SITE);
                (first, now)
            };
            let is_there = |first: i64| {
                let mut got = vec![0f32; len as usize];
                reader.read(first, &mut got).whole()
            };
            let second = i64::from(RATE) / len;
            for i in 0..2 * second {
                give(&mut net, i, 0, ADDED);
            }
            assert_eq!(net.left_out(), 0, "{what}");
            let (first, _) = give(&mut net, 2 * second, HELD, ADDED + more);
            if more == 0 {
                assert_eq!(net.left_out(), 1, "{what}: found at once");
                assert!(is_there(first + HELD), "{what}: it goes on where it was");
                continue;
            }
            assert!(is_there(first), "{what}");
            for i in 2 * second + 1..7 * second {
                let (first, now) = give(&mut net, i, HELD, ADDED + more);
                assert!(is_there(first), "{what}, block {i}");
                let added = net.needs(now).part(Part::Source);
                assert_eq!(added, i64::from(ADDED + more), "{what}");
            }
            for i in 7 * second..12 * second {
                let (first, _) = give(&mut net, i, 0, ADDED);
                assert!(is_there(first), "{what}, block {i}");
            }
            assert_eq!((net.taken_anew(), net.left_out()), (0, 0), "{what}");
            assert_eq!(net.grade(), Some(Grade::Measured), "{what}");
        }
    }
}

/// What a network or a sender does to arrivals is no clock being set: a way that takes
/// longer from one moment on, a pause with its gap in the numbers, sound that is lost,
/// a queue that builds up and is thrown away.
#[test]
fn what_the_network_does_is_no_step() {
    const LEN: i64 = 240;
    let ms = i128::from(SECOND) / 1_000;
    let start = 100 * i128::from(SECOND);
    let begin = idn_sound::time::sample_at(start, RATE);
    // Block `i`'s end, and it arrives 2 ms after that.
    let due = move |i: i64| start + i128::from(i + 1) * 5 * ms + 2 * ms;

    let mut net = a_source();
    in_a_row(&mut net, begin, 1_000, due);
    in_a_row(&mut net, begin + 1_000 * LEN, 1_000, |i| {
        due(1_000 + i) + 40 * ms
    });
    assert_eq!(net.taken_anew(), 0, "a longer way");
    let now = due(2_000) + 40 * ms;
    assert!(network_ms(&mut net, now) > 40.0, "and it is learned");

    let mut net = a_source();
    in_a_row(&mut net, begin, 1_000, due);
    in_a_row(&mut net, begin + 1_140 * LEN, 1_000, |i| due(1_140 + i));
    assert_eq!(net.taken_anew(), 0, "a pause of 700 ms");

    let mut net = a_source();
    for i in (0..2_000).filter(|i| i % 10 != 3) {
        in_a_row(&mut net, begin + i * LEN, 1, |_| due(i));
    }
    assert_eq!(net.taken_anew(), 0, "one block in ten lost");

    // For a second the sound comes 300 ms late; then 200 ms of it are thrown away, and
    // what comes for the next second is 100 ms late.
    let mut net = a_source();
    in_a_row(&mut net, begin, 1_000, due);
    in_a_row(&mut net, begin + 1_000 * LEN, 200, |i| {
        due(1_000 + i) + 300 * ms
    });
    in_a_row(&mut net, begin + 1_240 * LEN, 200, |i| {
        due(1_240 + i) + 100 * ms
    });
    // (The rest of the queue at once, and on as before.)
    let last = due(1_439) + 100 * ms;
    in_a_row(&mut net, begin + 1_440 * LEN, 400, |i| {
        due(1_440 + i).max(last + i128::from(i) * ms / 10)
    });
    assert_eq!(net.taken_anew(), 0, "a queue thrown away");
}

/// The sound of each block `i` of the two tests below: a height of its own.
fn height(i: i64) -> f32 {
    0.1 + 0.1 * i.rem_euclid(8) as f32
}

/// Whether the middle of block `i`, which arrived at `at`, is in the ring where a source
/// taken by its arrivals has it: up to when it arrived.
fn is_there(reader: &idn_sound::ring::Reader, i: i64, at: i128) -> bool {
    // (Around its middle: the converter rounds the steps between blocks.)
    let mut got = [0f32; 80];
    let from = idn_sound::time::sample_at(at, RATE) - 160;
    reader.read(from, &mut got).whole() && got.iter().all(|x| (x - height(i)).abs() < 0.01)
}

/// A source on another clock, and one that is no longer believed in the middle of its
/// sound: the first blocks, by which its time is found, are not lost. They are in the
/// ring at their places once it is.
#[test]
fn the_first_sound_of_a_source_taken_by_its_arrivals_is_kept() {
    const LEN: usize = 240;
    let step = i128::from(SECOND) * LEN as i128 / i128::from(RATE);
    let start = 100 * i128::from(SECOND);
    // (The clock it names, how far its numbers are behind, and how often it is begun
    // anew before it is taken by its arrivals.)
    for (clock, behind_ns, anew) in [
        (Clock::Own(7), 5 * i128::from(SECOND), 0),
        (SITE, 3 * i128::from(SECOND), 1),
        (SITE, -3 * i128::from(SECOND), 1),
    ] {
        let (writer, reader) = ring(1 << 16);
        let mut net = NetIn::new(
            RATE,
            vec![writer],
            LearnSettings::default(),
            FitSettings::default(),
            TakeSettings::default(),
        );
        let base = idn_sound::time::sample_at(start - behind_ns, RATE);
        let mut first = None;
        let mut now = start;
        for i in 0..400 {
            now += step;
            let account = Account::taken(base + i * LEN as i64, RATE, clock);
            net.arrived(&account, &[vec![height(i); LEN]], now, SITE);
            if first.is_none() && net.taken_anew() == anew {
                first = Some((i, now));
            }
            let Some((from, at)) = first else {
                continue;
            };
            // A tenth of a second tells the time; then all of it is there.
            if i == from + 18 {
                assert!(!net.wrote(), "{clock:?} {behind_ns}: not placed yet");
            }
            if i == from + 21 {
                assert!(net.wrote());
                for b in from..i {
                    assert!(
                        is_there(&reader, b, at + i128::from(b - from) * step),
                        "{clock:?} {behind_ns}: block {b}, the first is {from}"
                    );
                }
            }
        }
        assert!(first.is_some(), "{clock:?} {behind_ns}");
    }
}

/// Where a moment of a source's lies here follows how its sound is taken: as it says while it
/// is believed, by its arrivals while it isn't, and as it says again.
#[test]
fn a_moment_lies_where_its_sound_does() {
    let start = 100 * i128::from(SECOND);
    let mut net = a_source();
    assert_eq!(net.here(start), None);
    let (now, _) = wander(&mut net, start, 5.0, |_| 10e6);
    assert_eq!(net.here(now), Some(now));
    // Half a second too old.
    let (now, _) = wander(&mut net, now, 5.0, |_| 510e6);
    assert!(net.clock_off_ns().is_some());
    let taken = now - 510_000_000;
    let here = net.here(taken).expect("placed");
    assert!((here - now).abs() < 20_000_000, "off by {}", here - now);
    // Set right: that it looks right is known soon, that it is only after a while.
    assert!(!net.clock_looks_right());
    let (now, _) = wander(&mut net, now, 5.0, |_| 10e6);
    assert!(net.clock_off_ns().is_some() && net.clock_looks_right());
    let (now, _) = wander(&mut net, now, 9.0, |_| 10e6);
    assert_eq!(net.grade(), Some(Grade::Measured));
    assert!(!net.clock_looks_right());
    assert_eq!(net.here(now), Some(now));
}

/// One block that comes after those that follow it, and one block with numbers of nowhere:
/// the first goes where it belongs, the second where the sound goes on, and neither is a
/// clock that was set.
#[test]
fn one_odd_block_is_no_set_clock() {
    const LEN: i64 = 240;
    let ms = i128::from(SECOND) / 1_000;
    let start = 100 * i128::from(SECOND);
    let begin = idn_sound::time::sample_at(start, RATE);
    let due = move |i: i64| start + i128::from(i + 1) * 5 * ms + 2 * ms;
    let (writer, reader) = ring(1 << 16);
    let mut net = NetIn::new(
        RATE,
        vec![writer],
        LearnSettings::default(),
        FitSettings::default(),
        TakeSettings::default(),
    );
    let there = |i: i64| {
        let mut got = [0f32; LEN as usize];
        reader.read(begin + i * LEN, &mut got).whole()
    };
    in_a_row(&mut net, begin, 1_000, due);
    // Block 1,000 comes after 1,006.
    in_a_row(&mut net, begin + 1_001 * LEN, 6, |i| due(1_001 + i));
    assert!(!there(1_000));
    in_a_row(&mut net, begin + 1_000 * LEN, 1, |_| due(1_006));
    assert!(there(1_000));
    in_a_row(&mut net, begin + 1_007 * LEN, 500, |i| due(1_007 + i));
    assert_eq!((net.taken_anew(), net.left_out()), (0, 0));
    // Block 1,507 is numbered 3 s too old.
    let odd = begin + 1_507 * LEN - 3 * i64::from(RATE);
    in_a_row(&mut net, odd, 1, |_| due(1_507));
    assert!(there(1_507), "heard all the same");
    in_a_row(&mut net, begin + 1_508 * LEN, 500, |i| due(1_508 + i));
    assert_eq!((net.taken_anew(), net.left_out()), (0, 1));
    assert_eq!(net.dropped(), 0, "its sound was not lost");
    assert_eq!(net.grade(), Some(Grade::Measured));
}

/// All sound later than the round trip: a clock that is wrong, and plainly. Where no round
/// trip is known the limit set stands in for it, and it may as well be the way here.
#[test]
fn what_is_later_than_the_way_is_told_from_a_long_way() {
    let start = 100 * i128::from(SECOND);
    // (How late, the round trip, whether it is believed, and what else it may be.)
    for (late, trip, believed, limit) in [
        (80e6, Some(160_000_000), true, None),
        (80e6, Some(80_000_000), true, None),
        (100e6, Some(300_000), false, None),
        (20e6, Some(300_000), false, None),
        (40e6, None, true, None),
        (100e6, None, false, Some(50_000_000)),
        // (So late that no way is meant.)
        (900e6, None, false, None),
    ] {
        let mut net = a_source();
        net.round_trip(trip, start);
        let (now, _) = wander(&mut net, start, 3.0, |_| late);
        assert_eq!(
            net.in_question(),
            !believed && late < 400e6,
            "{late} {trip:?}"
        );
        wander(&mut net, now, 3.0, |_| late);
        assert!(!net.in_question(), "{late} {trip:?}: known");
        let measured = net.grade() == Some(Grade::Measured);
        assert_eq!(measured, believed, "{late} {trip:?}");
        assert_eq!(net.way_or_clock_ns(), limit, "{late} {trip:?}");
    }
}

/// A round trip that comes along with every block counts as often as it was measured, not as
/// often as it is said; and nothing is left of it with another connection.
#[test]
fn a_round_trip_said_with_every_block_counts_once() {
    let mut now = 100 * i128::from(SECOND);
    let mut net = a_source();
    let mut feed = |net: &mut NetIn, trip: Option<Trip>, seconds: f64| {
        for _ in 0..(seconds * 10.0) as usize {
            net.follow_trip(trip, now);
            (now, _) = wander(net, now, 0.1, |_| 80e6);
        }
        net.grade().map(Grade::name)
    };
    // One slow answer explains it, for as long as no other is measured.
    let slow = Some(Trip::measured(90_000_000));
    assert_eq!(feed(&mut net, slow, 12.0), Some("measured"));
    // From here on they say it can't be: once the slow one is forgotten.
    let quick = || Some(Trip::measured(300_000));
    assert_eq!(
        feed(&mut net, quick(), 12.0),
        Some("measured"),
        "one of two"
    );
    feed(&mut net, quick(), 2.0);
    feed(&mut net, quick(), 2.0);
    assert_eq!(feed(&mut net, quick(), 2.0), Some("not_believed"));
    assert_eq!(net.way_or_clock_ns(), None, "it is the clock");
    // Another connection: not known how long that takes.
    feed(&mut net, None, 1.0);
    assert_eq!(net.way_or_clock_ns(), Some(50_000_000));
}

/// Pictures are held to the limits sound is: believed through a moment's lateness, not once
/// they are half a second off for longer, and again after ten seconds of being right.
#[test]
fn pictures_are_judged_by_the_same_limits() {
    for off in [500_000_000i64, -500_000_000] {
        let mut judge = Judge::new(TrustSettings::default());
        let mut now = 100 * i128::from(SECOND);
        let mut feed = |off: i64, pictures: usize| {
            (0..pictures)
                .map(|_| {
                    now += i128::from(SECOND) / 60;
                    judge.note(off, 50_000_000, now)
                })
                .last()
        };
        assert_eq!(feed(20_000_000, 60), Some(true));
        assert_eq!(feed(off, 6), Some(true));
        assert_eq!(feed(20_000_000, 60), Some(true));
        assert_eq!(feed(off, 90), Some(false));
        assert_eq!(feed(20_000_000, 9 * 60), Some(false));
        assert_eq!(feed(20_000_000, 2 * 60), Some(true));
    }
}

/// Blocks of 5 ms for `seconds`, taken one after the other and stamped by a clock that is
/// `old` ns old, each `late` ns on its way. What the last one's judgement is.
fn judged(judge: &mut SoundJudge, now: &mut i128, seconds: f64, old: i64, late: i64) -> Judged {
    let mut last = Judged::default();
    for _ in 0..(seconds * 200.0) as usize {
        *now += i128::from(SECOND) / 200;
        let stamp = *now - i128::from(late + old);
        let account = Account::taken(sample_at(stamp, RATE) - 240, RATE, SITE);
        last = judge.note(&account, 240, late + old, 0, *now);
    }
    last
}

/// A receiver that only asks whose time to go by, with a way of 3 ms: numbers that are older
/// than the round trip explains, or by which all sound would come later than it waits, are
/// not gone by from the first block on, and named soon after. Where no round trip is known,
/// or the wait is what is too short, it may as well be the way.
#[test]
fn numbers_by_which_nothing_is_heard_are_not_gone_by() {
    const MS: i64 = 1_000_000;
    let trip = Some(6 * MS);
    // (What is waited, the round trip, how old the clock is; whether the numbers are gone by
    // at first and after a while, and what else it may be.)
    for (waited, trip, old, first, then, or) in [
        (None, trip, 0, true, true, None),
        (Some(95 * MS), trip, 20 * MS, false, false, None),
        (Some(95 * MS), trip, 150 * MS, false, false, None),
        (Some(10 * MS), trip, 20 * MS, false, false, None),
        (Some(95 * MS), trip, -20 * MS, false, false, None),
        (Some(95 * MS), None, 20 * MS, true, true, None),
        (Some(95 * MS), None, 60 * MS, true, false, Some(50 * MS)),
        (Some(95 * MS), None, 150 * MS, false, false, Some(50 * MS)),
        (Some(2 * MS), trip, 0, false, false, Some(2 * MS)),
    ] {
        let what = format!("{old} ns old, {trip:?}, {waited:?}");
        let mut judge = SoundJudge::new(TrustSettings::default(), waited);
        let mut now = 100 * i128::from(SECOND);
        assert_eq!(judge.grade(), None);
        judge.round_trip(trip, now);
        let at_first = judged(&mut judge, &mut now, 0.1, old, 3 * MS);
        assert_eq!(at_first.by_numbers, first, "{what}");
        let last = judged(&mut judge, &mut now, 6.0, old, 3 * MS);
        assert_eq!(last.by_numbers, then, "{what}");
        let name = if then { "measured" } else { "not_believed" };
        assert_eq!(judge.grade().map(Grade::name), Some(name), "{what}");
        assert_eq!(judge.way_or_clock_ns(), or, "{what}");
    }
}

/// The receiver saw the clock set back itself: numbers by which its sound still comes in time
/// are gone by as before, others are not, at once; and it isn't told of the step again.
#[test]
fn a_clock_seen_to_be_set_back_is_judged_at_once() {
    const MS: i64 = 1_000_000;
    for (back, still) in [(30 * MS, true), (120 * MS, false)] {
        let mut judge = SoundJudge::new(TrustSettings::default(), Some(95 * MS));
        let mut now = 100 * i128::from(SECOND);
        assert!(judged(&mut judge, &mut now, 4.0, 0, 3 * MS).by_numbers);
        judge.set_back(back);
        assert_eq!(judge.least_ns(), Some(3 * MS + back));
        for _ in 0..300 {
            let last = judged(&mut judge, &mut now, 0.005, back, 3 * MS);
            let expected = Judged {
                by_numbers: still,
                set: false,
            };
            assert_eq!(last, expected, "{back}");
        }
    }
}

/// The same source at both judges, in blocks of 5 ms: at the receiving end and at a receiver
/// that only asks whose time to go by.
struct Both {
    net: NetIn,
    ears: SoundJudge,
    /// How long is waited at the most (`None`: as long as it takes).
    wait_ns: Option<i64>,
    rng: Rng,
    blocks: i64,
    now: i128,
    /// How many blocks came later than that by the numbers while those were gone by.
    lost: [u32; 2],
}

impl Both {
    fn new(wait_ns: Option<i64>) -> Self {
        let mut net = a_source();
        if let Some(ns) = wait_ns {
            net.set_wait(NetWait::Fixed(ns), 0);
        }
        Self {
            net,
            ears: SoundJudge::new(TrustSettings::default(), wait_ns),
            wait_ns,
            rng: Rng::new(5),
            blocks: 0,
            now: 0,
            lost: [0; 2],
        }
    }

    /// `seconds` of a source whose clock is right and whose blocks take `least_ms` at least
    /// and up to `jitter_ms` more.
    fn feed(&mut self, seconds: i64, least_ms: f64, jitter_ms: f64) {
        for _ in 0..seconds * 200 {
            let first = 100 * i64::from(RATE) + self.blocks * 240;
            self.blocks += 1;
            let whole = (100 * i128::from(SECOND)) + i128::from(self.blocks) * 5_000_000;
            let late = (least_ms + self.rng.unit() * jitter_ms) * 1e6;
            // (In order: held up by the one before it too.)
            self.now = self.now.max(whole + late as i128);
            let off = (self.now - whole) as i64;
            let account = Account::taken(first, RATE, SITE).after(5_000_000);
            let block = [vec![0.25f32; 240]];
            self.net.arrived(&account, &block, self.now, SITE);
            let judged = self.ears.note(&account, 240, off, 0, self.now);
            let gone_by = [self.net.grade() == Some(Grade::Measured), judged.by_numbers];
            // (The receiving end allows for a quarter of a millisecond more.)
            for (i, more) in [250_000, 0].into_iter().enumerate() {
                let too_late = self.wait_ns.is_some_and(|wait| off > wait + more);
                self.lost[i] += u32::from(gone_by[i] && too_late);
            }
        }
    }

    /// How both take it, and what else than its clock it may be.
    fn told(&self) -> [(&'static str, Option<i64>); 2] {
        let name = |grade: Option<Grade>| grade.map_or("", Grade::name);
        [
            (name(self.net.grade()), self.net.way_or_clock_ns()),
            (name(self.ears.grade()), self.ears.way_or_clock_ns()),
        ]
    }
}

/// A source whose clock is right and whose way takes nearly as long as is waited, or in part
/// longer: some of each second comes in time, and the rest would be lost for good. It is
/// taken by its arrivals before more than an eighth of a second is lost, stays so, and
/// the state says that it may as well be the way.
#[test]
fn a_right_source_that_misses_the_wait_in_part_is_taken_by_its_arrivals() {
    const MS: i64 = 1_000_000;
    for least_ms in [6.0, 9.0] {
        let mut both = Both::new(Some(10 * MS));
        both.feed(2, least_ms, 6.0);
        let anew = both.net.taken_anew();
        for _ in 0..10 {
            both.feed(3, least_ms, 6.0);
            let told = [("not_believed", Some(10 * MS)); 2];
            assert_eq!(both.told(), told, "{least_ms} ms");
        }
        assert_eq!(both.net.taken_anew(), anew, "{least_ms} ms");
        assert!(both.lost.iter().all(|n| *n <= 25), "{:?}", both.lost);
    }
}

/// A way in the last quarter below what is waited, or below the limit where nothing is set
/// and no round trip is known. One busy time and the source is not believed; the state says
/// that it may be the way though it is under the limit by then. After a minute in time it
/// is believed again.
#[test]
fn a_way_near_the_limit_is_believed_again_after_a_minute() {
    const MS: i64 = 1_000_000;
    // (What is waited, the least the way takes, for how long it takes how much longer, what
    // is allowed for.)
    for (wait_ns, least_ms, busy_s, busier_ms, allowed_ms) in
        [(Some(10 * MS), 8.5, 1, 4.0, 10), (None, 45.0, 6, 10.0, 50)]
    {
        let mut both = Both::new(wait_ns);
        both.feed(5, least_ms, 0.5);
        assert_eq!(both.told(), [("measured", None); 2], "{wait_ns:?}");
        both.feed(busy_s, least_ms + busier_ms, 0.5);
        for seconds in [5, 40] {
            both.feed(seconds, least_ms, 0.5);
            let told = [("not_believed", Some(allowed_ms * MS)); 2];
            assert_eq!(both.told(), told, "{wait_ns:?}");
        }
        both.feed(30, least_ms, 0.5);
        assert_eq!(both.told(), [("measured", None); 2], "{wait_ns:?}");
    }
}

/// One busy second on a way well under what is waited: believed again after ten seconds.
#[test]
fn a_way_well_under_the_wait_is_believed_again_soon() {
    let mut both = Both::new(Some(10_000_000));
    both.feed(5, 5.0, 0.5);
    both.feed(1, 11.0, 0.5);
    both.feed(5, 5.0, 0.5);
    assert_eq!(both.told(), [("not_believed", Some(10_000_000)); 2]);
    both.feed(10, 5.0, 0.5);
    assert_eq!(both.told(), [("measured", None); 2]);
}

/// This machine's own clock, some days after it was started, and the site's: what each
/// shows `ms` into a run.
const OWN: Clock = Clock::Own(1);
fn by_own(ms: i64) -> i128 {
    399_000 * i128::from(SECOND) + i128::from(ms) * 1_000_000
}
fn by_site(ms: i64) -> i128 {
    by_own(ms) + 1_797_846_272_441_330_000
}

/// Blocks of 5 ms from a source that gives no numbers, one for each of `blocks`, up to 2 ms
/// late. `at` says what the clock shows as each comes, and which clock that is. After each,
/// what is waited for the network is what such a source needs, whatever the clock showed.
fn counted_blocks(
    net: &mut NetIn,
    counted: &mut Counted,
    blocks: std::ops::Range<i64>,
    at: impl Fn(i64) -> (i128, Clock),
) {
    const LEN: usize = 240;
    for i in blocks {
        let (time, clock) = at(5 * i);
        let now = time + i128::from(i * 1_597 % 2_001) * 1_000;
        let account = counted.account(None, RATE, LEN, now);
        net.arrived(&account, &[vec![0.25f32; LEN]], now, clock);
        let (learned, waited) = (net.own_need(now), network_ms(net, now));
        assert!(learned <= 15_000_000, "block {i}: {learned} ns learned");
        assert!(waited <= 15.0, "block {i}: {waited} ms");
    }
}

/// How far the newest sound of `net` is from the time `now`, in samples, and how many of the
/// last half second are missing.
fn in_place(net: &NetIn, now: i128) -> (i64, i64) {
    let reader = net.reader(0).expect("a channel");
    let newest = reader.newest().expect("sound in the ring");
    let mut holes = Vec::new();
    reader.missing(newest - 24_000, 24_000, &mut holes);
    let missing = holes.iter().map(|hole| hole.end - hole.start).sum();
    (
        (newest - idn_sound::time::sample_at(now, RATE)).abs(),
        missing,
    )
}

/// One block that comes at a time 1.8e12 ms off, at a session's start and in the middle, by
/// another clock's name or by the same: only that block is left out. Nothing is learned
/// from it, and the sound after it is in its place.
#[test]
fn a_block_at_a_time_that_cannot_be_teaches_nothing() {
    for odd in [2, 30, 4_000] {
        for name in [SITE, OWN] {
            let (mut net, mut counted) = (a_source(), Counted::default());
            let at = |ms: i64| match ms == 5 * odd {
                true => (by_site(ms), name),
                false => (by_own(ms), OWN),
            };
            counted_blocks(&mut net, &mut counted, 0..odd + 60, at);
            let (off, missing) = in_place(&net, by_own(5 * (odd + 60)));
            assert!(off < 2_400, "block {odd}: {off} samples off");
            // (The block itself, and what a converter needs to begin after it.)
            assert!(odd < 1_000 || missing <= 720, "{missing} missing");
            counted_blocks(&mut net, &mut counted, odd + 60..odd + 400, at);
            assert_eq!(in_place(&net, by_own(5 * (odd + 400))).1, 0, "block {odd}");
            assert_eq!((net.taken_anew(), net.left_out()), (0, 1), "block {odd}");
        }
    }
}

/// The site's clock is heard for the first time in the middle of a session, or is lost: all
/// that comes is by the other clock from there on. The source is taken anew by it once, is
/// late by nothing, and nothing of the time before is left in the rings.
#[test]
fn a_session_goes_on_by_another_clock() {
    for turn in [2, 30, 4_000] {
        for to_site in [true, false] {
            let (mut net, mut counted) = (a_source(), Counted::default());
            let at = |ms: i64| match (ms >= 5 * turn) == to_site {
                true => (by_site(ms), SITE),
                false => (by_own(ms), OWN),
            };
            counted_blocks(&mut net, &mut counted, 0..turn + 400, at);
            let what = format!("block {turn}, to the site's: {to_site}");
            let now = at(5 * (turn + 400)).0;
            let (off, missing) = in_place(&net, now);
            assert!(off < 2_400 && missing == 0, "{what}: {off} off, {missing}");
            assert_eq!((net.taken_anew(), net.left_out()), (1, 1), "{what}");
            let first = net.reader(0).and_then(|r| r.first()).expect("sound");
            let began = idn_sound::time::sample_at(at(5 * turn).0, RATE);
            assert!((first - began).abs() < i64::from(RATE) / 4, "{what}");
        }
    }
}

/// Blocks of 5 ms from a source that numbers its sound by `source`, one for each of
/// `blocks`, each sent once it is full, as it says. `at` says at what time it comes, and by
/// which clock. After each, `each` is given what is learned of the way, in nanoseconds.
fn numbered_blocks(
    net: &mut NetIn,
    source: Clock,
    blocks: std::ops::Range<i64>,
    at: impl Fn(i64) -> (i128, Clock),
    mut each: impl FnMut(i64, i64),
) {
    const LEN: usize = 240;
    for i in blocks {
        let (now, clock) = at(5 * i);
        let first = idn_sound::time::sample_at(by_own(5 * i), RATE) - LEN as i64;
        let account = Account::taken(first, RATE, source).after(5_000_000);
        net.arrived(&account, &[vec![0.25f32; LEN]], now, clock);
        each(i, net.own_need(now));
    }
}

/// How late the block due `ms` into a run comes: up to 2 ms.
fn uneven(ms: i64) -> i128 {
    i128::from(ms / 5 * 1_597 % 2_001) * 1_000
}

/// The site has another grandmaster, whose time is close by: a source placed by its
/// arrivals gets its line anew within two blocks. The step is not taken for lateness, no
/// more is missing than the time jumped over, and nothing begins anew.
#[test]
fn another_clock_close_by_is_no_lateness() {
    for step in [0, 30, -30, 59, 200, -200] {
        for turn in [30, 4_000] {
            let mut net = a_source();
            let at = |ms: i64| match ms >= 5 * turn {
                true => (by_own(ms + step) + uneven(ms), SITE),
                false => (by_own(ms) + uneven(ms), OWN),
            };
            let what = format!("{step} ms at block {turn}");
            let learned = |i: i64, ns: i64| assert!(ns <= 5_000_000, "{what}: block {i}: {ns} ns");
            numbered_blocks(&mut net, Clock::Own(9), 0..turn + 60, at, learned);
            if step >= 0 && turn > 1_000 {
                let (_, missing) = in_place(&net, at(5 * (turn + 60)).0);
                assert!(missing <= 48 * step + 720, "{what}: {missing} missing");
            }
            numbered_blocks(&mut net, Clock::Own(9), turn + 60..turn + 800, at, learned);
            let (off, missing) = in_place(&net, at(5 * (turn + 800)).0);
            assert!(off < 1_000 && missing == 0, "{what}: {off} off, {missing}");
            assert_eq!((net.taken_anew(), net.left_out()), (0, 1), "{what}");
        }
    }
}

/// One block at which another clock is read, close by or years away, and then the one
/// before again: its sound is where it belongs like any other, by its arrival or by its
/// numbers, and nothing is learned from it.
#[test]
fn one_odd_moment_of_the_clock_loses_no_sound() {
    for source in [Clock::Own(9), OWN] {
        for step in [0, 30, -30, 200, -200, 1_797_846_272_441] {
            let mut net = a_source();
            let at = |ms: i64| match ms == 5 * 4_000 {
                true => (by_own(ms + step) + uneven(ms), SITE),
                false => (by_own(ms) + uneven(ms), OWN),
            };
            let what = format!("{source:?}, {step} ms");
            let learned = |i: i64, ns: i64| assert!(ns <= 5_000_000, "{what}: block {i}: {ns} ns");
            numbered_blocks(&mut net, source, 0..4_060, at, learned);
            let (off, missing) = in_place(&net, by_own(5 * 4_060));
            assert!(off < 1_000 && missing == 0, "{what}: {off} off, {missing}");
            assert_eq!((net.taken_anew(), net.left_out()), (0, 1), "{what}");
            assert_eq!(net.dropped(), 0, "{what}");
        }
    }
}

/// This machine's clock is set ahead and keeps its name: a source placed by its arrivals is
/// late by all of it until its line is found again. What was learned meanwhile is not kept,
/// and whoever plays it is told to let go of the wait at once.
#[test]
fn a_clock_that_is_set_ahead_leaves_no_wait() {
    for step in [70, 100, 400, 1_000, 2_000] {
        for turn in (4_000..4_200).step_by(20) {
            let mut net = a_source();
            let at = |ms: i64| match ms >= 5 * turn {
                true => (by_own(ms + step), OWN),
                false => (by_own(ms), OWN),
            };
            let mut most = 0;
            // (Begun between two whole seconds: the line's windows end there, too.)
            numbered_blocks(&mut net, Clock::Own(9), 50..turn + 320, at, |_, ns| {
                most = most.max(ns);
            });
            let what = format!("{step} ms at block {turn}");
            // (Found before a second late moment is: the wait is not even raised for it.)
            assert!(most <= 5_000_000, "{what}: {most} ns");
            let learned = |i: i64, ns: i64| assert!(ns <= 5_000_000, "{what}: block {i}: {ns} ns");
            numbered_blocks(&mut net, Clock::Own(9), turn + 320..turn + 700, at, learned);
            let (off, missing) = in_place(&net, at(5 * (turn + 700)).0);
            assert!(off < 1_000 && missing == 0, "{what}: {off} off, {missing}");
        }
    }
}

/// This machine's clock is set by less than breaks a source's line, and set back later, and
/// keeps its name. A source placed by its arrivals follows within seconds each time: the step
/// is not waited for, and whoever plays it is told where it had raised the wait.
#[test]
fn a_clock_that_is_set_by_a_little_is_followed() {
    let mut times = 0;
    for step in [12, 25, 55, -12, -25, -55] {
        // (Wherever in a second it is.)
        for from in [4_000, 4_066, 4_140] {
            let mut net = a_source();
            let at = |ms: i64| match (5 * from..5 * from + 20_000).contains(&ms) {
                true => (by_own(ms + step) + uneven(ms), OWN),
                false => (by_own(ms) + uneven(ms), OWN),
            };
            numbered_blocks(&mut net, Clock::Own(9), 0..from, at, |_, _| {});
            for begin in [from, from + 4_000] {
                let what = format!("{step} ms at block {from}, from {begin} on");
                let mut raised = false;
                let before = net.taken_anew();
                let blocks = begin..begin + 4_000;
                numbered_blocks(&mut net, Clock::Own(9), blocks, at, |i, ns| {
                    let found = i >= begin + 900;
                    assert!(!found || ns <= 5_000_000, "{what}: block {i}: {ns} ns");
                    raised |= ns > 10_000_000;
                });
                let told = net.taken_anew() - before;
                assert_eq!(told, u64::from(raised), "{what}");
                times += told;
                let (off, missing) = in_place(&net, at(5 * (begin + 3_999)).0);
                assert!(off < 1_000 && missing == 0, "{what}: {off} off, {missing}");
            }
        }
    }
    assert!(times > 0, "some of them had raised it");
}

/// The clock of a source that is placed by its numbers is set back by a few milliseconds, and
/// put right after 20 s. Meanwhile its sound is waited for by as much more. From the first
/// block after it that is over, and whoever plays it is told.
#[test]
fn a_small_step_back_that_is_put_right_leaves_no_wait() {
    const LEN: i64 = 240;
    let begin = sample_at(by_own(0), RATE);
    let due = |i: i64| by_own(5 * (i + 1)) + 2_000_000;
    for back_ms in [4, 8, 12, 19] {
        let mut net = a_source();
        in_a_row(&mut net, begin, 4_000, due);
        let usual = net.own_need(due(4_000));
        let set = begin + 4_000 * LEN - back_ms * i64::from(RATE) / 1_000;
        in_a_row(&mut net, set, 4_000, |i| due(4_000 + i));
        let more = net.own_need(due(8_000)) - usual;
        assert!((more - back_ms * 1_000_000).abs() < 100_000, "{more} ns");
        assert_eq!(net.taken_anew(), 1, "{back_ms} ms back");
        in_a_row(&mut net, begin + 8_000 * LEN, 1, |_| due(8_000));
        assert!(net.own_need(due(8_000)) - usual < 100_000, "{back_ms} ms");
        assert_eq!(net.taken_anew(), 2, "{back_ms} ms back and right again");
        in_a_row(&mut net, begin + 8_001 * LEN, 2_000, |i| due(8_001 + i));
        assert!(net.own_need(due(10_001)) - usual < 100_000, "{back_ms} ms");
        assert_eq!(net.taken_anew(), 2, "{back_ms} ms: and that is all");
        assert_eq!(net.grade(), Some(Grade::Measured));
    }
}

/// The clock's name while the site has another leader.
const OTHER: Clock = Clock::Site(0xF0);

/// A source on the site's clock, 20 s into which its numbers, this machine's clock or both get
/// another name.
struct Names {
    net: NetIn,
    /// Blocks so far, and when the last one came.
    blocks: i64,
    came: i128,
}

impl Names {
    const LEN: i64 = 240;

    /// Twice in its first 20 s blocks come late, by up to 16 ms: that is what is learned.
    fn new() -> Self {
        let mut names = Self {
            net: a_source(),
            blocks: 0,
            came: 0,
        };
        names.until(20_000, |_| (SITE, SITE, 0));
        assert!(names.net.own_need(names.came) > 13_000_000);
        names
    }

    /// Blocks of 5 ms until `end` ms. `at` says what the numbers name and which clock is read
    /// here as each comes, and how many ms that is ahead of the numbers' time. Gives the first
    /// block that is not in the ring by its numbers, to the bit.
    fn until(&mut self, end: i64, at: impl Fn(i64) -> (Clock, Clock, i64)) -> Option<i64> {
        let reader = self.net.reader(0).expect("a channel");
        let mut lost = None;
        while 5 * self.blocks < end {
            let ms = 5 * self.blocks;
            let (source, here, ahead) = at(ms);
            let held_up = if ms == 5_000 || ms == 12_000 { 16 } else { 0 };
            // (What was held up comes together with what follows it.)
            self.came = (by_own(ms + held_up) + uneven(ms)).max(self.came);
            let first = sample_at(by_own(ms), RATE) - Self::LEN;
            let account = Account::taken(first, RATE, source).after(5_000_000);
            let row = vec![height(self.blocks); Self::LEN as usize];
            let now = self.came + i128::from(ahead) * 1_000_000;
            self.net.arrived(&account, &[&row], now, here);
            let mut got = vec![0f32; Self::LEN as usize];
            if !reader.read(first, &mut got).whole() || got != row {
                lost = lost.or(Some(self.blocks));
            }
            self.blocks += 1;
        }
        lost
    }
}

/// The site has another leader, for 13 s or for good, and the source and this machine say so
/// at different times, or the source names a clock of its own meanwhile. The time is the same,
/// or a millisecond off: every block is where its numbers have it, nothing is begun anew, and
/// what was learned of the way is still known.
#[test]
fn a_source_goes_on_while_its_clock_has_another_name_than_this_machines() {
    let own = Clock::Own(7);
    // (In ms: from when to when the source names another clock and which, and from when to when
    // another is read here.)
    let cases = [
        (
            "a stream on its own",
            (20_000, 33_000, own),
            (20_000, 33_000),
        ),
        ("a moment later", (20_030, 33_030, own), (20_000, 33_000)),
        ("a moment sooner", (20_000, 32_970, own), (20_050, 33_000)),
        (
            "the source keeps the old",
            (90_000, 90_000, own),
            (20_000, 33_000),
        ),
        ("the source lags", (33_000, 90_000, OTHER), (20_000, 90_000)),
        (
            "the machine lags",
            (20_000, 90_000, OTHER),
            (33_000, 90_000),
        ),
        ("both at once", (20_000, 33_000, OTHER), (20_000, 33_000)),
    ];
    for (what, (from, to, name), (turn, back)) in cases {
        for ahead in [0, 1, -1] {
            let what = format!("{what}, {ahead} ms ahead");
            let mut names = Names::new();
            let lost = names.until(45_000, |ms| {
                let source = if (from..to).contains(&ms) { name } else { SITE };
                match (turn..back).contains(&ms) {
                    true => (source, OTHER, ahead),
                    false => (source, SITE, 0),
                }
            });
            assert_eq!(lost, None, "{what}");
            assert_eq!(names.net.taken_anew(), 0, "{what}");
            assert_eq!(names.net.grade(), Some(Grade::Measured), "{what}");
            let learned = names.net.own_need(names.came);
            assert!(learned > 13_000_000, "{what}: {learned} ns learned");
        }
    }
}

/// The names differ for good: the source is taken by its numbers for as long as is set, then
/// by its arrivals. It goes on from the same place, across no more than a seam.
#[test]
fn a_source_whose_clock_keeps_another_name_is_taken_by_its_arrivals_in_the_end() {
    let mut names = Names::new();
    let at = |_| (Clock::Own(7), SITE, 0);
    assert_eq!(names.until(49_900, at), None);
    assert_eq!(names.net.grade(), Some(Grade::Measured));
    for end in (50_200..56_000).step_by(200) {
        names.until(end, at);
        let (off, missing) = in_place(&names.net, names.came);
        assert!(off < 1_000 && missing <= 960, "{end} ms: {off}, {missing}");
    }
    assert_eq!(names.net.grade(), Some(Grade::Estimated));
    assert_eq!(in_place(&names.net, names.came).1, 0);
    let moved = names.net.here(names.came).expect("fitted") - names.came;
    assert!(moved.abs() < 3_000_000, "moved by {moved} ns");
    // Not at all, if that is what is set.
    let mut names = Names::new();
    names.net.set_trust(TrustSettings {
        carry_ns: 0,
        ..TrustSettings::default()
    });
    names.until(21_000, at);
    assert_eq!(names.net.grade(), Some(Grade::Estimated));
}

/// The same while its way has been 6 ms slower for some seconds: its line lies where the numbers
/// were, not where that way is, so once it is quick again nothing looks late.
#[test]
fn a_source_taken_by_its_arrivals_while_its_way_is_slow_is_not_late_afterwards() {
    let mut net = a_source();
    let mut came = 0;
    for i in 0..14_000i64 {
        let ms = 5 * i;
        let slow = if (42_000..52_000).contains(&ms) { 6 } else { 0 };
        // (What was held up comes together with what follows it.)
        came = (by_own(ms + slow) + uneven(ms)).max(came);
        let source = if ms < 20_000 { SITE } else { Clock::Own(7) };
        let account = Account::taken(sample_at(by_own(ms), RATE) - 240, RATE, source);
        let account = account.after(5_000_000);
        let late = net.arrived(&account, &[vec![0.25f32; 240]], came, SITE);
        if (50_100..52_000).contains(&ms) {
            assert_eq!(net.grade(), Some(Grade::Estimated));
            assert!((5_500_000..8_500_000).contains(&late), "{ms} ms: {late} ns");
        } else if ms >= 52_100 {
            assert!(late < 2_500_000, "{ms} ms: {late} ns");
        }
    }
    assert_eq!(net.taken_anew(), 0);
    assert!(net.own_need(came) < 9_000_000, "{}", net.own_need(came));
}

/// The names differ for longer than its numbers are carried, and agree again: the source is
/// back at its numbers from that block on, across no more than a seam as on the way out.
/// Nothing begins anew, and what was learned of its way is known all the time.
#[test]
fn a_source_returns_to_its_numbers_when_the_names_agree_again() {
    for from in [20_000, 20_330] {
        let mut names = Names::new();
        let away = |ms: i64| match ms < from {
            true => (SITE, SITE, 0),
            false => (Clock::Own(7), SITE, 0),
        };
        for back in [60_000, 110_000] {
            names.until(back, away);
            assert_eq!(names.net.grade(), Some(Grade::Estimated), "{back} ms");
            // From the first block on, each is in the ring by its numbers.
            for end in (back + 100..back + 3_000).step_by(100) {
                assert_eq!(names.until(end, |_| (SITE, SITE, 0)), None, "{end} ms");
                let (off, missing) = in_place(&names.net, names.came);
                assert!(off < 1_000 && missing <= 960, "{end} ms: {off}, {missing}");
                let learned = names.net.own_need(names.came);
                assert!((12_000_000..20_000_000).contains(&learned), "{learned} ns");
            }
            assert_eq!(names.net.grade(), Some(Grade::Measured), "{back} ms");
            assert_eq!(names.net.taken_anew(), 0, "{back} ms");
        }
    }
}

/// Another name and another time: the source begins anew as with any other clock. Numbers that
/// are 5 s older, this machine's clock 100 ms on from the numbers' (and as far on when both
/// have one name again).
#[test]
fn a_clock_with_another_name_and_another_time_begins_the_source_anew() {
    let mut net = a_source();
    let at = |ms: i64| (by_own(ms) + uneven(ms), SITE);
    numbered_blocks(&mut net, SITE, 0..4_000, at, |_, _| {});
    let at = |ms: i64| (by_own(ms + 5_000) + uneven(ms), SITE);
    // (The time here goes on: so many blocks later.)
    numbered_blocks(&mut net, Clock::Own(7), 3_000..3_400, at, |_, _| {});
    assert_eq!(net.grade(), Some(Grade::Estimated));
    assert_eq!(net.taken_anew(), 1);
    let (off, missing) = in_place(&net, at(5 * 3_400).0);
    assert!(off < 1_000 && missing == 0, "{off} off, {missing} missing");

    let mut names = Names::new();
    names.until(20_300, |_| (SITE, OTHER, 100));
    assert_eq!(names.net.grade(), Some(Grade::Estimated));

    let mut names = Names::new();
    assert_eq!(names.until(25_000, |_| (SITE, OTHER, 0)), None);
    names.until(25_100, |_| (SITE, SITE, 100));
    assert_eq!(names.net.taken_anew(), 1);
}

/// A source at another rate is placed by its arrivals whatever its clock is called: no more is
/// missing at a change of the name than where a line is laid anew.
#[test]
fn a_source_at_another_rate_goes_on_under_another_name() {
    const SLOW: u32 = 44_100;
    let mut net = a_source();
    for i in 0..4_500i64 {
        let ms = 10 * i;
        let away = (20_000..33_000).contains(&ms);
        let (source, here) = match away {
            true => (Clock::Own(7), OTHER),
            false => (SITE, SITE),
        };
        let first = sample_at(by_own(ms), SLOW) - 441;
        let account = Account::taken(first, SLOW, source).after(10_000_000);
        let now = by_own(ms) + uneven(ms);
        net.arrived(&account, &[vec![0.25f32; 441]], now, here);
        if ms > 2_000 && i % 20 == 0 {
            let (off, missing) = in_place(&net, now);
            assert!(off < 2_000, "{ms} ms: {off} samples off");
            assert!(missing <= 720, "{ms} ms: {missing} samples missing");
        }
    }
    assert_eq!(net.grade(), Some(Grade::Estimated));
    assert_eq!(net.taken_anew(), 0);
}

/// A need of years for one block, as the network's or as the group's: the playing end stays
/// at the delay it had.
#[test]
fn a_delay_no_ring_holds_is_not_gone_to() {
    let (mut writer, reader) = ring(1 << 17);
    let mut out = CardOut::new(
        Edge::Site,
        RATE,
        RATE,
        vec![reader],
        FitSettings::default(),
        PlaySettings::default(),
        HoldSettings::default(),
    )
    .expect("a playing end");
    let step = i128::from(SECOND) * 480 / i128::from(RATE);
    let mut now = 100 * i128::from(SECOND);
    writer.write(
        idn_sound::time::sample_at(now, RATE) - i64::from(RATE),
        &vec![0.25f32; 2 * RATE as usize],
    );
    let years = 1_798_245_272_441_330_000;
    for i in 0..80 {
        let mut block = [0.0f32; 480];
        let odd = i == 40;
        let network = if odd { years } else { 20_000_000 };
        out.follow_group(if i == 50 { years } else { 60_000_000 });
        let needs = Delay::none().with(Part::Network, network);
        out.block(&mut [&mut block[..]], now, 0, SITE, needs);
        now += step;
        if i > 10 {
            assert_eq!(out.delay_ns(), 60_000_000, "block {i}");
            assert_eq!(block, [0.25; 480], "block {i}");
        }
    }
}

/// What a card did whose machine stood still now and then ([`stood_still`]).
struct Stood {
    /// Each block: when it was asked for, in milliseconds, how long after it was taken its
    /// sound was really heard, in nanoseconds, and the block.
    blocks: Vec<(i64, i64, [f32; 240])>,
    /// The most delay that was wanted.
    wanted_ns: i64,
    missing: u64,
    far_jumps: u64,
    moves: u64,
}

/// A source of a constant sound in blocks of 10 ms and a card with a buffer of two blocks of
/// 5 ms, for `ms` milliseconds. From each of `stands` on, for `long` milliseconds, nothing
/// runs: the card's buffer runs empty, and it tells of that when all goes on. It then asks for
/// two blocks at one moment and says that the first is heard now, though it begins to play 5 ms
/// later. What the source should have sent comes a moment after that.
fn stood_still(edge: Edge, group_ns: i64, stands: &[i64], long: i64, ms: i64) -> Stood {
    const MS: i64 = 1_000_000;
    let start = 100 * i128::from(SECOND);
    let zero = sample_at(start, RATE);
    let (mut writer, reader) = ring(1 << 16);
    let mut card = CardOut::new(
        edge,
        RATE,
        RATE,
        vec![reader],
        FitSettings::default(),
        PlaySettings::default(),
        HoldSettings::default(),
    )
    .expect("a playing end");
    card.follow_group(group_ns);
    let needs = Delay::none()
        .with(Part::Source, 10 * MS)
        .with(Part::Network, 5 * MS)
        .with(Part::Safety, 300_000);
    let mut stood = Stood {
        blocks: Vec::new(),
        wanted_ns: 0,
        missing: 0,
        far_jumps: 0,
        moves: 0,
    };
    // Up to when the sound was sent, and when the card's next block is really heard, in ms.
    let (mut sent, mut heard) = (0i64, 10i64);
    for t in 0..ms {
        if stands.iter().any(|s| (*s..*s + long).contains(&t)) {
            continue;
        }
        let says: &[i64] = if stands.iter().any(|s| *s + long == t) {
            card.card_fault();
            heard = t + 5;
            &[0, 5]
        } else if heard - 10 == t {
            &[10]
        } else {
            &[]
        };
        for held in says {
            let mut out = [0.0f32; 240];
            let now = start + i128::from(t * MS);
            let stated = card.block(&mut [&mut out[..]], now, held * MS, SITE, needs);
            // (The delay said to be played goes by how long the card is thought to hold it.)
            let more = (heard - t) * MS - stated.part(Part::Output);
            stood.blocks.push((t, card.delay_ns() + more, out));
            stood.wanted_ns = stood.wanted_ns.max(stated.total_ns());
            heard += 5;
        }
        while sent + 10 <= t {
            writer.write(zero + sent * i64::from(RATE / 1_000), &[0.25; 480]);
            sent += 10;
        }
    }
    let missing = card.player().missing(0).expect("a channel");
    stood.missing = missing.missing_samples;
    stood.far_jumps = card.player().stats().far_jumps;
    stood.moves = card.moves();
    stood
}

/// A program that stands still three times, a little longer than its card's buffer lasts or
/// much longer: the sound is at the delay wanted again a fifth of a second after each, was
/// never far from it, and what was not there is counted. By itself and in a group, on the
/// site's clock and on the card's own.
#[test]
fn a_card_that_ran_empty_is_at_its_delay_again_and_nothing_adds_up() {
    let stands = [6_000, 10_000, 14_000];
    for (edge, long) in [
        (Edge::Site, 20),
        (Edge::Site, 60),
        (Edge::Foreign, 20),
        (Edge::Foreign, 60),
    ] {
        for group_ns in [0, 50_000_000] {
            let stood = stood_still(edge, group_ns, &stands, long, 34_000);
            let what = format!("{edge:?}, {long} ms, group {group_ns} ns");
            assert!(stood.wanted_ns >= group_ns.max(30_000_000), "{what}");
            for (t, played, block) in stood.blocks.iter().filter(|b| b.0 > 3_000) {
                let off = played - stood.wanted_ns;
                let since = stands.iter().map(|s| t - s - long);
                let since = since.filter(|s| *s >= 0).min().unwrap_or(i64::MAX);
                let most = if since < 200 { 7_000_000 } else { 2_000_000 };
                assert!(off.abs() < most, "{what}, {t} ms: off by {off} ns");
                let whole = block.iter().all(|x| (x - 0.25).abs() < 0.01);
                assert!(whole || since < 40, "{what}, {t} ms: a hole or a step");
            }
            if long == 60 {
                // The two blocks that were asked for before the source went on.
                let missing = stood.missing;
                assert!((1..=3 * 720).contains(&missing), "{what}: {missing}");
            }
            let jumps = stood.far_jumps;
            assert!((3..=6).contains(&jumps), "{what}: {jumps}");
            let moves = if edge == Edge::Site { 3 } else { 0 };
            assert_eq!(stood.moves, moves, "{what}");
        }
    }
}

/// A card whose buffer runs empty all the time, also before its calls have settled after the
/// time before: the sound is never further from its delay than the card is wrong about how
/// long it holds it.
#[test]
fn a_card_that_runs_empty_all_the_time_does_not_fall_behind() {
    for every in [80, 250] {
        let stands: Vec<i64> = (0..30_000 / every).map(|k| 3_000 + k * every).collect();
        for edge in [Edge::Site, Edge::Foreign] {
            let stood = stood_still(edge, 50_000_000, &stands, 30, 33_000);
            for (t, played, _) in stood.blocks.iter().filter(|b| b.0 > 3_000) {
                let off = played - stood.wanted_ns;
                let what = format!("{edge:?}, every {every} ms, at {t} ms");
                assert!(off.abs() < 7_000_000, "{what}: off by {off} ns");
            }
        }
    }
}

/// Blocks of 5 ms on a way of 45 ms where 55 are waited, and every 400 ms nothing comes for 100
/// and then all of it. If the program stood still, card and all, that is not held against the
/// numbers. If it was the network, so much is lost by them that the source is played by its
/// arrivals. At the receiving end and at a receiver that only asks whose time to go by.
#[test]
fn what_a_stop_of_the_program_lost_is_no_fault_of_the_numbers() {
    const MS: i64 = 1_000_000;
    for program in [true, false] {
        let still = Arc::new(Still::default());
        let mut net = a_source();
        net.excused_by(still.clone());
        net.set_wait(NetWait::Fixed(55 * MS), 0);
        let mut ears = SoundJudge::new(TrustSettings::default(), Some(55 * MS));
        let start = 100 * i128::from(SECOND);
        let at = |ms: i64| start + i128::from(ms * MS);
        let mut block = 0i64;
        for ms in 0..20_000i64 {
            let stands = ms > 5_000 && ms % 400 < 100;
            if ms % 5 == 0 && !(stands && program) {
                still.called(at(ms), 10 * MS);
            }
            // (Whole at the end of its 5 ms, and 45 ms on its way.)
            while !stands && (block + 1) * 5 + 45 <= ms {
                let first = 100 * i64::from(RATE) + block * 240;
                let account = Account::taken(first, RATE, SITE).after(5_000_000);
                let (off, now) = ((ms - (block + 1) * 5) * MS, at(ms));
                net.arrived(&account, &[vec![0.25f32; 240]], now, SITE);
                let here = still.within(now - i128::from(off), now);
                ears.note(&account, 240, off, here, now);
                block += 1;
            }
        }
        let name = if program { "measured" } else { "not_believed" };
        assert_eq!(net.grade().map(Grade::name), Some(name));
        assert_eq!(ears.grade().map(Grade::name), Some(name));
        assert_eq!(net.taken_anew() == 0, program);
    }
}

/// Sound that comes 30 ms late while no card has called yet (the output isn't open, or nobody
/// plays it): as much is learned as where nobody is asked whether the program stood still.
#[test]
fn a_card_that_has_not_called_yet_excuses_no_lateness() {
    const MS: i64 = 1_000_000;
    for clock in [SITE, Clock::Own(9)] {
        let need = |asks: bool| {
            let mut net = a_source();
            if asks {
                net.excused_by(Arc::new(Still::default()));
            }
            let start = 100 * i128::from(SECOND);
            let mut now = start;
            for block in 0..30i64 {
                let first = 100 * i64::from(RATE) + block * 240;
                let account = Account::taken(first, RATE, clock).after(5_000_000);
                // (But the first: it tells where a clock of its own lies.)
                let late = if block == 0 { 0 } else { 30 * MS };
                now = start + i128::from((block + 1) * 5 * MS + late);
                net.arrived(&account, &[vec![0.25f32; 240]], now, SITE);
            }
            net.own_need(now)
        };
        let learned = need(true);
        assert!(learned > 30 * MS - 1_000, "{clock:?}: {learned} ns");
        assert_eq!(learned, need(false), "{clock:?}");
    }
}

/// A card that says in its first second that it holds 6 ms less than it does, in a group whose
/// delay is longer than its own: soon after that second is let go of, the sound is at the delay
/// wanted, and not 6 ms later for as many seconds.
#[test]
fn a_cards_first_second_leaves_no_delay_behind() {
    const MS: i64 = 1_000_000;
    for edge in [Edge::Site, Edge::Foreign] {
        let start = 100 * i128::from(SECOND);
        let (mut writer, reader) = ring(1 << 16);
        let mut card = CardOut::new(
            edge,
            RATE,
            RATE,
            vec![reader],
            FitSettings::default(),
            PlaySettings::default(),
            HoldSettings::default(),
        )
        .expect("a playing end");
        card.follow_group(50 * MS);
        let needs = Delay::none()
            .with(Part::Source, 10 * MS)
            .with(Part::Safety, 300_000);
        for t in (0..4_000i64).step_by(5) {
            if t % 10 == 0 {
                writer.write(sample_at(start, RATE) + (t - 10) * 48, &[0.25; 480]);
            }
            let mut out = [0.0f32; 240];
            let says = if t < 1_000 { 4 } else { 10 };
            let now = start + i128::from(t * MS);
            let stated = card.block(&mut [&mut out[..]], now, says * MS, SITE, needs);
            let off = card.delay_ns() - stated.total_ns();
            assert!(
                t < 1_600 || off.abs() < 2 * MS,
                "{edge:?}, {t} ms: off by {off} ns"
            );
        }
        assert_eq!(card.player().stats().far_jumps, 1, "{edge:?}");
    }
}

/// The clock a card is called by is set back by 12 ms: until its line is found again it seems
/// to hold its sound that much longer. Then the sound is at its usual delay at once: what was
/// never needed is not held.
#[test]
fn a_clock_set_back_leaves_no_delay_at_the_card() {
    const MS: i64 = 1_000_000;
    for edge in [Edge::Site, Edge::Foreign] {
        let start = 100 * i128::from(SECOND);
        let (mut writer, reader) = ring(1 << 16);
        let mut card = CardOut::new(
            edge,
            RATE,
            RATE,
            vec![reader],
            FitSettings::default(),
            PlaySettings::default(),
            HoldSettings::default(),
        )
        .expect("a playing end");
        let needs = Delay::none()
            .with(Part::Source, 10 * MS)
            .with(Part::Safety, 300_000);
        let (mut usual, mut most) = (0, 0);
        for t in (0..8_000i64).step_by(5) {
            if t % 10 == 0 {
                writer.write(sample_at(start, RATE) + (t - 10) * 48, &[0.25; 480]);
            }
            let mut out = [0.0f32; 240];
            let back = if t < 4_000 { 0 } else { 12 };
            let now = start + i128::from((t - back) * MS);
            let stated = card.block(&mut [&mut out[..]], now, 10 * MS, SITE, needs);
            if t == 3_995 {
                usual = stated.total_ns();
            }
            most = most.max(stated.total_ns());
            let off = card.delay_ns() - usual;
            assert!(t < 5_600 || off.abs() < MS, "{edge:?}, {t} ms: {off} ns");
        }
        assert!(most - usual > 10 * MS, "{edge:?}: {most}, usually {usual}");
        assert_eq!(card.overstated(), 1, "{edge:?}");
    }
}

/// A source that is placed by its arrivals makes no sound for 0.3 s, which is no pause to the
/// playing end, or for 2 s, which is one, and its numbers go on where they were. The line is
/// set where its sound comes now in both, and the sound is whole and at the delay wanted soon
/// after. Missing is what was not there for 0.3 s, and no more than the time that took; of the
/// 2 s, only the time it took.
#[test]
fn a_source_that_paused_is_placed_and_played_anew() {
    const MS: i64 = 1_000_000;
    const BEGIN: i64 = 8_000;
    for (gap, least, most) in [(300, 280, 580), (2_000, 0, 280)] {
        let mut net = a_source();
        let reader = net.reader(0).expect("a channel");
        let mut card = CardOut::new(
            Edge::Site,
            RATE,
            RATE,
            vec![reader],
            FitSettings::default(),
            PlaySettings::default(),
            HoldSettings::default(),
        )
        .expect("a playing end");
        let start = 100 * i128::from(SECOND);
        let (mut block, mut before) = (0i64, 0);
        for t in (0..BEGIN + gap + 4_000).step_by(5) {
            let now = start + i128::from(t * MS);
            if !(BEGIN..BEGIN + gap).contains(&t) {
                let account = Account::taken(1_000_000 + block * 240, RATE, Clock::Own(9));
                net.arrived(&account, &[vec![0.25f32; 240]], now, SITE);
                block += 1;
            }
            if t < 1_000 {
                continue;
            }
            let needs = net.needs(now).with(Part::Safety, 300_000);
            let mut out = [0.0f32; 240];
            let at = now + i128::from(MS);
            let stated = card.block(&mut [&mut out[..]], at, 5 * MS, SITE, needs);
            let missing = card.player().missing(0).expect("a channel").missing_samples as i64;
            if t == BEGIN - 5 {
                before = missing;
            }
            if t == BEGIN + gap + 3_995 {
                let missing = missing - before;
                let range = least * 48..=most * 48;
                assert!(range.contains(&missing), "{gap} ms: {missing} missing");
            }
            if t >= BEGIN + gap + 500 {
                // (A path's first allowance may still be held.)
                let off = card.delay_ns() - stated.total_ns();
                assert!((-MS..3 * MS).contains(&off), "{gap} ms, at {t}: {off} ns");
                let whole = out.iter().all(|x| (x - 0.25).abs() < 0.01);
                assert!(whole, "{gap} ms, at {t}: a hole");
            }
        }
        assert_eq!(net.taken_anew(), 0, "{gap} ms");
        assert_eq!(net.dead_moments().count, 0, "{gap} ms: it had paused");
    }
}
