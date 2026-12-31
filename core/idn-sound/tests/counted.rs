//! Sources that give no numbers, in pretend time: counted where they are received, fitted
//! by their arrivals and played by a card on the site clock. What a sender's hiccup costs,
//! and what the delay does after it, for senders that stamp their blocks as they send them,
//! as their sound is taken, or not at all.

use idn_sound::counted::Counted;
use idn_sound::delay::{HoldSettings, LearnSettings, Part};
use idn_sound::ends::{CardOut, NetIn};
use idn_sound::fit::FitSettings;
use idn_sound::play::{Edge, PlaySettings};
use idn_sound::ring::ring;
use idn_sound::take::TakeSettings;
use idn_sound::time::{Clock, Ns, SampleNo};

const RATE: u32 = 48_000;
/// 10 ms, a source's block; the card's is 1 ms.
const LEN: i64 = 480;
const MS: Ns = 1_000_000;
/// Samples in a millisecond.
const PER_MS: i64 = 48;
const SITE: Clock = Clock::Site(0x51DE);
/// When sample 0 is taken, by this machine's clock and by the source's stamps.
const START: Ns = 1_000_000 * MS;
const STAMPS: Ns = 1_700_000_000_000 * MS;

/// The sound: a level that rises for ten seconds and begins again, so what is heard tells
/// when it was taken.
const PERIOD: i64 = 10 * RATE as i64;
const RISE: f64 = 1e-6;

fn height(sample: SampleNo) -> f32 {
    ((sample.rem_euclid(PERIOD) + 1) as f64 * RISE) as f32
}

/// What a source's stamps say.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stamps {
    /// When it sent the block, less the block's length.
    Sent,
    /// When the block's first sample was taken.
    Taken,
    None,
}

/// A block: its first sample, its stamp, and when it arrives, from [`START`] on.
struct Block {
    taken: SampleNo,
    stamp: Option<Ns>,
    arrives: Ns,
}

/// What a source sends in `seconds`, each block a millisecond on its way. It is held up at
/// each moment of `held` for so long (both in ms), and then sends all it has at once. None
/// of the sound of the stretches in `lost` is ever sent.
fn sent(stamps: Stamps, seconds: i64, held: &[(i64, i64)], lost: &[(i64, i64)]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut taken_ms = 0;
    while taken_ms < seconds * 1_000 {
        if let Some((_, long)) = lost.iter().find(|(at, _)| *at == taken_ms) {
            taken_ms += long;
        }
        let due = taken_ms + 10;
        let at = held
            .iter()
            .find(|(at, long)| (*at..at + long).contains(&due))
            .map_or(due, |(at, long)| at + long);
        let stamp = match stamps {
            Stamps::Sent => Some(at - 10),
            Stamps::Taken => Some(taken_ms),
            Stamps::None => None,
        };
        blocks.push(Block {
            taken: taken_ms * PER_MS,
            stamp: stamp.map(|ms| STAMPS + Ns::from(ms) * MS),
            arrives: Ns::from(at + 1) * MS,
        });
        taken_ms += 10;
    }
    blocks
}

/// What was played, one entry for each millisecond.
struct Heard {
    /// Samples that were not there when they were due, so far.
    missing: Vec<u64>,
    /// The delay played, in ms.
    delay: Vec<f64>,
    /// How long ago the sound that is heard was taken, in ms.
    age: Vec<f64>,
}

impl Heard {
    /// Milliseconds of sound that were missing between two moments, in ms.
    fn missing(&self, from: usize, to: usize) -> f64 {
        (self.missing[to] - self.missing[from]) as f64 / PER_MS as f64
    }

    /// The sound heard at `ms` is as old as the delay says, and the way here.
    fn in_place(&self, ms: usize) {
        let off = self.age[ms] - self.delay[ms];
        assert!((-1.0..3.0).contains(&off), "at {ms} ms: {off} ms off");
    }
}

fn play(blocks: &[Block], seconds: usize) -> Heard {
    let (writer, reader) = ring(1 << 16);
    let mut net = NetIn::new(
        RATE,
        vec![writer],
        LearnSettings::default(),
        FitSettings::default(),
        TakeSettings::default(),
    );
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
    let mut counted = Counted::default();
    let mut blocks = blocks.iter().peekable();
    let mut heard = Heard {
        missing: Vec::new(),
        delay: Vec::new(),
        age: Vec::new(),
    };
    for ms in 0..seconds as i64 * 1_000 {
        let since = Ns::from(ms) * MS;
        while let Some(b) = blocks.next_if(|b| b.arrives <= since) {
            let now = START + b.arrives;
            let row: Vec<f32> = (0..LEN).map(|i| height(b.taken + i)).collect();
            let account = counted.account(b.stamp, RATE, row.len(), now);
            net.arrived(&account, &[row], now, SITE);
        }
        let mut out = [0f32; PER_MS as usize];
        if net.wrote() {
            let now = START + since;
            let needs = net.needs(now).with(Part::Safety, 300_000);
            card.block(&mut [&mut out[..]], now, 0, SITE, needs);
        }
        let missing = card.player().missing(0).map_or(0, |m| m.missing_samples);
        heard.missing.push(missing);
        heard.delay.push(card.delay_ns() as f64 / 1e6);
        let taken = (f64::from(out[0]) / RISE).round() as i64 - 1;
        let age = (ms * PER_MS - taken).rem_euclid(PERIOD);
        heard.age.push(age as f64 / PER_MS as f64);
    }
    assert_eq!(net.taken_anew(), 0, "one source all along");
    heard
}

/// A sender is held up for 25 ms once and then sends all it has. Whatever its stamps say,
/// no more is missing than what could not be there in time, with a block's edge. The delay
/// rises to cover such a hiccup, and two minutes later it is no longer than it was.
#[test]
fn a_sender_that_is_held_up_once_loses_nothing_for_good() {
    for stamps in [Stamps::Sent, Stamps::Taken, Stamps::None] {
        let heard = play(&sent(stamps, 160, &[(24_000, 25)], &[]), 160);
        let before = heard.delay[23_900];
        assert_eq!(heard.missing(2_000, 23_900), 0.0, "{stamps:?}");
        // (10 ms are allowed for at first.)
        let lost = heard.missing(23_900, 25_000);
        assert!((10.0..20.0).contains(&lost), "{stamps:?}: {lost} ms");
        assert_eq!(heard.missing(25_000, 159_000), 0.0, "{stamps:?}: after it");
        let rise = heard.delay[26_000] - before;
        assert!((3.0..17.0).contains(&rise), "{stamps:?}: {rise} ms longer");
        assert!(heard.delay[158_000] <= before + 0.5, "{stamps:?}");
        for ms in [23_000, 26_000, 57_000, 97_000, 128_000, 158_000] {
            heard.in_place(ms);
        }
    }
}

/// It is held up like that again and again: from the third time on nothing is missing, and
/// the delay does not grow with each.
#[test]
fn hiccups_that_come_again_are_covered() {
    let held: Vec<_> = (2..9).map(|i| (i * 10_000 + 4_000, 25)).collect();
    for stamps in [Stamps::Sent, Stamps::Taken, Stamps::None] {
        let heard = play(&sent(stamps, 100, &held, &[]), 100);
        let lost = heard.missing(23_900, 36_000);
        assert!(lost < 30.0, "{stamps:?}: {lost} ms in the first two");
        assert_eq!(heard.missing(36_000, 99_000), 0.0, "{stamps:?}");
        let (second, last) = (heard.delay[36_000], heard.delay[98_000]);
        assert!(last <= second + 0.5, "{stamps:?}: {second}, then {last} ms");
        heard.in_place(97_000);
    }
}

/// 25 ms of the sound are lost at its source, twice: each hole is as long as that (and the
/// end of the block before it, which the converter had not handed on), and the delay stays
/// what it was.
#[test]
fn sound_that_is_lost_leaves_a_hole_of_its_length() {
    let blocks = sent(Stamps::Taken, 50, &[], &[(24_000, 25), (34_025, 25)]);
    let heard = play(&blocks, 50);
    let before = heard.delay[23_900];
    for from in [23_900, 33_900] {
        let lost = heard.missing(from, from + 1_100);
        assert!((24.0..28.0).contains(&lost), "{lost} ms");
        for ms in [from + 200, from + 1_100, from + 5_000] {
            let delay = heard.delay[ms];
            assert!((delay - before).abs() < 0.3, "{before}, then {delay} ms");
        }
        heard.in_place(from + 3_000);
    }
    assert_eq!(heard.missing(35_000, 49_000), 0.0);
}

/// A source without stamps pauses for 100 ms: that is no lateness to be waited for from
/// then on. Its sound is heard again after a moment, at the delay it had.
#[test]
fn a_pause_without_stamps_is_no_lateness() {
    let heard = play(&sent(Stamps::None, 60, &[], &[(24_000, 100)]), 60);
    let before = heard.delay[23_900];
    let lost = heard.missing(23_900, 25_000);
    assert!((100.0..800.0).contains(&lost), "{lost} ms");
    assert_eq!(heard.missing(25_000, 59_000), 0.0);
    for ms in [25_500, 40_000, 58_000] {
        assert!(heard.delay[ms] <= before + 0.5, "{} ms", heard.delay[ms]);
        heard.in_place(ms);
    }
}

/// A sender on an ordinary thread is 5 to 10 ms late every few seconds from the start:
/// what is allowed for such a source at first covers it, and what is learned after.
#[test]
fn a_sender_that_is_often_a_little_late_is_covered_from_the_start() {
    let late = [7, 9, 5, 10, 8];
    let held: Vec<_> = (0..21)
        .map(|i| (2_000 + 4_300 * i, late[i as usize % 5]))
        .collect();
    for stamps in [Stamps::Sent, Stamps::Taken, Stamps::None] {
        let heard = play(&sent(stamps, 100, &held, &[]), 100);
        assert_eq!(heard.missing(1_500, 99_000), 0.0, "{stamps:?}");
        assert!(heard.delay[98_000] < 30.0, "{stamps:?}");
        heard.in_place(97_000);
    }
}

/// One that begins to be late once its first allowance is over: the first late send costs
/// some sound, and none after it.
#[test]
fn a_sender_that_begins_to_be_late_costs_one_late_send() {
    let held: Vec<_> = (0..8).map(|i| (150_000 + 5_000 * i, 9)).collect();
    let heard = play(&sent(Stamps::None, 190, &held, &[]), 190);
    assert!(heard.delay[149_000] < heard.delay[30_000] - 5.0);
    assert_eq!(heard.missing(2_000, 149_900), 0.0);
    let first = heard.missing(149_900, 151_000);
    assert!((3.0..12.0).contains(&first), "{first} ms");
    assert_eq!(heard.missing(151_000, 189_000), 0.0);
}
