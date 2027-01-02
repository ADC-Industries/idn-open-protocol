//! Where the sound an output sends lies on the sound clock's timeline: the numbers of its
//! samples, which go out with it ([`idn_sound::time::Account`]).

use idn_open_protocol::node::clock::SoundClock;
use idn_sound::time::{Clock, Ns, SampleNo, length_ns, sample_at, start_of};

/// Samples a second of what is numbered here.
pub(crate) const RATE: u32 = 48_000;

/// How far the clock may lie from the count of samples before the count is set anew, ns, for
/// blocks cut by the clock itself ([`Places::take`]).
#[cfg(feature = "voice")]
const PLACE_OFF_NS: Ns = 1_000_000;

/// And for blocks that are due at times out of a file ([`Places::after`]). Some files have
/// their times in whole milliseconds, so two of them are up to a millisecond off each other;
/// and a converter holds back the first third of a millisecond or so.
const FILE_OFF_NS: Ns = 1_500_000;

/// Where each block lies on the sound clock's timeline: right after the one before, while
/// the clock agrees.
#[derive(Debug, Default)]
pub(crate) struct Places {
    /// The clock counted on, and the next block's first sample.
    next: Option<(Clock, SampleNo)>,
    /// How many samples the last block had.
    last: usize,
}

/// What [`Places::after`] finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// The number of the block's first sample.
    At(SampleNo),
    /// The time of so many of its samples, from the first on, belongs to the block before.
    Taken(usize),
}

impl Places {
    /// The next block's first sample if that is due within `off` of `site`, a time of `c`;
    /// else the sample nearest to `site`.
    fn find(&self, site: Ns, c: &SoundClock, off: Ns) -> SampleNo {
        self.next
            .filter(|(clock, next)| {
                clock.same_as(&c.clock) && (start_of(*next, RATE) - site).abs() <= off
            })
            .map_or_else(
                || sample_at(site + Ns::from(length_ns(1, RATE) / 2), RATE),
                |(_, next)| next,
            )
    }

    /// `n` samples go out from `first` on.
    fn sent(&mut self, first: SampleNo, n: usize, c: &SoundClock) {
        self.next = Some((c.clock, first + n as i64));
        self.last = n;
    }

    /// The number of the first of `n` samples due at `due` (steady time), and when the
    /// block after them is due.
    #[cfg(feature = "voice")]
    pub(crate) fn take(&mut self, due: i64, n: usize, c: &SoundClock) -> (SampleNo, i64) {
        let place = self.find(c.mapping.site(due), c, PLACE_OFF_NS);
        self.sent(place, n, c);
        let next = place + n as i64;
        (place, c.mapping.mono(start_of(next, RATE)))
    }

    /// The place of `n` samples due at `due` (steady time) by another clock than this count:
    /// a file's. Later than where the block before ends, they leave that much out. Never
    /// earlier: what was sent is as good as heard, and a receiver takes numbers that go back
    /// for a clock that was set. [`Place::Taken`] then says how much of them has no room;
    /// nothing is counted for that, and the rest is asked for again at its own time.
    pub(crate) fn after(&mut self, due: i64, n: usize, c: &SoundClock) -> Place {
        let place = self.find(c.mapping.site(due), c, FILE_OFF_NS);
        if let Some((clock, next)) = self.next
            && clock.same_as(&c.clock)
            && next > place
        {
            // (By more than the block before is long: it was the clock that was set back, and
            // the count begins anew. Waited for, there would be no sound until then.)
            let over = next - place;
            if Ns::from(length_ns(over - self.last as i64, RATE)) <= FILE_OFF_NS {
                return Place::Taken((over as usize).min(n));
            }
        }
        self.sent(place, n, c);
        Place::At(place)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clock whose time is 1000 s and `ahead` at this machine's 0.
    fn clock(ahead: Ns, rate: f64, id: u64) -> SoundClock {
        SoundClock {
            mapping: idn_open_protocol::ptp::Mapping {
                mono_ns: 0,
                site_ns: 1_000_000_000_000 + ahead,
                rate,
            },
            clock: Clock::Site(id),
        }
    }

    /// Blocks follow each other on the clock's timeline without a sample between them, also
    /// while the clock is steered; after a stall, or on another clock, the place is found
    /// anew.
    #[cfg(feature = "voice")]
    #[test]
    fn blocks_are_numbered_by_the_clock() {
        let mut p = Places::default();
        let (first, mut due) = p.take(0, 480, &clock(0, 1.0, 7));
        assert_eq!(first, 48_000_000);
        assert_eq!(due, 10_000_000);
        // A clock 100 parts in a million fast: a second of its samples in a little less.
        let c = clock(0, 1.0001, 7);
        for k in 1..100 {
            let (n, next) = p.take(due, 480, &c);
            assert_eq!(n, first + k * 480);
            due = next;
        }
        assert!((due - 999_900_010).abs() < 1_000, "{due}");
        // Steered by a tenth of a millisecond: no number is left out.
        let (n, _) = p.take(due, 480, &clock(100_000, 1.0001, 7));
        assert_eq!(n, first + 48_000);
        // Half a second later than it should be, and on another clock.
        let (n, _) = p.take(due + 510_000_000, 480, &c);
        assert!((n - (first + 72_480)).abs() <= 3, "{n}");
        let (n, _) = p.take(due, 480, &clock(5_000_000_000, 1.0001, 8));
        assert!((n - (first + 288_000)).abs() <= 1, "{n}");
    }

    /// Blocks due inside the one before have no room there, in whole or in part, and take no
    /// number; one due later leaves the time between out.
    #[test]
    fn a_block_never_goes_back_into_the_one_before() {
        const MS: i64 = 1_000_000;
        let c = clock(0, 1.0, 7);
        let mut p = Places::default();
        assert_eq!(p.after(0, 1024, &c), Place::At(48_000_000));
        assert_eq!(p.after(5 * MS, 480, &c), Place::Taken(480));
        assert_eq!(p.after(15 * MS, 480, &c), Place::Taken(304));
        // (The rest of it, when its time has come.)
        assert_eq!(p.after(21_333_333, 176, &c), Place::At(48_001_024));
        assert_eq!(p.after(25 * MS, 480, &c), Place::At(48_001_200));
        assert_eq!(p.after(300 * MS, 480, &c), Place::At(48_014_400));
    }

    /// A clock that was set back by more than a block, and another clock, whose time may be
    /// any: the count begins anew there, and no sound is held back for it.
    #[test]
    fn a_clock_set_back_silences_nothing() {
        let mut p = Places::default();
        let c = clock(0, 1.0, 7);
        assert_eq!(p.after(0, 480, &c), Place::At(48_000_000));
        let back = clock(-1_000_000_000, 1.0, 7);
        assert_eq!(p.after(10_000_000, 480, &back), Place::At(47_952_480));
        let other = clock(-1_005_000_000, 1.0, 8);
        assert_eq!(p.after(20_000_000, 480, &other), Place::At(47_952_720));
    }

    /// Sound of 44,100 a second in a file with its times in whole milliseconds, converted:
    /// whatever block it is begun at, every sample has the number after the one before.
    #[test]
    fn times_in_whole_milliseconds_leave_no_number_out() {
        let c = clock(0, 1.0, 7);
        // The converter's output up to block `k`, which begins 17 samples late.
        let upto = |k: i64| (k * 1024 * 48_000 / 44_100 - 17).max(0);
        for from in 0..60i64 {
            let mut p = Places::default();
            let mut next = None;
            for k in 0..500 {
                let due = ((from + k) * 1_024_000 + 22_050) / 44_100 * 1_000_000;
                let n = upto(k + 1) - upto(k);
                let Place::At(first) = p.after(due, n as usize, &c) else {
                    panic!("block {k} from {from}: no room");
                };
                assert!(next.is_none_or(|n| n == first), "block {k} from {from}");
                next = Some(first + n);
            }
        }
    }
}
