//! The sample timeline, and the account a block of sound carries.
//!
//! Site time is counted in nanoseconds (as the site clock gives it). At a rate, sample
//! number `n` is the sample that begins at `n / rate` seconds of site time. Two machines
//! on the site clock give the same number to the same moment, so sound from both is put
//! together by number, with nothing to convert or to learn.

use std::sync::atomic::{AtomicU64, Ordering};

/// A sample's place on the timeline of its clock, at its rate.
pub type SampleNo = i64;

/// Nanoseconds of a clock.
pub type Ns = i128;

const SECOND: i128 = 1_000_000_000;

/// `n` in 64 bits. What doesn't fit is the largest or the smallest that does, never what a
/// cut leaves of it: a time that is far off stays one.
pub(crate) fn fitted(n: i128) -> i64 {
    n.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// The number of the sample that is sounding at `ns`, at `rate` Hz.
pub fn sample_at(ns: Ns, rate: u32) -> SampleNo {
    fitted(ns.saturating_mul(i128::from(rate)).div_euclid(SECOND))
}

/// The moment sample `n` begins, at `rate` Hz: the first nanosecond that belongs to it,
/// so `sample_at(start_of(n, rate), rate)` is `n`.
pub fn start_of(n: SampleNo, rate: u32) -> Ns {
    let rate = i128::from(rate.max(1));
    // Rounded up: the first whole nanosecond at or after the sample's exact start.
    (i128::from(n) * SECOND + rate - 1).div_euclid(rate)
}

/// A length in samples at `rate` Hz, as nanoseconds, rounded to the nearest.
pub fn length_ns(samples: i64, rate: u32) -> i64 {
    let rate = i128::from(rate.max(1));
    fitted((i128::from(samples) * SECOND + rate / 2).div_euclid(rate))
}

/// A length in nanoseconds as samples at `rate` Hz, rounded up: a delay must never come
/// out shorter than asked.
pub fn samples_up(ns: i64, rate: u32) -> i64 {
    fitted((i128::from(ns) * i128::from(rate) + SECOND - 1).div_euclid(SECOND))
}

/// The number of the same moment at another rate: where sample `n` at `from` Hz begins,
/// counted in samples at `to` Hz, rounded down.
pub fn at_rate(n: SampleNo, from: u32, to: u32) -> SampleNo {
    fitted((i128::from(n) * i128::from(to)).div_euclid(i128::from(from.max(1))))
}

/// Which clock a block's numbers belong to.
///
/// Sound from two sources is put together by number only when both name the same clock.
/// A receiver compares; it never assumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Clock {
    /// A clock nothing is known of: its numbers mean something to whoever made them
    /// only, and are never the same as another's.
    #[default]
    Unlocked,
    /// A site clock, named by the mark of its grandmaster.
    Site(u64),
    /// A machine's or a card's own clock, named by a word of its own.
    Own(u64),
    /// No clock at all: a count of the samples of a source that gives no numbers, made
    /// where it is received ([`crate::counted`]) and named by a word of its own. The word
    /// is one of this program's only, so such an account never goes over the wire
    /// ([`Account::to_bytes`]).
    Counted(u64),
}

impl Clock {
    /// Whether numbers of this clock and of `other` mean the same moments.
    pub fn same_as(&self, other: &Clock) -> bool {
        match (self, other) {
            (Clock::Site(a), Clock::Site(b)) => a == b,
            (Clock::Own(a), Clock::Own(b)) => a == b,
            (Clock::Counted(a), Clock::Counted(b)) => a == b,
            _ => false,
        }
    }

    /// Whether its numbers are a count made where the sound is received.
    pub fn is_counted(&self) -> bool {
        matches!(self, Clock::Counted(_))
    }
}

/// What a block of sound says of itself, beside its samples.
///
/// `first` is the place of the block's first sample: the moment that sound was at the
/// source (a card's input delay already taken off). It never changes on the way. What
/// stages do to the sound takes time, and each adds that to `added_ns`: so at any point
/// the sound is known to be at least `added_ns` behind its numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    /// The place of the block's first sample.
    pub first: SampleNo,
    /// Samples a second.
    pub rate: u32,
    /// The clock the numbers belong to.
    pub clock: Clock,
    /// What the stages so far have added, in nanoseconds.
    pub added_ns: u32,
}

/// The length of an account on the wire.
pub const ACCOUNT_BYTES: usize = 25;

impl Account {
    /// The account of sound just taken at a source.
    pub fn taken(first: SampleNo, rate: u32, clock: Clock) -> Self {
        Self {
            first,
            rate,
            clock,
            added_ns: 0,
        }
    }

    /// The same sound after a stage that takes `ns`.
    pub fn after(mut self, ns: u32) -> Self {
        self.added_ns = self.added_ns.saturating_add(ns);
        self
    }

    /// The account of what follows the first `samples` of this block.
    pub fn skip(mut self, samples: usize) -> Self {
        self.first += samples as i64;
        self
    }

    /// The moment the block's first sample was at the source.
    pub fn taken_at(&self) -> Ns {
        start_of(self.first, self.rate)
    }

    /// The earliest moment the block's first sample can be heard: when it was taken, and
    /// what has been added since.
    pub fn earliest(&self) -> Ns {
        self.taken_at() + i128::from(self.added_ns)
    }

    /// As bytes for the wire: fixed fields, little-endian. Nothing is parsed as text.
    ///
    /// A count made in this program ([`Clock::Counted`]) means nothing in another, where a
    /// count of its own may have the same name: it is written as no account, all zeros,
    /// and whoever gets the sound counts it for itself.
    pub fn to_bytes(&self) -> [u8; ACCOUNT_BYTES] {
        let mut b = [0u8; ACCOUNT_BYTES];
        if self.clock.is_counted() {
            return b;
        }
        b[0..8].copy_from_slice(&self.first.to_le_bytes());
        b[8..12].copy_from_slice(&self.rate.to_le_bytes());
        b[12..16].copy_from_slice(&self.added_ns.to_le_bytes());
        let (kind, word) = match self.clock {
            Clock::Unlocked => (0u8, 0u64),
            Clock::Site(w) => (1, w),
            Clock::Own(w) => (2, w),
            // (Returned above.)
            Clock::Counted(_) => (0, 0),
        };
        b[16] = kind;
        b[17..25].copy_from_slice(&word.to_le_bytes());
        b
    }

    /// From [`Account::to_bytes`]. `None` for too few bytes, a rate of 0 (no account) or a
    /// kind of clock this build does not know.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let b: &[u8; ACCOUNT_BYTES] = b.get(..ACCOUNT_BYTES)?.try_into().ok()?;
        let word = u64::from_le_bytes(b[17..25].try_into().ok()?);
        let clock = match b[16] {
            0 => Clock::Unlocked,
            1 => Clock::Site(word),
            2 => Clock::Own(word),
            _ => return None,
        };
        let rate = u32::from_le_bytes(b[8..12].try_into().ok()?);
        if rate == 0 {
            return None;
        }
        Some(Self {
            first: i64::from_le_bytes(b[0..8].try_into().ok()?),
            rate,
            clock,
            added_ns: u32::from_le_bytes(b[12..16].try_into().ok()?),
        })
    }
}

/// The round trip of the connection a block of sound came over, as it was last measured. It
/// is handed along with each block, and says which measurement it is: whoever counts them
/// counts each once ([`crate::ends::NetIn::follow_trip`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trip {
    ns: i64,
    /// Its place among all that were measured in this program; 0: none was.
    nth: u64,
}

impl Trip {
    /// The source is on this machine: there is no way to speak of.
    pub const HERE: Trip = Trip { ns: 0, nth: 0 };

    /// A round trip of `ns` nanoseconds that was measured just now.
    pub fn measured(ns: i64) -> Self {
        static MEASURED: AtomicU64 = AtomicU64::new(1);
        Self {
            ns: ns.max(0),
            nth: MEASURED.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// How long it took, in nanoseconds.
    pub fn ns(&self) -> i64 {
        self.ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_round_trip_is_known_from_the_others() {
        let (a, b) = (Trip::measured(5), Trip::measured(5));
        assert_eq!((a.ns(), b.ns()), (5, 5));
        assert_ne!(a, b);
        assert_ne!(Trip::measured(0), Trip::HERE);
        assert_eq!(Trip::measured(-1).ns(), 0);
    }

    #[test]
    fn a_sample_number_and_its_start_agree_at_every_rate() {
        for rate in [44_100, 48_000, 96_000] {
            for n in [
                -3,
                -1,
                0,
                1,
                2,
                44_099,
                48_000,
                // About 57 years of site time.
                1_800_000_000 * i64::from(rate) + 12_345,
            ] {
                let start = start_of(n, rate);
                assert_eq!(sample_at(start, rate), n, "{rate} {n}");
                assert_eq!(sample_at(start - 1, rate), n - 1, "{rate} {n}");
            }
        }
        // A whole second is a whole number of samples.
        assert_eq!(sample_at(SECOND, 44_100), 44_100);
        assert_eq!(start_of(48_000, 48_000), SECOND);
    }

    #[test]
    fn lengths_round_as_they_say() {
        assert_eq!(length_ns(48, 48_000), 1_000_000);
        assert_eq!(length_ns(1, 44_100), 22_676);
        assert_eq!(samples_up(1_000_000, 48_000), 48);
        assert_eq!(samples_up(1_000_001, 48_000), 49);
        assert_eq!(samples_up(0, 48_000), 0);
        // Never shorter than asked, at any rate.
        for rate in [44_100, 48_000, 96_000] {
            for ns in [1, 999, 22_675, 22_676, 5_333_333] {
                let n = samples_up(ns, rate);
                assert!(i128::from(n) * SECOND >= i128::from(ns) * i128::from(rate));
            }
        }
    }

    #[test]
    fn a_moment_has_a_number_at_each_rate() {
        assert_eq!(at_rate(48_000, 48_000, 96_000), 96_000);
        assert_eq!(at_rate(48_000, 48_000, 44_100), 44_100);
        assert_eq!(at_rate(1, 48_000, 44_100), 0);
        assert_eq!(at_rate(-1, 48_000, 96_000), -2);
    }

    #[test]
    fn only_the_same_clock_is_the_same() {
        assert!(Clock::Site(7).same_as(&Clock::Site(7)));
        assert!(!Clock::Site(7).same_as(&Clock::Site(8)));
        assert!(!Clock::Site(7).same_as(&Clock::Own(7)));
        assert!(Clock::Own(3).same_as(&Clock::Own(3)));
        assert!(Clock::Counted(3).same_as(&Clock::Counted(3)));
        assert!(!Clock::Counted(3).same_as(&Clock::Own(3)));
        // Two unlocked clocks are never known to be the same.
        assert!(!Clock::Unlocked.same_as(&Clock::Unlocked));
    }

    /// The names of counts are each program's own, so two programs' would be taken for one
    /// clock: a counted account is none to whoever reads it.
    #[test]
    fn a_count_does_not_cross_the_wire() {
        let counted = Account::taken(96_000, 48_000, Clock::Counted(1)).after(5);
        let bytes = counted.to_bytes();
        assert_eq!(bytes, [0; ACCOUNT_BYTES]);
        assert_eq!(Account::from_bytes(&bytes), None);
        // Nor is one taken that says it is a count.
        let mut says_so = Account::taken(96_000, 48_000, Clock::Own(1)).to_bytes();
        says_so[16] = 3;
        assert_eq!(Account::from_bytes(&says_so), None);
    }

    #[test]
    fn an_account_adds_up_and_crosses_the_wire() {
        let a = Account::taken(96_000, 48_000, Clock::Site(0xABCD))
            .after(1_333_333)
            .after(2_000_000);
        assert_eq!(a.added_ns, 3_333_333);
        assert_eq!(a.taken_at(), 2 * SECOND);
        assert_eq!(a.earliest(), 2 * SECOND + 3_333_333);
        assert_eq!(a.skip(64).first, 96_064);
        assert_eq!(a.after(u32::MAX).added_ns, u32::MAX);

        for clock in [Clock::Unlocked, Clock::Site(u64::MAX), Clock::Own(1)] {
            let a = Account { clock, ..a };
            assert_eq!(Account::from_bytes(&a.to_bytes()), Some(a));
        }
        let bytes = a.to_bytes();
        assert_eq!(Account::from_bytes(&bytes[..24]), None);
        let mut bad = bytes;
        bad[16] = 9;
        assert_eq!(Account::from_bytes(&bad), None);
        let mut no_rate = bytes;
        no_rate[8..12].fill(0);
        assert_eq!(Account::from_bytes(&no_rate), None);
    }
}
