//! Adapting: what the path needed over a long time, for the way down.
//!
//! The latency comes down on the last half minute's arrivals, and a block later than any
//! of those comes every few minutes on many paths: a lane stepped 1 ms under what such a
//! block needs and ran dry some seconds to minutes after the step, hour after hour.
//! So the way down has a floor: the most the path needed at any look of the last
//! [`LaneConfig::fall_after_s`](super::LaneConfig::fall_after_s) seconds.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How many parts the time is kept in (a part's most, each).
const PARTS: u32 = 15;

/// The most the path needed, part by part of the time looked back over.
#[derive(Default)]
pub(crate) struct Needed {
    /// When each part began, and the most needed in it, ms; oldest first.
    parts: VecDeque<(Instant, f64)>,
}

impl Needed {
    /// Nothing known of the path any more (another latency set, another site).
    pub(crate) fn clear(&mut self) {
        self.parts.clear();
    }

    /// `want` ms is what the path needs by its last arrivals; gives the most it needed
    /// in the last `span`, this look included. A need more than `stall` ms over all
    /// that is kept is a stall's (a step in the arrivals), not the path's: given back
    /// for this look, not kept, or one stop of a machine held the latency up for the
    /// whole time.
    pub(crate) fn note(&mut self, now: Instant, want: f64, span: Duration, stall: f64) -> f64 {
        if span.is_zero() {
            self.parts.clear();
            return want;
        }
        while self
            .parts
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) >= span)
        {
            self.parts.pop_front();
        }
        // (And the other way round: what is kept a stall's step over this look's need
        // was a stall's too, kept when there was nothing yet to hold it against.)
        self.parts.retain(|(_, m)| *m <= want + stall);
        let most = self.most();
        if most.is_some_and(|m| want > m + stall) {
            // (Still what this look needs: the half minute that holds the step.)
            return want;
        }
        match self.parts.back_mut() {
            Some((t, m)) if now.duration_since(*t) < span / PARTS => *m = m.max(want),
            _ => self.parts.push_back((now, want)),
        }
        most.map_or(want, |m| m.max(want))
    }

    fn most(&self) -> Option<f64> {
        self.parts.iter().map(|(_, m)| *m).reduce(f64::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPAN: Duration = Duration::from_secs(900);

    #[test]
    fn the_most_of_the_time_looked_back_over() {
        let mut n = Needed::default();
        let t = Instant::now();
        assert_eq!(n.note(t, 19.0, SPAN, 20.0), 19.0);
        assert_eq!(n.note(t + Duration::from_secs(10), 20.4, SPAN, 20.0), 20.4);
        // A calm half minute later it is still what the path needed.
        assert_eq!(n.note(t + Duration::from_secs(300), 18.2, SPAN, 20.0), 20.4);
        assert_eq!(n.note(t + Duration::from_secs(890), 18.1, SPAN, 20.0), 20.4);
        // The part with the late block has passed out of the time.
        assert_eq!(n.note(t + Duration::from_secs(905), 18.0, SPAN, 20.0), 18.2);
    }

    #[test]
    fn a_stall_is_not_what_the_path_needs() {
        let mut n = Needed::default();
        let t = Instant::now();
        n.note(t, 17.0, SPAN, 20.0);
        // A receiver stopped for 120 ms: this look's need, not kept.
        assert_eq!(n.note(t + Duration::from_secs(20), 65.0, SPAN, 20.0), 65.0);
        assert_eq!(n.note(t + Duration::from_secs(60), 17.5, SPAN, 20.0), 17.5);
        // A path that got worse by less than a stall's step is.
        assert_eq!(n.note(t + Duration::from_secs(90), 30.0, SPAN, 20.0), 30.0);
        assert_eq!(n.note(t + Duration::from_secs(200), 18.0, SPAN, 20.0), 30.0);
    }

    #[test]
    fn a_stall_seen_first_is_let_go() {
        let mut n = Needed::default();
        let t = Instant::now();
        // Nothing kept yet: the stall's need is taken for the path's.
        assert_eq!(n.note(t, 72.5, SPAN, 20.0), 72.5);
        // The half minute with the stall has passed: it was no need of the path.
        assert_eq!(n.note(t + Duration::from_secs(40), 12.0, SPAN, 20.0), 12.0);
        assert_eq!(n.note(t + Duration::from_secs(100), 11.0, SPAN, 20.0), 12.0);
    }

    #[test]
    fn off_it_is_the_last_arrivals_alone() {
        let mut n = Needed::default();
        let t = Instant::now();
        n.note(t, 25.0, SPAN, 20.0);
        assert_eq!(
            n.note(t + Duration::from_secs(1), 18.0, Duration::ZERO, 20.0),
            18.0
        );
    }
}
