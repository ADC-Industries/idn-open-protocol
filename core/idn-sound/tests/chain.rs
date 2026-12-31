//! A whole chain in pretend time: a card takes sound, a network carries it, a ring holds
//! it, another card plays it. The delay the engine states is the delay that is heard, at
//! every sample.

use idn_sound::delay::{Delay, LearnSettings, Learned, Part};
use idn_sound::ring::ring;
use idn_sound::time::{Account, Clock, length_ns};
use idn_sound_bench::card::{Card, CardConfig, Wake};
use idn_sound_bench::measure::delay::delay as measured_delay;
use idn_sound_bench::net::{Link, NetConfig};
use idn_sound_bench::sim::{MS, SECOND, Sim, US};
use std::cell::RefCell;
use std::rc::Rc;

const RATE: u32 = 48_000;
const BLOCK: usize = 64;
const SITE: Clock = Clock::Site(0x51DE);

/// The sound at the source: noise in which every sample follows from its own number, so
/// a sample heard at the wrong place shows, and a correlation finds one clear place.
fn sound(n: i64) -> f32 {
    let mut z = (n as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 40) as f32 / (1u64 << 24) as f32 - 0.5
}

/// What the playing side knows and has heard.
struct Heard {
    learned: Learned,
    /// The delay in force, in samples. `None` while it is still being learned.
    delay: Option<(Delay, i64)>,
    /// Output samples compared, and how many of them were not the sample the stated
    /// delay says.
    compared: u64,
    wrong: u64,
    missing: u64,
    /// The output from the first compared sample on, and that sample's number.
    tape: Vec<f32>,
    tape_from: Option<i64>,
}

/// Runs the chain for `seconds` after `learn_s` seconds of learning, and gives what the
/// playing side heard.
fn run(net: NetConfig, source_wake: Wake, learn_s: u64, seconds: u64) -> Rc<RefCell<Heard>> {
    let mut sim = Sim::new();
    let (mut writer, reader) = ring(1 << 16);
    let heard = Rc::new(RefCell::new(Heard {
        learned: Learned::new(LearnSettings::default()),
        delay: None,
        compared: 0,
        wrong: 0,
        missing: 0,
        tape: Vec::new(),
        tape_from: None,
    }));

    // The network, and the receiving side: note the arrival, put the block at its place.
    let h = heard.clone();
    type Packet = ([u8; 25], Vec<f32>);
    let link: Link<Packet> = Link::new(net, move |sim: &mut Sim, (bytes, samples): Packet, _| {
        let account = Account::from_bytes(&bytes).expect("an account");
        assert!(account.clock.same_as(&SITE));
        h.borrow_mut()
            .learned
            .arrived(&account, i128::from(sim.now()));
        writer.write(account.first, &samples);
    });

    // The source: a card on the site clock, so its frame numbers are sample numbers.
    // Each block goes out when it is whole, which its account says.
    let block_ns = length_ns(BLOCK as i64, RATE) as u32;
    let source = CardConfig::new(RATE, BLOCK)
        .with_wake(source_wake)
        .with_seed(1);
    Card::start(&mut sim, source, move |sim, cb| {
        let first = cb.first_frame as i64;
        let samples: Vec<f32> = (0..cb.frames as i64).map(|i| sound(first + i)).collect();
        let account = Account::taken(first, RATE, SITE).after(block_ns);
        link.send(sim, (account.to_bytes(), samples));
    });

    // The player: a card on the site clock with one block of output room. It asks the
    // ring for the samples whose time has come: the number being heard, less the delay.
    let out_latency = BLOCK;
    let player = CardConfig::new(RATE, BLOCK)
        .with_latency(0, out_latency)
        .with_wake(Wake::quiet())
        .with_seed(2);
    let h = heard.clone();
    let learn_until = learn_s * SECOND;
    Card::start(&mut sim, player, move |sim, cb| {
        let mut h = h.borrow_mut();
        if h.delay.is_none() && sim.now() >= learn_until {
            // The one decision, from what each part says.
            let need = h.learned.need(i128::from(sim.now()));
            let d = Delay::none()
                .with(Part::Source, i64::from(block_ns))
                .with(Part::Network, need)
                .with(Part::Block, i64::from(block_ns))
                .with(Part::Output, length_ns(out_latency as i64, RATE))
                .with(Part::Safety, (300 * US) as i64);
            h.delay = Some((d, d.samples(RATE)));
        }
        let Some((_, delay)) = h.delay else { return };
        // The number of the first output frame of this callback as it is heard.
        let heard_first = (cb.first_frame + cb.frames as u64 + out_latency as u64) as i64;
        let mut out = [0.0f32; BLOCK];
        let found = reader.read(heard_first - delay, &mut out);
        h.missing += found.missing as u64;
        for (i, s) in out.iter().enumerate() {
            h.compared += 1;
            if *s != sound(heard_first - delay + i as i64) {
                h.wrong += 1;
            }
        }
        if h.tape_from.is_none() {
            h.tape_from = Some(heard_first);
        }
        if h.tape.len() < 4 * RATE as usize {
            h.tape.extend_from_slice(&out);
        }
    });

    sim.run_until((learn_s + seconds) * SECOND);
    heard
}

/// The delay of the taped output against the sound at the source, measured the way a
/// recording from real cards is: by correlation.
fn measured(h: &Heard) -> i64 {
    let from = h.tape_from.expect("something was heard");
    let sent: Vec<f32> = (0..h.tape.len() as i64).map(|i| sound(from + i)).collect();
    let found = measured_delay(&sent, &h.tape, 8_192).expect("the sound is found");
    found.samples
}

#[test]
fn on_a_cable_the_stated_delay_is_the_heard_delay_at_every_sample() {
    let heard = run(NetConfig::wired().with_seed(3), Wake::quiet(), 20, 600);
    let h = heard.borrow();
    let (delay, samples) = h.delay.expect("a delay was decided");
    // Ten minutes of sound, every sample at its place.
    assert_eq!(h.compared, 600 * u64::from(RATE));
    assert_eq!((h.wrong, h.missing), (0, 0), "{delay:?}");
    // Measured as a recording would be: the same figure.
    assert_eq!(measured(&h), samples);
    // And it is small: two blocks, the output's block, and under a millisecond of
    // network and safety.
    let ms = delay.total_ns() as f64 / 1e6;
    assert!((4.0..5.2).contains(&ms), "{ms} ms: {delay:?}");
    assert!(delay.part(Part::Network) < (700 * US) as i64, "{delay:?}");
}

#[test]
fn with_no_network_between_the_delay_is_three_blocks_and_the_safety() {
    let heard = run(NetConfig::ideal(), Wake::EVEN, 6, 60);
    let h = heard.borrow();
    let (delay, samples) = h.delay.expect("a delay was decided");
    assert_eq!((h.wrong, h.missing), (0, 0));
    assert_eq!(delay.part(Part::Network), 0);
    // 3 blocks of 64 and 300 µs, rounded up to whole samples.
    assert_eq!(samples, 3 * 64 + 15);
    assert_eq!(measured(&h), samples);
}

#[test]
fn on_a_wireless_path_what_is_missing_is_counted_and_nothing_is_ever_wrong() {
    let heard = run(NetConfig::wifi().with_seed(4), Wake::quiet(), 60, 600);
    let h = heard.borrow();
    let (delay, samples) = h.delay.expect("a delay was decided");
    // The network part was learned: several milliseconds, not the worst spike.
    let network = delay.part(Part::Network);
    assert!(
        (5 * MS as i64..45 * MS as i64).contains(&network),
        "{delay:?}"
    );
    // Lost and very late packets are missing sound: silence, counted. A sample that is
    // heard is always the right one.
    assert_eq!(h.wrong, h.missing, "every wrong sample is a missing one");
    let share = h.missing as f64 / h.compared as f64;
    assert!(share > 0.0 && share < 0.02, "{share}");
    assert_eq!(measured(&h), samples);
}
