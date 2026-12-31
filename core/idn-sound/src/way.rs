//! How long the way here can take at most.
//!
//! How late a source's sound arrives by its numbers is what the way takes, and what the
//! two clocks differ by. The two can't be told apart from the lateness alone. The
//! connection's round trip tells them apart: **sound cannot take longer one way than there
//! and back.** Sound that is always later than that has old numbers, however little it is.
//!
//! A round trip rises when the connection is busy, and so does the lateness. So the two
//! are compared as they are at the same time: of each second the smallest round trip
//! counts (single slow answers say nothing), and of the last few seconds the largest of
//! those. The smallest of a long time would make a wrong clock of every busy path.
//!
//! Where no round trip is known a fixed limit stands in for it
//! ([`TrustSettings::least_late_most_ns`]).

use crate::ends::TrustSettings;
use crate::time::Ns;

/// The length of a stretch the smallest round trip is taken of, in nanoseconds, and how
/// many are kept.
const STRETCH_NS: Ns = 1_000_000_000;
const KEPT: usize = 4;

/// The round trips of a source's connection, as they are told.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Trips {
    /// The smallest of each stretch, the running one first.
    least: [Option<i64>; KEPT],
    since: Option<Ns>,
}

impl Trips {
    /// A round trip measured at `now`, in nanoseconds; `None`: nothing is known from here
    /// on, not of before either (another connection).
    pub(crate) fn note(&mut self, trip_ns: Option<i64>, now: Ns) {
        let Some(trip) = trip_ns.map(|ns| ns.max(0)) else {
            *self = Self::default();
            return;
        };
        let runs = |since: Ns| (0..STRETCH_NS).contains(&(now - since));
        if self.since.is_some_and(runs) {
            self.least[0] = self.least[0].map(|least| least.min(trip));
        } else {
            self.least.copy_within(..KEPT - 1, 1);
            self.least[0] = Some(trip);
            self.since = Some(now);
        }
    }

    /// The most the way here takes, in nanoseconds, as far as that is known.
    pub(crate) fn most(&self) -> Option<i64> {
        self.least.iter().flatten().max().copied()
    }

    /// How late all of a source's blocks of `length_ns` may be. (A block may have been held
    /// back on its way until another was joined to it.)
    pub(crate) fn limit(&self, s: &TrustSettings, length_ns: i64) -> Limit {
        match self.most() {
            Some(trip) => {
                let least = trip.saturating_add(length_ns.max(0));
                let over = s.over_trip_ns.max(0);
                Limit {
                    most_ns: least.saturating_add(over).max(1),
                    back_ns: least.saturating_add(over / 4 * 3).max(1),
                }
            }
            None => Limit {
                most_ns: s.least_late_most_ns.max(0),
                back_ns: s.least_late_most_ns.max(0) / 4 * 3,
            },
        }
    }
}

/// The most the least lateness of a source's blocks may be, in nanoseconds: while it is
/// believed, and to be believed again. 0: any.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Limit {
    pub most_ns: i64,
    pub back_ns: i64,
}

impl Limit {
    /// The same where no more than `waited_ns` is waited in any case (`None`: as long as it
    /// takes): sound that is later is not heard, whatever the way explains.
    pub(crate) fn waited(self, waited_ns: Option<i64>) -> Self {
        let Some(waited) = waited_ns.map(|ns| ns.max(1)) else {
            return self;
        };
        let lower = |limit: i64, ns: i64| if limit > 0 { limit.min(ns) } else { ns };
        Self {
            most_ns: lower(self.most_ns, waited),
            back_ns: lower(self.back_ns, (waited / 4 * 3).max(1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    fn at(ms: i64) -> Ns {
        Ns::from(ms * MS)
    }

    /// Without a round trip the fixed limit counts; with one, that and the margin, whether
    /// it is smaller or larger.
    #[test]
    fn a_round_trip_takes_the_place_of_the_fixed_limit() {
        let s = TrustSettings::default();
        let mut trips = Trips::default();
        assert_eq!(trips.limit(&s, 5 * MS).most_ns, 50 * MS);
        trips.note(Some(MS), at(0));
        assert_eq!(trips.limit(&s, 5 * MS).most_ns, 11 * MS);
        trips.note(Some(160 * MS), at(2_000));
        let limit = trips.limit(&s, 5 * MS);
        assert_eq!(limit.most_ns, 170 * MS);
        assert!((165 * MS..170 * MS).contains(&limit.back_ns));
        trips.note(None, at(2_100));
        assert_eq!(trips.limit(&s, 5 * MS).most_ns, 50 * MS);
    }

    /// One slow answer among others counts for nothing; a path that has become busy counts
    /// at the next answer, and is forgotten some seconds after.
    #[test]
    fn a_busy_path_counts_and_one_slow_answer_does_not() {
        let mut trips = Trips::default();
        for i in 0..30 {
            let slow = i % 10 == 7;
            trips.note(Some(if slow { 90 * MS } else { 2 * MS }), at(i * 100));
        }
        assert_eq!(trips.most(), Some(2 * MS));
        // (An answer every two seconds now.)
        trips.note(Some(40 * MS), at(5_000));
        assert_eq!(trips.most(), Some(40 * MS));
        for i in 1..=4 {
            trips.note(Some(2 * MS), at(5_000 + i * 2_000));
        }
        assert_eq!(trips.most(), Some(2 * MS));
    }
    /// A wait that is set bounds the limit where it is less, and stands for it where there is
    /// none.
    #[test]
    fn a_wait_that_is_set_bounds_the_limit() {
        let limit = |most_ns: i64, back_ns: i64| Limit { most_ns, back_ns };
        let of = |limit: Limit| (limit.most_ns, limit.back_ns);
        let way = limit(50 * MS, 40 * MS);
        assert_eq!(of(way.waited(None)), (50 * MS, 40 * MS));
        assert_eq!(of(way.waited(Some(20 * MS))), (20 * MS, 15 * MS));
        assert_eq!(of(way.waited(Some(52 * MS))), (50 * MS, 39 * MS));
        assert_eq!(of(limit(0, 0).waited(Some(20 * MS))), (20 * MS, 15 * MS));
        assert_eq!(of(limit(0, 0).waited(Some(0))), (1, 1));
    }
}
