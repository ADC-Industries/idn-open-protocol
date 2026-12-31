//! Sound that keeps arriving after its place.
//!
//! What a network needs is learned from single late moments, and one of them raises
//! nothing ([`crate::delay::Learned`]). That is right for jitter, where all but a few
//! blocks come in time. It is wrong when most of the sound comes too late, moment after
//! moment: the way here has become longer for good, or the source's clock is falling
//! behind. Then every sample arrives after it was to be heard, and nothing is heard until
//! what is learned has caught up, if it ever does.
//!
//! So sound that has been too late for a while in all raises the need at once, to where it
//! arrives now and a little on top. A short while where it is late by little: that is how a
//! clock that falls behind begins. Sound that is late by much from one block to the next is
//! a network's doing, and one late second must move nothing: that takes longer than a
//! second. The raise lapses when no more follow it: by then the learning has seen as much
//! itself, or it was a moment.

use crate::ends::TrustSettings;
use crate::time::Ns;

/// What a burst of blocks may count for at most, in nanoseconds.
const BURST_MOST: i64 = 100_000_000;
/// How many times [`TrustSettings::behind_room_ns`] is given at most when one raise
/// follows another.
const ROOM_MOST: i64 = 8;

/// How much time blocks count for: a block for its own length, but all of them for no more
/// than the time that has passed. What a sender that stood still sends at once says little.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Share {
    last: Option<Ns>,
    allowed_ns: i64,
}

impl Share {
    /// The time a block of `length_ns` that arrives at `now` counts for.
    pub(crate) fn of(&mut self, length_ns: i64, now: Ns) -> i64 {
        let length_ns = length_ns.max(0);
        let passed = match self.last {
            Some(last) => (now - last).clamp(0, i128::from(i64::MAX)) as i64,
            None => length_ns,
        };
        self.last = Some(now);
        let allowed = self
            .allowed_ns
            .saturating_add(passed)
            .min(BURST_MOST.max(length_ns.saturating_mul(2)));
        let share = length_ns.min(allowed);
        self.allowed_ns = allowed - share;
        share
    }
}

/// Watches for sound that keeps arriving after its place. See the module's text.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Behind {
    share: Share,
    /// For how long blocks have been too late, less half of what came in time between, in
    /// nanoseconds.
    late_for_ns: i64,
    /// Whether one of them was too late by more than [`TrustSettings::behind_room_ns`].
    far: bool,
    /// The largest lateness in the first half of that time and in the second.
    most: [i64; 2],
    /// The need as raised, when, and the room that was given on top.
    raised_ns: i64,
    raised_at: Option<Ns>,
    room_ns: i64,
}

impl Behind {
    /// A block of `length_ns` arrived at `now`, `late_ns` late, where `allowed_ns` is
    /// waited for.
    pub(crate) fn note(
        &mut self,
        s: &TrustSettings,
        late_ns: i64,
        allowed_ns: i64,
        length_ns: i64,
        now: Ns,
    ) {
        if s.behind_for_ns <= 0 {
            return;
        }
        let share = self.share.of(length_ns, now);
        if late_ns <= allowed_ns.saturating_add(s.behind_by_ns.max(0)) {
            self.late_for_ns = (self.late_for_ns - share / 2).max(0);
            if self.late_for_ns == 0 {
                (self.far, self.most) = (false, [0; 2]);
            }
            return;
        }
        let room = s.behind_room_ns.max(0);
        if !self.far && late_ns.saturating_sub(allowed_ns) > room {
            // (All of it so far is the first half of the longer time.)
            self.far = true;
            self.most = [self.most[0].max(self.most[1]), 0];
        }
        let enough_ns = if self.far {
            s.behind_far_for_ns.max(s.behind_for_ns)
        } else {
            s.behind_for_ns
        };
        let half = usize::from(self.late_for_ns >= enough_ns / 2);
        self.late_for_ns += share;
        self.most[half] = self.most[half].max(late_ns);
        if self.late_for_ns < enough_ns {
            return;
        }
        let [before, since] = self.most;
        (self.late_for_ns, self.far, self.most) = (0, false, [0; 2]);
        if since.saturating_add(s.behind_by_ns.max(0)) < before {
            // Less and less late: a queue that empties after a stall. It is over soon.
            return;
        }
        self.room_ns = if self.raised(s, now) > 0 {
            // It goes on: further ahead each time, so there are few raises.
            (self.room_ns * 2).min(room.saturating_mul(ROOM_MOST))
        } else {
            room
        };
        self.raised_ns = since.saturating_add(self.room_ns);
        self.raised_at = Some(now);
    }

    /// What must be allowed for at least at `now`, in nanoseconds; 0: nothing by this.
    pub(crate) fn raised(&self, s: &TrustSettings, now: Ns) -> i64 {
        // (Nor for longer where the clock went back.)
        let holds = |at: Ns| (now - at).abs() < i128::from(s.behind_keep_ns);
        if self.raised_at.is_some_and(holds) {
            self.raised_ns
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    /// Blocks of 5 ms, block `i` arriving `late(i)` ms late, where 2 ms are waited for and
    /// what was raised. Gives how often that was raised, and to what at last, in ms.
    fn run(blocks: i64, late: impl Fn(i64) -> i64) -> (u32, i64) {
        let s = TrustSettings::default();
        let (mut b, mut now, mut times, mut last) = (Behind::default(), 0, 0, 0);
        for i in 0..blocks {
            now = i128::from((i * 5 + late(i)) * MS).max(now);
            // (In order: held up by the one before it too.)
            let late = (now - i128::from(i * 5 * MS)) as i64;
            let allowed = (2 * MS).max(b.raised(&s, now));
            b.note(&s, late, allowed, 5 * MS, now);
            if b.raised(&s, now) > last {
                times += 1;
            }
            last = b.raised(&s, now);
        }
        (times, last / MS)
    }

    /// A way that is 4 ms longer from one block on is waited for after 150 ms, one that is
    /// 30 ms longer after a second and a quarter.
    #[test]
    fn sound_that_is_all_late_raises_the_need() {
        let longer = |by: i64| move |i: i64| if i >= 200 { 1 + by } else { 1 };
        assert_eq!(run(200 + 28, longer(4)), (0, 0));
        assert_eq!(run(200 + 31, longer(4)), (1, 10));
        assert_eq!(run(200 + 248, longer(30)), (0, 0));
        assert_eq!(run(200 + 251, longer(30)), (1, 36));
        assert_eq!(run(200 + 1_000, longer(30)).1, 36);
    }

    /// One late block in three, a second in which all are, a stall of 100 ms and one of
    /// 400 ms that is made up for slowly raise nothing: those are for the learning.
    #[test]
    fn a_moment_and_jitter_raise_nothing() {
        assert_eq!(run(4_000, |i| if i % 3 == 0 { 6 } else { 0 }), (0, 0));
        let second = |i: i64| if (1_000..1_200).contains(&i) { 21 } else { 1 };
        assert_eq!(run(4_000, second), (0, 0));
        let stall = |i: i64| (100 - (i - 1_000).max(0) * 5).max(0);
        assert_eq!(run(4_000, |i| if i < 1_000 { 1 } else { stall(i) }), (0, 0));
        // (Its queue empties at twice the pace it fills.)
        let slowly = |i: i64| (400 - (i - 1_000).max(0) * 5 / 2).max(0);
        assert_eq!(
            run(4_000, |i| if i < 1_000 { 1 } else { slowly(i) }),
            (0, 0)
        );
    }

    /// Sound that gets later and later is kept up with by few raises.
    #[test]
    fn a_growing_lateness_is_met_by_growing_room() {
        let (times, last) = run(600, |i| i * 5 / 100);
        assert!((2..=4).contains(&times), "{times}");
        assert!((30..=70).contains(&last), "{last} ms");
    }
}
