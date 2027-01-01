//! When the side that plays stood still.
//!
//! A program that is not run for a while (the machine is busy, it was stopped, a laptop
//! slept) finds all that arrived meanwhile at once when it goes on. By the time it is
//! looked at, that sound is late, and it was not the network: it lay here. Learned as
//! lateness ([`Learned`](crate::delay::Learned)) it would be waited for long after, though
//! no wait helps against it: the card stood still as well, and what it held ran out.
//!
//! The receiving side can't tell by itself. A network that brings nothing for a while and
//! then all of it looks the same to it. The card can: it calls at even times as long as
//! the program runs, whatever the network does. So the playing side notes each of its
//! calls here, and the receiving side asks how much of the time a block was late by it
//! stood still ([`Still::within`]). The rest is the network's, and is learned as ever.
//!
//! The first block after such a time may be looked at before the card calls again: a call
//! that is overdue counts as well.
//!
//! Only a card that stood still excuses anything. Where the receiving thread alone did, and
//! the card went on, the sound was late for the card whatever the reason, and a longer wait
//! helps: that is learned, by the rules for a network ([`Learned`](crate::delay::Learned)).
//!
//! One side notes, any number ask. Nothing here takes memory or waits for the other side.

use crate::time::{Ns, fitted};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering, fence};

/// When the playing side counts as having stood still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StillSettings {
    /// A time without a call that is no longer than this is none, in nanoseconds, however
    /// little the card holds.
    pub least_ns: i64,
    /// Nor is one that is no longer than this many times the usual one: some callers take
    /// many blocks at once and then nothing for a while.
    pub times_usual: i64,
    /// Nor is one that is no more than this beyond what the card holds, in nanoseconds. For a
    /// caller that says itself when it comes next: it may come a little later than that.
    pub over_ns: i64,
    /// The usual time makes that no more than this beyond what the card holds, in
    /// nanoseconds. For such a caller, too.
    pub beyond_ns: i64,
    /// Over how long a time that is found, in nanoseconds.
    pub usual_ns: i64,
    /// A time longer than this says nothing, in nanoseconds: the clock was set, or nothing
    /// plays any more.
    pub longest_ns: i64,
}

impl StillSettings {
    /// For a thread that isn't called by a card but looks again by itself: it tells how long
    /// it means to sleep ([`Still::called`]). Ten milliseconds more are no stop: what is late
    /// by no more than that may be the network's, and is learned as such. Nor is a sleep, where
    /// long ones are usual, that lasts one tick of a coarse system timer longer than it was
    /// meant to (15.6 ms).
    pub fn of_a_thread() -> Self {
        Self {
            over_ns: 10_000_000,
            beyond_ns: 16_000_000,
            ..Self::default()
        }
    }
}

impl Default for StillSettings {
    fn default() -> Self {
        Self {
            least_ns: 10_000_000,
            times_usual: 3,
            over_ns: 0,
            beyond_ns: i64::MAX,
            usual_ns: 10_000_000_000,
            longest_ns: 10_000_000_000,
        }
    }
}

/// How many of the last times it stood still are known: one block may have lain here
/// through several.
const KEPT: usize = 4;
/// How often a side that asks looks again while a call is being noted.
const LOOKS: usize = 1_000;
/// No call yet.
const NEVER: i64 = i64::MIN;

/// See the module's text.
#[derive(Debug)]
pub struct Still {
    settings: StillSettings,
    /// Odd while a call is noted.
    turn: AtomicU64,
    /// The last call, and how long after it the next one comes at the latest.
    called: AtomicI64,
    most_ns: AtomicI64,
    /// From when to when it stood still, the last times.
    stood: [[AtomicI64; 2]; KEPT],
    next: AtomicUsize,
    /// The time between two calls that a moment lies in on average (`f64` bits), and how long
    /// that was looked at. For the side that notes alone.
    usual: AtomicU64,
    seen_ns: AtomicI64,
}

impl Default for Still {
    fn default() -> Self {
        Self::new(StillSettings::default())
    }
}

/// How much of the time from `a.0` to `a.1` lies between `b.0` and `b.1`, in nanoseconds.
fn shared(a: (i64, i64), b: (i64, i64)) -> i64 {
    a.1.min(b.1).saturating_sub(a.0.max(b.0)).max(0)
}

impl Still {
    /// Nothing noted yet: until something is, it stood still at no time.
    pub fn new(settings: StillSettings) -> Self {
        Self {
            settings,
            turn: AtomicU64::new(0),
            called: AtomicI64::new(NEVER),
            most_ns: AtomicI64::new(0),
            stood: Default::default(),
            next: AtomicUsize::new(0),
            usual: AtomicU64::new(0),
            seen_ns: AtomicI64::new(0),
        }
    }

    /// The card called at `now`, and has sound for `holds_ns` nanoseconds from then on: a
    /// next call that comes later than that finds it run empty. From one thread.
    pub fn called(&self, now: Ns, holds_ns: i64) {
        let s = &self.settings;
        let now = fitted(now);
        let last = self.called.load(Ordering::Relaxed);
        let gap = now.saturating_sub(last);
        let mut usual = f64::from_bits(self.usual.load(Ordering::Relaxed));
        let mut seen = self.seen_ns.load(Ordering::Relaxed);
        let goes_on = last != NEVER && (0..=s.longest_ns).contains(&gap);
        let stood = goes_on && gap > self.most_ns.load(Ordering::Relaxed);
        if goes_on && gap > 0 {
            // (Each gap counts for its length: many calls at one moment are none.)
            seen = seen.saturating_add(gap).min(s.usual_ns.max(1)).max(gap);
            usual += (gap as f64 - usual) * (gap as f64 / seen as f64);
        } else if !goes_on {
            (usual, seen) = (0.0, 0);
        }
        let most = (usual * s.times_usual.max(1) as f64) as i64;
        let most = most.min(holds_ns.saturating_add(s.beyond_ns));
        let least = holds_ns.saturating_add(s.over_ns.max(0));
        let most = most.max(least).max(s.least_ns);
        self.usual.store(usual.to_bits(), Ordering::Relaxed);
        self.seen_ns.store(seen, Ordering::Relaxed);
        self.turn.fetch_add(1, Ordering::AcqRel);
        fence(Ordering::Release);
        if stood {
            let k = self.next.fetch_add(1, Ordering::Relaxed) % KEPT;
            self.stood[k][0].store(last, Ordering::Relaxed);
            self.stood[k][1].store(now, Ordering::Relaxed);
        }
        self.called.store(now, Ordering::Relaxed);
        self.most_ns.store(most, Ordering::Relaxed);
        self.turn.fetch_add(1, Ordering::Release);
    }

    /// For how long of the time between `from` and `to` (which is now) it stood still, in
    /// nanoseconds.
    pub fn within(&self, from: Ns, to: Ns) -> i64 {
        let asked = (fitted(from), fitted(to));
        for _ in 0..LOOKS {
            let turn = self.turn.load(Ordering::Acquire);
            let mut all = 0i64;
            for [from, to] in &self.stood {
                let stood = (from.load(Ordering::Relaxed), to.load(Ordering::Relaxed));
                all = all.saturating_add(shared(asked, stood));
            }
            // The call that is overdue now.
            let called = self.called.load(Ordering::Relaxed);
            let gap = asked.1.saturating_sub(called);
            let most = self.most_ns.load(Ordering::Relaxed);
            if called != NEVER && gap > most && gap <= self.settings.longest_ns {
                all = all.saturating_add(shared(asked, (called, asked.1)));
            }
            fence(Ordering::Acquire);
            if turn.is_multiple_of(2) && self.turn.load(Ordering::Relaxed) == turn {
                return all;
            }
            std::hint::spin_loop();
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    fn ms(at: i64) -> Ns {
        Ns::from(at * MS)
    }

    /// A card that calls every 5 ms until 1,000 ms and holds 15 ms.
    fn even() -> Still {
        let still = Still::default();
        for at in (0..=1_000).step_by(5) {
            still.called(ms(at), 15 * MS);
        }
        still
    }

    /// 60 ms without a call: a block that was due in them and is looked at after them lay here
    /// for the rest of them, whether the card has called again by then or not. One that was
    /// due before them was late by that much on its way.
    #[test]
    fn a_block_that_lay_here_is_told_from_one_that_was_on_its_way() {
        let still = even();
        assert_eq!(still.within(ms(940), ms(1_004)), 0, "it runs");
        assert_eq!(still.within(ms(1_003), ms(1_060)), 57 * MS);
        still.called(ms(1_060), 15 * MS);
        assert_eq!(still.within(ms(1_003), ms(1_061)), 57 * MS);
        assert_eq!(still.within(ms(980), ms(1_061)), 60 * MS);
        assert_eq!(still.within(ms(1_061), ms(1_064)), 0, "due after it");
        // It goes on, and stands still again: a block that was due before both.
        still.called(ms(1_065), 15 * MS);
        still.called(ms(1_105), 15 * MS);
        assert_eq!(still.within(ms(1_000), ms(1_105)), 100 * MS);
    }

    /// While the card calls, also a little late and within what it holds, it did not stand
    /// still, however late a block is.
    #[test]
    fn a_card_that_goes_on_excuses_nothing() {
        let still = even();
        let mut at = 1_000;
        for late in [8, 5, 12, 5, 15, 5, 5] {
            at += late;
            still.called(ms(at), 15 * MS);
            assert_eq!(still.within(ms(at - 60), ms(at + 4)), 0, "{at} ms");
        }
    }

    /// A caller that takes 20 blocks every 100 ms does not stand still between.
    #[test]
    fn blocks_taken_in_bursts_are_no_standing_still() {
        let still = Still::default();
        for burst in 0..50 {
            for _ in 0..20 {
                still.called(ms(burst * 100), 5 * MS);
            }
            if burst > 1 {
                let now = burst * 100 + 95;
                assert_eq!(still.within(ms(now - 90), ms(now)), 0, "{now} ms");
            }
        }
    }

    /// A thread that looks again by itself: a stop is one from 10 ms beyond its sleep on, or
    /// from 16 ms on soon after it slept for longer each time. A sleep that lasts a little too
    /// long is none.
    #[test]
    fn a_thread_that_says_how_long_it_sleeps_is_seen_to_stop() {
        let still = Still::new(StillSettings::of_a_thread());
        let mut at = 0;
        let mut slept = |meant: i64, really: i64| {
            still.called(ms(at), meant * MS);
            let from = at;
            at += really;
            let stood = still.within(ms(from), ms(at));
            still.called(ms(at), 1_000 * MS);
            assert_eq!(still.within(ms(from), ms(at)), stood, "looked at again");
            stood / MS
        };
        for _ in 0..50 {
            assert_eq!(slept(200, 200), 0);
        }
        for (meant, really, stood) in [
            (20, 35, 0),
            (20, 40, 40),
            (2, 17, 0),
            (2, 19, 19),
            (2, 40, 40),
            (200, 215, 0),
        ] {
            assert_eq!(slept(meant, really), stood, "{meant} ms, {really} ms");
        }
        // (Until the long ones are forgotten.)
        for _ in 0..50_000 {
            assert_eq!(slept(2, 2), 0);
        }
        for (meant, really, stood) in [
            (2, 11, 0),
            (2, 12, 0),
            (2, 13, 13),
            (2, 2, 0),
            (20, 21, 0),
            (20, 29, 0),
            (20, 31, 31),
        ] {
            assert_eq!(slept(meant, really), stood, "{meant} ms, {really} ms");
        }
    }

    /// No card yet, one that was given up long ago, and a clock that was set: nothing is
    /// known, and nothing excused.
    #[test]
    fn what_is_not_known_excuses_nothing() {
        for settings in [StillSettings::default(), StillSettings::of_a_thread()] {
            let still = Still::new(settings);
            for from in [-3_600_000, -30, 0, 1_000, 1_700_000_000_000] {
                assert_eq!(still.within(ms(from), ms(from + 60)), 0, "{from} ms");
            }
            // Nor does the first call say anything of the time before it.
            still.called(ms(1_000), 15 * MS);
            assert_eq!(still.within(ms(940), ms(1_001)), 0);
        }
        let still = even();
        assert_eq!(still.within(ms(50_000), ms(50_060)), 0);
        for hour in [3_600_000, -3_600_000] {
            still.called(ms(hour), 15 * MS);
            assert_eq!(still.within(ms(hour - 60), ms(hour + 1)), 0);
        }
    }
}
