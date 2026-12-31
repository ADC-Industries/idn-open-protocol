//! The time as whoever plays or shows something reads it, moment after moment.
//!
//! The clock that is read may be another from one moment to the next (`Clock`), and its time
//! then years away. Where that lasts, all that was timed by the old clock is let go of, and
//! that is heard and seen. One reading alone says nothing, though: it is gone with the next.
//! So the time goes on by the clock before, counted by a steady one, until the other clock
//! is read again in a row.

use crate::time::{Clock, Ns};

/// For how long another clock must be read before it counts, in nanoseconds: less than the
/// block of most cards, so that the second block in a row goes by it, and more than the
/// looks of a thread that looks many times at one moment.
const SURE_NS: i64 = 5_000_000;
/// The same clock gone back by more than this has been set, and so has one that disagrees by
/// more with the steady one while it is not yet believed, in nanoseconds.
const BACK_NS: Ns = 1_000_000_000;
/// Longer than anything here stands still, in nanoseconds (a day): the same clock gone ahead
/// by more has been set.
const AHEAD_NS: Ns = 86_400_000_000_000;

/// One reading: the time, the clock it is of, and the steady count then.
#[derive(Clone, Copy, Debug)]
struct Reading {
    now: Ns,
    clock: Clock,
    steady_ns: i64,
}

/// A moment as it is to be taken ([`Moments::take`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moment {
    pub now: Ns,
    pub clock: Clock,
    /// From here on the time is another clock's, or the clock was set: nothing timed before
    /// says anything of it.
    pub anew: bool,
}

/// Follows one reader's readings. See the module's text.
#[derive(Clone, Copy, Debug, Default)]
pub struct Moments {
    last: Option<Reading>,
    /// The first reading in a row that does not go on from the last.
    odd: Option<Reading>,
}

impl Moments {
    /// The time `now` was read from `clock` when a steady count of nanoseconds (this
    /// machine's monotonic clock, or the frames a card has played) stood at `steady_ns`.
    /// Gives the moment to go by: that one, or the one the clock before shows by now. Takes
    /// no memory.
    pub fn take(&mut self, now: Ns, clock: Clock, steady_ns: i64) -> Moment {
        let read = Reading {
            now,
            clock,
            steady_ns,
        };
        let Some(last) = self.last else {
            self.last = Some(read);
            return Moment {
                now,
                clock,
                anew: false,
            };
        };
        let goes_on = clock == last.clock && (-BACK_NS..=AHEAD_NS).contains(&(now - last.now));
        // (Those in a row must agree with each other.)
        let row = self.odd.filter(|odd| {
            let since = Ns::from(steady_ns.saturating_sub(odd.steady_ns));
            odd.clock == clock && (now - odd.now - since).abs() <= BACK_NS
        });
        let sure = row.is_some_and(|odd| steady_ns.saturating_sub(odd.steady_ns) >= SURE_NS);
        if goes_on || sure {
            self.last = Some(read);
            self.odd = None;
            return Moment {
                now,
                clock,
                anew: !goes_on,
            };
        }
        self.odd = row.or(Some(read));
        Moment {
            now: last.now + Ns::from(steady_ns.saturating_sub(last.steady_ns)),
            clock: last.clock,
            anew: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;
    const OWN: Clock = Clock::Own(1);
    const SITE: Clock = Clock::Site(2);
    /// What the site's clock shows more than this machine's.
    const APART: Ns = 1_797_846_272_441_330_000;

    /// Reads a clock every `step_ms` for a second: `site(ms)` says when the site's is read.
    /// Gives each moment less the right one by the clock before, its clock, and whether it
    /// was begun anew.
    fn read(step_ms: usize, site: impl Fn(i64) -> bool) -> Vec<(Ns, Clock, bool)> {
        let mut moments = Moments::default();
        (0..1_000)
            .step_by(step_ms)
            .map(|ms| {
                let mono = 100_000 * MS + ms * MS;
                let (now, clock) = match site(ms) {
                    true => (Ns::from(mono) + APART, SITE),
                    false => (Ns::from(mono), OWN),
                };
                let m = moments.take(now, clock, mono);
                (m.now - Ns::from(mono), m.clock, m.anew)
            })
            .collect()
    }

    /// Another clock for one reading: the time goes on as if it had not been.
    #[test]
    fn one_odd_reading_is_as_none() {
        for step in [1, 10, 21] {
            let odd = 20 * step as i64;
            assert!(
                read(step, |ms| ms == odd)
                    .iter()
                    .all(|m| *m == (0, OWN, false))
            );
        }
        // Now and then, too.
        let often = read(10, |ms| ms % 30 == 10);
        assert!(often.iter().all(|m| *m == (0, OWN, false)));
    }

    /// Another clock from one reading on: taken with the second one of a card's blocks, or
    /// after some milliseconds of quick looks, once.
    #[test]
    fn another_clock_that_stays_is_taken_at_once() {
        for (step, after_ms) in [(1, 5), (10, 10), (21, 21)] {
            let from = 20 * step as i64;
            let all = read(step, |ms| ms >= from);
            for (ms, m) in (0..1_000).step_by(step).zip(&all) {
                let first = ms == from + after_ms;
                if ms < from + after_ms {
                    assert_eq!(*m, (0, OWN, false), "{ms} ms of {step}");
                } else {
                    assert_eq!(*m, (APART, SITE, first), "{ms} ms of {step}");
                }
            }
        }
    }

    /// The same clock: a pause of an hour goes on, a step back of an hour is taken once it is
    /// read twice.
    #[test]
    fn the_same_clock_is_followed_through_a_pause_and_when_it_is_set() {
        let hour = 3_600_000 * MS;
        let mut m = Moments::default();
        let mut take = |now: i64, steady: i64| {
            let m = m.take(Ns::from(now), SITE, steady);
            (m.now as i64, m.anew)
        };
        assert_eq!(take(2 * hour, 0), (2 * hour, false));
        assert_eq!(take(3 * hour, 10 * MS), (3 * hour, false));
        assert_eq!(take(2 * hour, 20 * MS), (3 * hour + 10 * MS, false));
        assert_eq!(
            take(2 * hour + 10 * MS, 30 * MS),
            (2 * hour + 10 * MS, true)
        );
        assert_eq!(
            take(2 * hour + 20 * MS, 40 * MS),
            (2 * hour + 20 * MS, false)
        );
    }
}
