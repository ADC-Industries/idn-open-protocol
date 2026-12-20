//! When a link that fell back to another transport (a WebSocket) tries QUIC again
//! (spec/extensions/idn-nat.md NAT.4): at once for something new offered; after a failure,
//! a wait that grows up to a most (shortened at random, so peers that failed together
//! don't all come back together); after a QUIC link that worked a while ends, at once with
//! the wait started over; after one that ended soon, the next wait. A door that answered
//! "busy" ([`BUSY`]) is tried again soon, a few times, before that counts as a failure
//! ([`Busy`]).
//!
//! Nothing here knows the transports or the offer: the caller says what happened and asks
//! how long until the next try. The Site Manager's machine link (idn-link.md §L.4.4) and the Voice client
//! (§V.14) use it.

use idn_common::backoff::Backoff;
use std::time::{Duration, Instant};

/// The policy's timings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UpgradeTimings {
    /// The wait after the first failure.
    pub retry: Duration,
    /// The most a wait grows to, doubling from `retry`; equal to `retry`: a fixed wait.
    pub retry_max: Duration,
    /// A QUIC link that lasted this long worked: its loss doesn't grow the wait.
    pub stable: Duration,
    /// Each wait up to this fraction (0 to 1) shorter, at random; 0: exact waits.
    pub jitter: f64,
}

impl UpgradeTimings {
    /// The same wait every time, exact: `every` after each failure.
    pub fn fixed(every: Duration) -> UpgradeTimings {
        UpgradeTimings {
            retry: every,
            retry_max: every,
            stable: every,
            jitter: 0.0,
        }
    }

    /// Within what the policy takes: `retry` and `retry_max` between [`RETRY_LEAST`] and
    /// [`RETRY_MOST`] (a zero wait would try on every turn; a huge one overflows a clock),
    /// `retry_max` no less than `retry`, `stable` no more than [`RETRY_MOST`], `jitter`
    /// 0 to 1.
    pub fn clamped(self) -> UpgradeTimings {
        let retry = self.retry.clamp(RETRY_LEAST, RETRY_MOST);
        UpgradeTimings {
            retry,
            retry_max: self.retry_max.clamp(retry, RETRY_MOST),
            stable: self.stable.min(RETRY_MOST),
            jitter: if self.jitter.is_finite() {
                self.jitter.clamp(0.0, 1.0)
            } else {
                0.0
            },
        }
    }
}

/// The shortest wait between tries the policy keeps to, whatever the timings say.
pub const RETRY_LEAST: Duration = Duration::from_secs(1);
/// The longest: a day.
pub const RETRY_MOST: Duration = Duration::from_secs(86_400);

/// When the next QUIC try is due, from what the caller reports: offers, failures,
/// successes and QUIC links ending.
#[derive(Debug, Clone)]
pub struct Upgrade {
    backoff: Backoff,
    timings: UpgradeTimings,
    /// When the next try is due; `None`: not until an offer.
    next: Option<Instant>,
    /// The last offer's key.
    seen: Option<String>,
}

impl Upgrade {
    /// Nothing due until something is offered (or [`Upgrade::try_at`]). The timings are
    /// taken [`UpgradeTimings::clamped`].
    pub fn new(t: UpgradeTimings) -> Upgrade {
        let t = t.clamped();
        Upgrade {
            backoff: Backoff::new(t.retry, t.retry_max).jitter(t.jitter),
            timings: t,
            next: None,
            seen: None,
        }
    }

    /// The timings in use (clamped).
    pub fn timings(&self) -> UpgradeTimings {
        self.timings
    }

    /// New timings (clamped): a change to the waits starts their growth over; what is due
    /// stays due.
    pub fn set_timings(&mut self, t: UpgradeTimings) {
        let t = t.clamped();
        let o = self.timings;
        if t.retry != o.retry || t.retry_max != o.retry_max || t.jitter != o.jitter {
            self.backoff = Backoff::new(t.retry, t.retry_max).jitter(t.jitter);
        }
        self.timings = t;
    }

    /// An offer came, `key` saying what in it counts as new (the caller's choice; `None` or
    /// empty: nothing offered, nothing to try). A new key is tried at once; the same one
    /// keeps the wait (or is tried at once if nothing was due).
    pub fn offered(&mut self, key: Option<&str>, now: Instant) {
        let Some(key) = key.filter(|k| !k.is_empty()) else {
            self.next = None;
            self.seen = None;
            return;
        };
        if self.seen.as_deref() != Some(key) {
            self.seen = Some(key.to_owned());
            self.next = Some(now);
        } else if self.next.is_none() {
            self.next = Some(now);
        }
    }

    /// The next try at `at`, whatever was due, the wait's growth kept: for the caller's own
    /// reason (an offer made again, tried after [`spread`]; new timings to count from).
    pub fn try_at(&mut self, at: Instant) {
        self.next = Some(at);
    }

    /// The attempt failed: the next after a growing wait from `now`.
    pub fn failed(&mut self, now: Instant) {
        self.next = Some(now + self.backoff.next());
    }

    /// The link moved to QUIC: nothing to try while it lasts.
    pub fn succeeded(&mut self) {
        self.next = None;
    }

    /// The QUIC link ended after `lasted`: one shorter than `stable` counts as a failure;
    /// a longer one starts the wait over and is tried again at once.
    pub fn ended(&mut self, lasted: Duration, now: Instant) {
        if lasted < self.timings.stable {
            self.failed(now);
        } else {
            self.backoff.reset();
            self.next = Some(now);
        }
    }

    /// When the next try is due; `None`: nothing to try.
    pub fn due(&self) -> Option<Instant> {
        self.next
    }

    /// How long until the next try (zero: now); `None`: nothing to try.
    pub fn due_in(&self, now: Instant) -> Option<Duration> {
        self.next.map(|n| n.saturating_duration_since(now))
    }
}

/// `least` plus up to `more`, differing between callers: an offer that reaches many peers
/// at once (a site turning QUIC on) is tried by them spread over `more`, not all together.
pub fn spread(least: Duration, more: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let ms = more.as_millis().min(u64::MAX as u128) as u64;
    if ms == 0 {
        return least;
    }
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    least + Duration::from_millis(h.finish() % ms)
}

/// The close code of a QUIC connection a door had no room for (its site's connections
/// being set up at their most, NAT.6): nothing is wrong with the path, so the client tries
/// again soon ([`Busy`]) and doesn't count it as QUIC failing.
pub const BUSY: u32 = 0x11;

/// When a busy door is tried again: settings with defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusyTimings {
    /// The wait after the first busy answer in a row: from the first to the second, at
    /// random (1 to 5 s).
    pub first: (Duration, Duration),
    /// The wait after each later one (2 to 10 s).
    pub then: (Duration, Duration),
    /// Busy answers in a row tried again soon (5); the one after counts as a failure.
    pub tries: u32,
}

impl Default for BusyTimings {
    fn default() -> BusyTimings {
        BusyTimings {
            first: (Duration::from_secs(1), Duration::from_secs(5)),
            then: (Duration::from_secs(2), Duration::from_secs(10)),
            tries: 5,
        }
    }
}

impl BusyTimings {
    /// The range the wait after busy answer `n` in a row (0: the first) is taken from;
    /// `None` once the tries are used up.
    pub fn window(&self, n: u32) -> Option<(Duration, Duration)> {
        if n >= self.tries {
            return None;
        }
        let (least, most) = if n == 0 { self.first } else { self.then };
        Some((least, most.max(least)))
    }
}

/// The busy answers in a row, and the waits they give.
#[derive(Debug, Clone, Default)]
pub struct Busy {
    timings: BusyTimings,
    /// Busy answers since the last attempt that wasn't one.
    streak: u32,
}

impl Busy {
    /// With these timings, no busy answer yet.
    pub fn new(timings: BusyTimings) -> Busy {
        Busy { timings, streak: 0 }
    }

    /// One more busy answer: the wait before QUIC is tried again (random within its
    /// window); `None` once the tries in a row are used up (the streak starts over, and
    /// the caller counts a failure).
    pub fn busy(&mut self) -> Option<Duration> {
        match self.timings.window(self.streak) {
            Some((least, most)) => {
                self.streak += 1;
                Some(spread(least, most - least))
            }
            None => {
                self.streak = 0;
                None
            }
        }
    }

    /// An attempt that wasn't a busy answer (QUIC worked, or failed otherwise): the
    /// streak starts over.
    pub fn reset(&mut self) {
        self.streak = 0;
    }

    /// Busy answers in a row so far.
    pub fn streak(&self) -> u32 {
        self.streak
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn a_busy_door_is_tried_again_soon_a_few_times() {
        let t = BusyTimings::default();
        let s = Duration::from_secs;
        assert_eq!(t.window(0), Some((s(1), s(5))));
        for n in 1..5 {
            assert_eq!(t.window(n), Some((s(2), s(10))));
        }
        assert_eq!(t.window(5), None);
        let mut b = Busy::new(t);
        let first = b.busy().unwrap();
        assert!(first >= s(1) && first < s(5), "{first:?}");
        for _ in 1..5 {
            let w = b.busy().unwrap();
            assert!(w >= s(2) && w < s(10), "{w:?}");
        }
        assert_eq!(b.streak(), 5);
        // The sixth in a row: an ordinary failure, and the streak starts over.
        assert_eq!(b.busy(), None);
        assert_eq!(b.streak(), 0);
        assert!(b.busy().unwrap() < s(5));
        // Anything but a busy answer starts it over too.
        b.busy();
        b.reset();
        assert_eq!(b.streak(), 0);
        // Fixed waits: exact.
        let mut fixed = Busy::new(BusyTimings {
            first: (s(3), s(3)),
            then: (s(4), s(4)),
            tries: 2,
        });
        assert_eq!(fixed.busy(), Some(s(3)));
        assert_eq!(fixed.busy(), Some(s(4)));
        assert_eq!(fixed.busy(), None);
    }

    fn growing() -> UpgradeTimings {
        UpgradeTimings {
            retry: S(30),
            retry_max: S(900),
            stable: S(60),
            jitter: 0.25,
        }
    }

    #[test]
    fn tries_follow_offers_failures_and_losses() {
        let now = Instant::now();
        let mut r = Upgrade::new(growing());
        assert_eq!(r.due_in(now), None, "nothing before an offer");
        // Nothing offered: nothing to try.
        r.offered(None, now);
        assert_eq!(r.due_in(now), None);
        r.offered(Some(""), now);
        assert_eq!(r.due_in(now), None);
        // Something: at once.
        r.offered(Some("a"), now);
        assert_eq!(r.due_in(now), Some(Duration::ZERO));
        // A failure: 30 s (up to a quarter less), then growing.
        r.failed(now);
        let w1 = r.due_in(now).unwrap();
        assert!(w1 >= Duration::from_millis(22_500) && w1 <= S(30), "{w1:?}");
        r.failed(now);
        let w2 = r.due_in(now).unwrap();
        assert!(w2 >= S(45), "{w2:?}");
        // The same offer again keeps the wait; a new one is tried at once.
        r.offered(Some("a"), now);
        assert_eq!(r.due_in(now), Some(w2));
        r.offered(Some("b"), now);
        assert_eq!(r.due_in(now), Some(Duration::ZERO));
        // On QUIC: nothing due; the same offer then is tried at once (nothing was due).
        r.succeeded();
        assert_eq!(r.due_in(now), None);
        r.offered(Some("b"), now);
        assert_eq!(r.due_in(now), Some(Duration::ZERO));
        // Lost soon after: a wait; lost after a good while: at once.
        r.succeeded();
        r.ended(S(5), now);
        assert!(r.due_in(now).unwrap() > Duration::ZERO);
        r.succeeded();
        r.ended(S(3600), now);
        assert_eq!(r.due_in(now), Some(Duration::ZERO));
        // Never more than the most.
        for _ in 0..20 {
            r.failed(now);
        }
        assert!(r.due_in(now).unwrap() <= S(900));
        // An offer withdrawn: nothing to try.
        r.offered(None, now);
        assert_eq!(r.due_in(now), None);
    }

    #[test]
    fn new_timings_start_the_growth_over_and_keep_what_is_due() {
        let now = Instant::now();
        let mut r = Upgrade::new(growing());
        r.offered(Some("a"), now);
        for _ in 0..5 {
            r.failed(now);
        }
        let due = r.due();
        // Only `stable` changes: the growth goes on.
        r.set_timings(UpgradeTimings {
            stable: S(10),
            ..growing()
        });
        assert_eq!(r.due(), due);
        r.failed(now);
        assert!(r.due_in(now).unwrap() >= S(675), "{:?}", r.due_in(now));
        // The waits change: what was due stays, the next failure waits the new first.
        r.set_timings(UpgradeTimings::fixed(S(60)));
        assert!(r.due_in(now).unwrap() >= S(675));
        r.failed(now);
        assert_eq!(r.due_in(now), Some(S(60)));
    }

    #[test]
    fn a_fixed_wait_and_a_try_at_a_chosen_time() {
        let now = Instant::now();
        let mut r = Upgrade::new(UpgradeTimings::fixed(S(60)));
        // Due a wait after the start, without an offer.
        r.try_at(now + S(60));
        assert_eq!(r.due_in(now), Some(S(60)));
        // Failures don't grow a fixed wait, nor shorten it.
        for _ in 0..5 {
            r.failed(now);
            assert_eq!(r.due_in(now), Some(S(60)));
        }
        // Offered again: tried within the spread, sooner than the wait.
        let soon = spread(S(1), S(4));
        assert!(soon >= S(1) && soon < S(5), "{soon:?}");
        r.try_at(now + soon);
        assert_eq!(r.due_in(now), Some(soon));
        assert_eq!(spread(S(2), Duration::ZERO), S(2));
        // Past due reads as now.
        assert_eq!(r.due_in(now + S(10)), Some(Duration::ZERO));
    }

    #[test]
    fn timings_out_of_range_are_clamped() {
        let now = Instant::now();
        let mut r = Upgrade::new(UpgradeTimings {
            retry: Duration::ZERO,
            retry_max: Duration::ZERO,
            stable: Duration::MAX,
            jitter: f64::NAN,
        });
        let t = r.timings();
        assert_eq!(
            (t.retry, t.retry_max, t.stable, t.jitter),
            (S(1), S(1), RETRY_MOST, 0.0)
        );
        r.failed(now);
        assert_eq!(r.due_in(now), Some(S(1)));
        // A wait too long for a clock, and a most below the first.
        r.set_timings(UpgradeTimings {
            retry: Duration::MAX,
            retry_max: S(5),
            stable: S(1),
            jitter: 7.0,
        });
        let t = r.timings();
        assert_eq!(
            (t.retry, t.retry_max, t.jitter),
            (RETRY_MOST, RETRY_MOST, 1.0)
        );
        r.failed(now);
        assert!(r.due_in(now).unwrap() <= RETRY_MOST);
    }
}
