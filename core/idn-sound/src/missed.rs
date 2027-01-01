//! Sound that is lost by a source's numbers and would not be by its arrivals.
//!
//! Where the network is waited for no longer than is set, sound that comes later than that
//! by its source's numbers is not heard. Placed by when it arrives, the least any of it is
//! late counts for nothing, only by how much it is later than that. So a source whose way
//! here takes nearly as long as is waited loses what jitter adds to it by its numbers, and
//! nothing by its arrivals; and one whose clock is too old by a little loses all or nothing.
//!
//! What counts is the **share** of its sound that is lost that way, over the last
//! [`TrustSettings::late_for_ns`] of it. Not whether any of it came in time: one block a
//! second does, and is no sound. And not what is late either way: a stall of the network, or
//! jitter that is wider than is waited, is no better by the arrivals. Nor what was late only
//! because this program stood still ([`crate::still`]): that is neither the source's clock nor
//! its way here.

use crate::ends::TrustSettings;

/// In how many stretches the time is kept that is looked back on, the running one with them.
const PARTS: usize = 8;

#[derive(Clone, Copy, Debug, Default)]
struct Stretch {
    /// How much sound came in it, and how much of that was lost, in nanoseconds.
    heard_ns: i64,
    lost_ns: i64,
    /// The least any of it was late.
    least_ns: Option<i64>,
}

/// See the module's text.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Missed {
    /// The running stretch is the last.
    parts: [Stretch; PARTS],
    /// How many before it there are.
    ended: usize,
    /// How many blocks were noted: none, one, or more.
    blocks: u8,
}

impl Missed {
    /// A block that was `late` by its numbers (in nanoseconds, and for how much of that it lay
    /// here while the program stood still) and counts for `share_ns`, where `waited_ns` is
    /// waited at the most.
    pub(crate) fn note(
        &mut self,
        s: &TrustSettings,
        (off_ns, here_ns): (i64, i64),
        share_ns: i64,
        waited_ns: i64,
    ) {
        const LAST: usize = PARTS - 1;
        self.blocks = self.blocks.saturating_add(1);
        let length = (s.late_for_ns / PARTS as i64).max(1);
        if self.parts[LAST].heard_ns >= length {
            self.parts.copy_within(1.., 0);
            self.parts[LAST] = Stretch::default();
            self.ended = (self.ended + 1).min(LAST);
        }
        let part = &mut self.parts[LAST];
        part.heard_ns = part.heard_ns.saturating_add(share_ns);
        part.least_ns = Some(part.least_ns.map_or(off_ns, |least| least.min(off_ns)));
        let least = self.parts.iter().filter_map(|part| part.least_ns).min();
        let by_arrivals = off_ns.saturating_sub(least.unwrap_or(0).max(0));
        let late_by_itself = off_ns.saturating_sub(here_ns) > waited_ns;
        if late_by_itself && by_arrivals <= waited_ns {
            let part = &mut self.parts[LAST];
            part.lost_ns = part.lost_ns.saturating_add(share_ns);
        }
    }

    fn lost_ns(&self) -> i64 {
        self.parts.iter().map(|part| part.lost_ns).sum()
    }

    /// How much may be lost at most.
    fn most_ns(s: &TrustSettings) -> i64 {
        s.late_for_ns.max(0) / 100 * s.lost_most_percent.clamp(0, 100)
    }

    /// Whether the whole time that is looked back on was seen.
    fn whole(&self) -> bool {
        self.ended == PARTS - 1
    }

    /// Whether too much is lost. `used`: the sound is placed by the numbers now, so it is
    /// known as soon as so much is gone; else once there was time for the rest to come.
    pub(crate) fn too_much(&self, s: &TrustSettings, used: bool) -> bool {
        s.lost_most_percent < 100 && (used || self.whole()) && self.lost_ns() > Self::most_ns(s)
    }

    /// Whether hardly any is lost: less than half of what may be. (Between the two the source
    /// stays as it is.)
    pub(crate) fn hardly(&self, s: &TrustSettings) -> bool {
        self.lost_ns() <= Self::most_ns(s) / 2
    }

    /// Whether a source that isn't placed by its numbers yet may be from the last block on,
    /// which came in time by them: at the first block of all, to lose nothing where they are
    /// right; after that only once hardly any was lost for the whole time. (One block that is
    /// early among others says nothing.)
    pub(crate) fn may_begin(&self, s: &TrustSettings) -> bool {
        self.blocks <= 1 || (self.whole() && self.hardly(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    /// Blocks of 5 ms, block `i` late by `late(i)` ms, where 10 ms are waited: how many it
    /// takes until too much is lost, if it is within 1,000.
    fn until(used: bool, late: impl Fn(i64) -> i64) -> Option<i64> {
        let s = TrustSettings::default();
        let mut missed = Missed::default();
        (0..1_000).find(|i| {
            missed.note(&s, (late(*i) * MS, 0), 5 * MS, 10 * MS);
            missed.too_much(&s, used)
        })
    }

    /// All of it: once a tenth of a second is gone. One block in three, though the others come
    /// in time: after three times as long. Where nothing is placed by the numbers yet there
    /// is no hurry.
    #[test]
    fn it_is_the_share_that_is_lost_that_counts() {
        assert_eq!(until(true, |_| 12), Some(20));
        assert_eq!(until(true, |i| if i % 3 == 0 { 12 } else { 9 }), Some(60));
        assert_eq!(until(true, |i| if i % 20 == 0 { 12 } else { 9 }), None);
        assert!(until(false, |_| 12).is_some_and(|i| (170..=200).contains(&i)));
    }

    /// What the arrivals would lose as well is no reason: a stall, jitter on a short way, and
    /// a way that is short but for one block now and then.
    #[test]
    fn what_is_late_either_way_does_not_count() {
        let stall = |i: i64| {
            if i < 300 {
                1
            } else {
                (200 - (i - 300) * 5).max(1)
            }
        };
        assert_eq!(until(true, stall), None);
        assert_eq!(until(true, |i| 1 + i % 5 * 8), None);
        assert_eq!(until(true, |i| if i % 100 == 0 { 1 } else { 41 }), None);
    }

    /// Numbers are begun with at once where the first block comes in time by them, later only
    /// after a whole second in which hardly any was lost.
    #[test]
    fn one_early_block_is_enough_only_at_the_first() {
        let s = TrustSettings::default();
        let after = |late: &dyn Fn(i64) -> i64| {
            let mut missed = Missed::default();
            (0..1_000).find(|i| {
                missed.note(&s, (late(*i) * MS, 0), 5 * MS, 10 * MS);
                late(*i) <= 10 && missed.may_begin(&s)
            })
        };
        assert_eq!(after(&|_| 9), Some(0));
        assert_eq!(after(&|i| if i % 7 == 6 { 9 } else { 12 }), None);
        let late_at_first = after(&|i| if i < 3 { 12 } else { 9 });
        assert!(late_at_first.is_some_and(|i| (170..=200).contains(&i)));
    }

    /// 100 per cent: it is never too much.
    #[test]
    fn it_can_be_turned_off() {
        let s = TrustSettings {
            lost_most_percent: 100,
            ..TrustSettings::default()
        };
        let mut missed = Missed::default();
        for _ in 0..1_000 {
            missed.note(&s, (12 * MS, 0), 5 * MS, 10 * MS);
            assert!(!missed.too_much(&s, true));
        }
    }
}
