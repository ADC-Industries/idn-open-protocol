//! Whether sound that is not there was lost, or never sent.
//!
//! A source that pauses (a program that plays nothing for a while, a player between two
//! titles) sends nothing, and its numbers go on with the time. What lies between is not
//! missing: nobody took it. Where the source sends on and its sound isn't there, it is.
//!
//! In a single moment the two look the same: the place that is played has come to the end of
//! all that arrived. They are told apart by how long nothing more arrives. So what is not
//! there at that place is counted once more sound comes, if that is soon, and not at all once
//! nothing has come for [`PlaySettings::pause_ns`](crate::play::PlaySettings::pause_ns): then
//! it was a pause, from its first sample to the first of the sound after it.
//!
//! A network that brings nothing for that long looks the same until it brings something
//! again. Then the source's own numbers tell, where they are gone by
//! ([`Came::run`](crate::ring::Came::run)): after a pause they have jumped by the time it
//! lasted; where they go on from the last ones before, the source had sent all along, and what
//! was due meanwhile and not there is missing after all. Sound that is numbered here, as it
//! comes, tells nothing of this.
//!
//! A hole that has later sound behind it is counted at once. But not the pause itself, however
//! often it is read: a player that goes to a longer delay soon after it is back in it. (Nor is
//! what lies before the first sound of all, which was never due: [`crate::play`].)

use crate::ring::Came;
use crate::time::SampleNo;

/// How long nothing must have come for it to be a pause, in nanoseconds, if nothing else is
/// said.
pub const PAUSE_NS: i64 = 500_000_000;

/// Looks at one channel as it is played. See the module's text.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pause {
    /// From how many samples on it is a pause; 0: never.
    after: i64,
    came: Came,
    /// How many samples were played since the last sound came.
    waited: i64,
    /// Samples after the last sound that came that were not there, while it isn't known
    /// whether they were ever sent.
    open: u64,
    /// The number after the last sample read.
    read: SampleNo,
    /// The last pause: from the end of the sound before it to where the sound after it begins,
    /// or to the end of the first of that where its beginning isn't known. What is not there
    /// between them was not sent.
    rest: Option<(SampleNo, SampleNo)>,
    now: bool,
}

impl Pause {
    /// Nothing seen yet. `after`: from how many samples without anything new on it is a
    /// pause (0: never, and all that is not there is missing).
    pub fn new(after: i64) -> Self {
        Self {
            after: after.max(0),
            ..Self::default()
        }
    }

    /// Notes that the `len` samples from number `first` on were read, and that `absent` of
    /// them were not there. `came` is what the ring had been given just before
    /// ([`Reader::came`](crate::ring::Reader::came)). Gives how many samples are known to be
    /// missing by this: of these, and of those before that were still open.
    pub fn note(&mut self, came: Came, first: SampleNo, len: usize, absent: usize) -> u64 {
        if came.begun != self.came.begun {
            // (Sound of another time from here on, which begins as the first did.)
            *self = Self::new(self.after);
            self.came.begun = came.begun;
        }
        let Some(end) = came.newest.filter(|_| self.after > 0) else {
            (self.came, self.now) = (came, false);
            return absent as u64;
        };
        let (len, absent) = (len as i64, absent as i64);
        let mut missing = 0;
        let more = (came.newest, came.writes) != (self.came.newest, self.came.writes);
        if more {
            match self.came.newest {
                Some(before) if self.waited >= self.after => {
                    self.rest = match came.run {
                        // (Written meanwhile, it may be newer than the end is.)
                        Some(run) => {
                            let sent = run.min(end).max(before);
                            // (Up to where was read: a player may go back from there now, to
                            // a longer delay, and play later what was not there in time.)
                            let lost = self.read.saturating_sub(sent).max(0);
                            missing = self.open.min(lost as u64);
                            (sent > before).then_some((before, sent))
                        }
                        None => Some((before, end)),
                    };
                }
                _ => missing = self.open,
            }
            (self.came, self.waited, self.open) = (came, 0, 0);
        }
        // Those that lie after all that came, and those with later sound behind them.
        let after = (first.saturating_add(len)).saturating_sub(first.max(end));
        let after = after.clamp(0, absent);
        let before = (absent - after) as u64;
        // (Kept when it is over: the player may go back into it.)
        let resting = (self.rest)
            .is_some_and(|(from, until)| first < until && first.saturating_add(len) > from);
        if !resting {
            missing += before;
        }
        if more {
            missing += after as u64;
        } else {
            self.open += after as u64;
        }
        self.waited = self.waited.saturating_add(len);
        self.read = first.saturating_add(len);
        let silent = !more && self.waited >= self.after;
        self.now = absent == len && (resting || (silent && after == len));
        missing
    }

    /// Whether all that was read last lies in a pause: nothing is heard, and nothing was
    /// lost.
    pub fn now(&self) -> bool {
        self.now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: usize = 100;

    /// Blocks of 100 samples are read 100 behind what comes, a block at a time; `sent` says
    /// which are sent. Gives what is missing, and in how many blocks there was a pause.
    fn run(after: i64, blocks: i64, sent: impl Fn(i64) -> bool) -> (u64, usize) {
        let mut pause = Pause::new(after);
        let (mut came, mut missing, mut paused) = (Came::default(), 0, 0);
        for b in 0..blocks {
            if sent(b) {
                came.newest = Some((b + 1) * BLOCK as i64);
                came.writes += 1;
            }
            if b > 0 {
                let absent = if sent(b - 1) { 0 } else { BLOCK };
                missing += pause.note(came, (b - 1) * BLOCK as i64, BLOCK, absent);
                paused += usize::from(pause.now());
            }
        }
        (missing, paused)
    }

    /// Four blocks that never came are missing, once there is more. Forty are a pause, all of
    /// them, and so is the end of the sound. With no such time set all of it is missing.
    #[test]
    fn a_short_hole_is_missing_and_a_long_one_is_a_pause() {
        let but = |hole: std::ops::Range<i64>| move |b: i64| !hole.contains(&b);
        assert_eq!(run(1_000, 200, but(50..54)), (400, 0));
        let (missing, paused) = run(1_000, 200, but(50..90));
        assert_eq!(missing, 0);
        assert!((30..=33).contains(&paused), "{paused}");
        assert_eq!(run(1_000, 200, but(50..200)).0, 0);
        assert_eq!(run(0, 200, but(50..90)), (4_000, 0));
    }

    /// Nothing comes for forty blocks. Where the source's numbers then go on without a jump, all
    /// that was due and not there is missing; where they have jumped, what is not there after
    /// the jump.
    #[test]
    fn numbers_that_go_on_without_a_jump_tell_a_dead_network_from_a_pause() {
        let len = BLOCK as i64;
        for (jump, lost) in [(0, 39), (25, 14), (39, 0), (40, 0)] {
            let mut pause = Pause::new(1_000);
            let came = |blocks: i64, run: i64| Came {
                newest: Some(blocks * len),
                writes: blocks as u64,
                run: Some(run * len),
                ..Came::default()
            };
            let mut missing = 0;
            // (Block `b` is read once what came up to then is there: a block behind.)
            for b in 0..10 {
                missing += pause.note(came(b + 2, 0), b * len, BLOCK, 0);
            }
            // The last that came is block 10; blocks 11 to 49 are due while nothing comes.
            missing += pause.note(came(11, 0), 10 * len, BLOCK, 0);
            for b in 11..50 {
                missing += pause.note(came(11, 0), b * len, BLOCK, BLOCK);
            }
            assert!(pause.now());
            assert_eq!(missing, 0, "not known yet");
            let run = if jump == 0 { 0 } else { 11 + jump };
            for b in 50..60 {
                let absent = if b < run { BLOCK } else { 0 };
                missing += pause.note(came(b + 2, run), b * len, BLOCK, absent);
            }
            assert_eq!(missing, lost * BLOCK as u64, "a jump of {jump} blocks");
            assert!(!pause.now());
        }
    }

    /// As much is missing where the player goes back after it, to a delay as long as the network
    /// was dead: it was not there when it was due. As after a short hole.
    #[test]
    fn what_was_not_there_in_time_is_missing_though_it_is_played_later() {
        let len = BLOCK as i64;
        for dead in [5, 40] {
            let mut pause = Pause::new(1_000);
            let came = |blocks: i64| Came {
                newest: Some(blocks * len),
                writes: blocks as u64,
                run: Some(0),
                ..Came::default()
            };
            let mut missing = pause.note(came(1), 0, BLOCK, 0);
            for b in 1..=dead {
                missing += pause.note(came(1), b * len, BLOCK, BLOCK);
            }
            for b in 1..10 {
                missing += pause.note(came(dead + 1 + b), b * len, BLOCK, 0);
            }
            assert_eq!(missing, dead as u64 * BLOCK as u64, "{dead} blocks");
        }
    }

    /// Nothing is sent for forty blocks. A few blocks into the sound after them the player goes
    /// back into the pause, to a longer delay: that is no more missing than it was before. A
    /// hole after the pause is, and so is one from before it that is read only then.
    #[test]
    fn a_pause_that_is_read_a_second_time_is_not_missing_either() {
        let len = BLOCK as i64;
        let mut pause = Pause::new(1_000);
        let came = |blocks: i64, run: i64| Came {
            newest: Some(blocks * len),
            writes: blocks as u64,
            run: Some(run * len),
            ..Came::default()
        };
        // Blocks 0 to 9 are sound, and those from 50 on.
        let mut missing = 0;
        for b in 0..10 {
            missing += pause.note(came(10, 0), b * len, BLOCK, 0);
        }
        for b in 10..50 {
            missing += pause.note(came(10, 0), b * len, BLOCK, BLOCK);
        }
        for b in 50..55 {
            missing += pause.note(came(b + 2, 50), b * len, BLOCK, 0);
        }
        assert_eq!(missing, 0);
        for b in 30..54 {
            let absent = if b < 50 { BLOCK } else { 0 };
            missing += pause.note(came(b + 30, 50), b * len, BLOCK, absent);
            assert_eq!(pause.now(), b < 50, "block {b}");
        }
        assert_eq!(missing, 0);
        missing += pause.note(came(84, 50), 54 * len, BLOCK, BLOCK);
        assert_eq!(missing, BLOCK as u64);
        missing += pause.note(came(85, 50), 5 * len, BLOCK, BLOCK);
        assert_eq!(missing, 2 * BLOCK as u64);
    }

    /// The ring is begun again, for sound of another time: what was still open then was not
    /// missing in it, whether its numbers lie before or after those of the old one.
    #[test]
    fn nothing_open_is_missing_in_a_ring_begun_again() {
        for base in [-1_000_000, 1_000_000] {
            let mut pause = Pause::new(1_000);
            let came = |newest: i64, writes: u64, begun: u64| Came {
                newest: Some(newest),
                writes,
                run: None,
                begun,
            };
            let mut missing = pause.note(came(100, 1, 0), 0, BLOCK, 0);
            missing += pause.note(came(100, 1, 0), 100, BLOCK, BLOCK);
            missing += pause.note(came(100, 1, 0), 200, BLOCK, BLOCK);
            missing += pause.note(came(base + 100, 2, 1), base, BLOCK, 0);
            assert_eq!(missing, 0, "{base}");
        }
    }

    /// Sound comes all the time and is never there where it is read: all of it is missing.
    #[test]
    fn sound_that_comes_too_late_is_no_pause() {
        let mut pause = Pause::new(1_000);
        let mut missing = 0;
        for b in 1..=100i64 {
            let came = Came {
                newest: Some(b * BLOCK as i64),
                writes: b as u64,
                run: None,
                ..Came::default()
            };
            missing += pause.note(came, (b + 5) * BLOCK as i64, BLOCK, BLOCK);
            assert!(!pause.now());
        }
        assert_eq!(missing, 100 * BLOCK as u64);
    }
}
