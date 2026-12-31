//! What a path needs, told from the side that receives to the side that plays.
//!
//! The two run on different threads. The playing one must not wait, so what it reads are
//! plain figures: each part of the [`Delay`], and how often the source was taken anew
//! ([`NetIn::taken_anew`](crate::ends::NetIn::taken_anew)). After such a change what was
//! needed before says nothing of what comes: the playing side begins its delay anew
//! instead of holding the old one. Everything that plays a source from another thread
//! uses this, so that rule and its order are kept in one place.
//!
//! **The order.** The receiving side stores the need first and the count after it; the
//! playing side reads the count first and the need after it. So whoever sees a new count
//! also sees the need that goes with it, never the older one. (The other way round it
//! would begin anew with the old need and then hold that.)

use crate::delay::{Delay, PARTS};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// A path's need and how often its source was taken anew, for one side that tells and
/// any number that read. Neither waits.
#[derive(Debug, Default)]
pub struct Needs {
    parts: [AtomicI64; PARTS.len()],
    anew: AtomicU64,
}

impl Needs {
    /// Tells what is needed from here on, and how often the source was taken anew by now.
    pub fn tell(&self, needs: &Delay, taken_anew: u64) {
        for (to, part) in self.parts.iter().zip(PARTS) {
            to.store(needs.part(part), Ordering::Relaxed);
        }
        self.anew.store(taken_anew, Ordering::Release);
    }

    /// What is needed now, for whoever only shows it or adds it up.
    pub fn now(&self) -> Delay {
        let mut needs = Delay::none();
        for (from, part) in self.parts.iter().zip(PARTS) {
            needs = needs.set(part, from.load(Ordering::Relaxed));
        }
        needs
    }

    /// How often the source was taken anew, as last told. What is read of the need after
    /// this is at least as new.
    pub fn anew(&self) -> u64 {
        self.anew.load(Ordering::Acquire)
    }

    /// For the playing side, once a block: what is needed now, and whether the source was
    /// taken anew since the count in `seen`, which is brought up to date. If so, the
    /// delay in force begins anew with this need.
    pub fn look(&self, seen: &mut u64) -> (Delay, bool) {
        let anew = self.anew();
        let changed = anew != *seen;
        *seen = anew;
        (self.now(), changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delay::Part;

    /// A change is told once to each side that looks, with the need that goes with it.
    #[test]
    fn a_source_taken_anew_is_told_once_with_its_need() {
        let needs = Needs::default();
        let mut seen = needs.anew();
        let old = Delay::none().with(Part::Network, 500).with(Part::Safety, 3);
        needs.tell(&old, 0);
        assert_eq!(needs.look(&mut seen), (old, false));
        let new = Delay::none().with(Part::Network, 5);
        needs.tell(&new, 1);
        assert_eq!(needs.look(&mut seen), (new, true));
        assert_eq!(needs.look(&mut seen), (new, false));
        // Another that looks later hears of it too.
        let mut other = 0;
        assert_eq!(needs.look(&mut other), (new, true));
    }

    /// Two threads: whoever sees a new count never sees a need older than it.
    #[test]
    fn the_need_is_never_older_than_the_count() {
        let needs = Needs::default();
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in 1..=20_000u64 {
                    needs.tell(&Delay::none().with(Part::Network, n as i64), n);
                }
            });
            let mut seen = 0;
            while seen < 20_000 {
                let (need, _) = needs.look(&mut seen);
                assert!(need.part(Part::Network) >= seen as i64);
            }
        });
    }
}
