//! A source on another clock, heard over a network, in pretend time: a network that is
//! slower for a while is lateness and moves nothing; a clock that is set or drifts is
//! followed.

use idn_sound::delay::{LearnSettings, Part};
use idn_sound::ends::NetIn;
use idn_sound::fit::FitSettings;
use idn_sound::ring::{Reader, ring};
use idn_sound::take::TakeSettings;
use idn_sound::time::{Account, Clock, sample_at};

const RATE: u32 = 48_000;
/// 5 ms.
const LEN: usize = 240;
const MS: i128 = 1_000_000;
const START: i128 = 100_000 * MS;
const HERE: Clock = Clock::Site(0x51DE);

/// The height of block `i`: each of a hundred in a row another.
fn height(i: i64) -> f32 {
    (i.rem_euclid(100) + 1) as f32 / 200.0
}

/// A source whose blocks arrive one every 5 ms.
struct Source {
    net: NetIn,
    reader: Reader,
    /// Blocks so far.
    sent: i64,
    /// What its numbers have been moved by, in samples.
    moved: i64,
    /// How long it made no sound for, ns: every block since comes that much later.
    paused: i128,
    ppm: f64,
    /// When the last block came: none comes before the one ahead of it.
    came: i128,
}

impl Source {
    fn new(ppm: f64) -> Self {
        let (writer, reader) = ring(1 << 16);
        let net = NetIn::new(
            RATE,
            vec![writer],
            LearnSettings::default(),
            FitSettings::default(),
            TakeSettings::default(),
        );
        Self {
            net,
            reader,
            sent: 0,
            moved: 0,
            paused: 0,
            ppm,
            came: START,
        }
    }

    /// When the last block sent was there at the earliest.
    fn now(&self) -> i128 {
        START + self.paused + (self.sent as f64 * 5e6 * (1.0 + self.ppm * 1e-6)).round() as i128
    }

    /// The next block arrives, `late_ms` later than it could.
    fn next(&mut self, late_ms: i128) {
        let first = self.sent * LEN as i64 + self.moved;
        let account = Account::taken(first, RATE, Clock::Own(7));
        let block = vec![height(self.sent); LEN];
        self.sent += 1;
        self.came = self.came.max(self.now() + late_ms * MS);
        self.net.arrived(&account, &[block], self.came, HERE);
    }

    /// Whether the last block's sound is where its earliest arrival puts it, to within the
    /// third of a block to either side of what is looked at.
    fn in_place(&self) -> bool {
        let mut got = [0f32; LEN / 3];
        let from = sample_at(self.now(), RATE) - 2 * got.len() as i64;
        let want = height(self.sent - 1);
        self.reader.read(from, &mut got).whole() && got.iter().all(|x| (x - want).abs() < 0.002)
    }
}

/// All blocks 8 ms later for two seconds in every ten: the sound stays at its numbers, and
/// the delay learns it.
#[test]
fn a_busy_network_moves_no_numbers() {
    let mut s = Source::new(0.0);
    for i in 0..45 * 200 {
        s.next(if i % 2_000 >= 1_600 { 8 } else { 0 });
        assert!(i < 200 || s.in_place(), "block {i}");
    }
    let needs = s.net.needs(s.came).part(Part::Network) as f64 / 1e6;
    assert!((needs - 8.0).abs() < 0.1, "{needs} ms");
}

/// The source's numbers jump by half a second: ahead it is followed within a second, back
/// within one and a half.
#[test]
fn a_clock_that_is_set_is_followed() {
    for (moved, blocks) in [(24_000, 200), (-24_000, 300)] {
        let mut s = Source::new(0.0);
        // (In the middle of what the fit looks at in one go.)
        for _ in 0..2_050 {
            s.next(0);
        }
        assert!(s.in_place());
        s.moved = moved;
        for _ in 0..blocks {
            s.next(0);
        }
        for i in 0..600 {
            s.next(0);
            assert!(s.in_place(), "{moved}: block {i} after it");
        }
    }
}

/// The source's own time is set back while it sends: it waits until that is where it was, and
/// its numbers go on. Its sound is in its place again within a quarter of a second, and the
/// time it was silent for is not waited for.
#[test]
fn a_source_that_waited_for_its_own_time_is_heard_soon() {
    for silent_ms in [100, 300, 1_000, 3_000] {
        let mut s = Source::new(0.0);
        for _ in 0..2_050 {
            s.next(0);
        }
        assert!(s.in_place());
        s.paused = silent_ms * MS;
        for i in 0..1_000 {
            s.next(0);
            assert!(i < 50 || s.in_place(), "{silent_ms} ms: block {i} after it");
            let needs = s.net.needs(s.came).part(Part::Network);
            assert!(needs < 5_000_000, "{silent_ms} ms: block {i}: {needs} ns");
        }
    }
}

/// A source 50 parts in a million fast or slow is where it belongs after a minute.
#[test]
fn a_drift_is_followed() {
    for ppm in [50.0, -50.0] {
        let mut s = Source::new(ppm);
        for i in 0..60 * 200 {
            s.next(0);
            assert!(i < 1_000 || s.in_place(), "{ppm}: block {i}");
        }
    }
}
