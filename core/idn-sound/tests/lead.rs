//! A card that leads, in pretend time: what it takes goes through a block of work and
//! out of the same card again with no converter on the way, as long after it came in as
//! the playing end says. A second card on its own crystal follows the first.

use idn_sound::delay::{Delay, HoldSettings, Part};
use idn_sound::ends::CardOut;
use idn_sound::fit::FitSettings;
use idn_sound::lead::Lead;
use idn_sound::play::{Edge, PlaySettings};
use idn_sound::ring::ring;
use idn_sound::time::length_ns;
use idn_sound_bench::card::{Card, CardConfig, Wake};
use idn_sound_bench::measure::delay::delay as measured_delay;
use idn_sound_bench::sim::{SECOND, Sim};
use std::cell::RefCell;
use std::f64::consts::TAU;
use std::rc::Rc;

const RATE: u32 = 48_000;
const BLOCK: usize = 64;
const SECONDS: u64 = 40;

/// Forty tones with no common measure between 200 Hz and 6 kHz: one delay fits best.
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

#[derive(Default)]
struct Heard {
    tape: Vec<(u64, f32)>,
    played_ns: i64,
    stated: Delay,
    missing: u64,
    rises: u64,
    early: (u64, u64),
    drift: f64,
}

fn note(h: &mut Heard, out: &CardOut, now: u64) {
    h.stated = out.stated();
    h.played_ns = out.delay_ns();
    let missing = out.player().missing(0).expect("a channel").missing_samples;
    let rises = out.player().stats().rises;
    if now < 10 * SECOND {
        h.early = (missing, rises);
    }
    h.missing = missing - h.early.0;
    h.rises = rises - h.early.1;
    h.drift = out.drift_ppm();
}

fn measured_ns(h: &Heard, out_ppm: f64) -> f64 {
    let sent: Vec<f32> = h
        .tape
        .iter()
        .map(|(at, _)| many(*at as f64 / 1e9) as f32)
        .collect();
    let tape: Vec<f32> = h.tape.iter().map(|(_, x)| *x).collect();
    let found = measured_delay(&sent, &tape, 4_096).expect("the sound is found");
    (found.samples as f64 + found.fraction) / f64::from(RATE) * 1e9 * (1.0 - out_ppm * 1e-6)
}

/// The leading card `ppm` fast: in, a block's worth of waiting, and out of the same card.
/// With `other_ppm`, a second card that plays the same sound.
fn run(ppm: f64, other_ppm: Option<f64>) -> (Heard, Heard) {
    let mut sim = Sim::new();
    let (mut writer, reader) = ring(1 << 16);
    let (mut lead, led) = Lead::new(RATE, 0xCA4D, FitSettings::default());
    let mut same = CardOut::new(
        Edge::Site,
        RATE,
        RATE,
        vec![reader.clone()],
        FitSettings::default(),
        PlaySettings::default(),
        HoldSettings::default(),
    )
    .expect("a playing end");
    let heard = Rc::new(RefCell::new(Heard::default()));
    let block_ns = length_ns(BLOCK as i64, RATE);
    // What the path needs: the block the card fills before it hands it over, and a safety.
    let needs = Delay::none()
        .with(Part::Source, block_ns)
        .with(Part::Safety, 300_000);
    let card = CardConfig::new(RATE, BLOCK)
        .with_ppm(ppm)
        .with_latency(0, BLOCK)
        .with_wake(Wake::quiet())
        .with_seed(1);
    let tape_from = (SECONDS - 4) * SECOND;
    let (h, clock) = (heard.clone(), led.clone());
    Card::start(&mut sim, card, move |sim, cb| {
        let now = i128::from(sim.now());
        let block: Vec<f32> = (0..cb.frames)
            .map(|i| many(cb.captured_at(i) as f64 / 1e9) as f32)
            .collect();
        let first = lead.block(cb.frames, now);
        writer.write(first, &block);
        let Some(led_now) = clock.at(now) else {
            return;
        };
        let mut out = vec![0.0f32; BLOCK];
        same.block(&mut [&mut out[..]], led_now, block_ns, lead.clock(), needs);
        let mut h = h.borrow_mut();
        note(&mut h, &same, sim.now());
        if sim.now() >= tape_from {
            for (i, x) in out.iter().enumerate() {
                h.tape.push((cb.heard_at(i), *x));
            }
        }
    });

    let other = Rc::new(RefCell::new(Heard::default()));
    if let Some(other_ppm) = other_ppm {
        let mut out_card = CardOut::new(
            Edge::Foreign,
            RATE,
            RATE,
            vec![reader],
            FitSettings::default(),
            PlaySettings::default(),
            HoldSettings::default(),
        )
        .expect("a playing end");
        let card = CardConfig::new(RATE, BLOCK)
            .with_ppm(other_ppm)
            .with_latency(0, BLOCK)
            .with_wake(Wake::quiet())
            .with_seed(2);
        let h = other.clone();
        Card::start(&mut sim, card, move |sim, cb| {
            let Some(led_now) = led.at(i128::from(sim.now())) else {
                return;
            };
            let mut out = vec![0.0f32; BLOCK];
            out_card.block(&mut [&mut out[..]], led_now, block_ns, led.clock(), needs);
            let mut h = h.borrow_mut();
            note(&mut h, &out_card, sim.now());
            if sim.now() >= tape_from {
                for (i, x) in out.iter().enumerate() {
                    h.tape.push((cb.heard_at(i), *x));
                }
            }
        });
    }
    sim.run_until(SECONDS * SECOND);
    drop(sim);
    let take = |h: Rc<RefCell<Heard>>| Rc::try_unwrap(h).ok().expect("over").into_inner();
    (take(heard), take(other))
}

#[test]
fn a_leading_card_plays_what_it_took_with_no_converter_and_as_late_as_it_says() {
    for ppm in [0.0, 80.0, -120.0] {
        let (h, _) = run(ppm, None);
        let measured = measured_ns(&h, ppm);
        println!(
            "{ppm} ppm: played {} ns, measured {measured:.0} ns, {:?}",
            h.played_ns, h.stated
        );
        assert_eq!(h.stated.part(Part::Converter), 0, "{ppm}");
        assert_eq!((h.missing, h.rises), (0, 0), "{ppm}");
        // Against its own count the card has no drift, however far its crystal is off.
        assert!(h.drift.abs() < 1.0, "{ppm}: {}", h.drift);
        let off = measured - h.played_ns as f64;
        assert!(off.abs() < 12_000.0, "{ppm}: off by {off} ns");
        // The source's block, the playing block, the card and the safety: 1.3 ms each
        // and 0.3 ms.
        let ms = h.stated.total_ns() as f64 / 1e6;
        assert!((4.2..4.5).contains(&ms), "{ppm}: {ms} ms: {:?}", h.stated);
    }
}

#[test]
fn a_second_card_follows_the_leading_one() {
    let (lead, other) = run(60.0, Some(-45.0));
    assert_eq!((lead.missing, lead.rises), (0, 0));
    assert_eq!((other.missing, other.rises), (0, 0));
    // Its drift is told against the leading card: 105 parts in a million slower.
    assert!((other.drift - 105.0).abs() < 2.0, "{}", other.drift);
    let measured = measured_ns(&other, -45.0);
    let off = measured - other.played_ns as f64;
    println!(
        "second card: played {} ns, measured {measured:.0}",
        other.played_ns
    );
    assert!(off.abs() < 8_000.0, "off by {off} ns");
}

/// The leading card loses 60 ms, twice: from its next block on the timeline is its count again,
/// and not where it would be had nothing been lost.
#[test]
fn the_timeline_is_the_cards_count_again_after_a_fault() {
    let (mut lead, led) = Lead::new(RATE, 0xCA4D, FitSettings::default());
    let (mut lost_ns, mut frames) = (0i128, 0i64);
    for k in 1..=20 * i64::from(RATE) / BLOCK as i64 {
        if k % 6_000 == 0 {
            lost_ns += 60_000_000;
            lead.card_fault();
        }
        frames += BLOCK as i64;
        let count = i128::from(length_ns(frames, RATE));
        // (Each call a little late, as calls are.)
        let now = i128::from(5 * SECOND) + lost_ns + count + i128::from(k % 7) * 10_000;
        lead.block(BLOCK, now);
        let off = led.at(now).expect("it leads") - count;
        assert!(off.abs() < 150_000, "block {k}: off by {off} ns");
    }
}
