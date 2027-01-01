//! Numbers for sound that comes with none.
//!
//! Another maker's sender, or a file, gives its sound no place on the sample timeline.
//! Such sound is counted where it is received: each block gets an [`Account`] as it
//! arrives, and from there on it is on the one path like any other. The count is on a
//! clock of its own ([`Clock::Counted`], a new name for each count), so whoever takes it
//! ([`NetIn`](crate::ends::NetIn)) fits it to this machine's time by when the blocks
//! arrive.
//!
//! - A block goes on where the one before it ended.
//! - **A hole in the source's own stamps** longer than [`CountSettings::gap_ns`] is sound
//!   that was lost, or a sender that was held up and stamps its blocks as it sends them:
//!   then nothing is lost, it only comes late. The stamps are the same for both, and so is
//!   the moment the first block after the hole comes. What comes next tells: sound that
//!   was held up comes faster than it was made, until it has filled the hole.
//!   - Lost sound is counted in, so what comes after it keeps its place.
//!   - What was only held up is not: the count goes on.
//!   - With the first block after the hole it is taken for what the last hole turned out
//!     to be, at first for a loss. If it is the other, that is put right as soon as it
//!     shows: when a block comes sooner than it can have been made, or when the hole
//!     isn't filled within [`CountSettings::fill_ns`].
//!   - A sender that starts again may stamp its blocks further ahead of their coming than
//!     it did. By its stamps they then come too soon, and never fill the hole: once that
//!     has shown, what is counted in is how late they are, not what the stamps say.
//! - Stamps with no hole, or one that jumps while the sound goes on as before, tell of
//!   nothing lost, however late a block comes. Below the figure, stamps may jitter.
//! - **A jump** of the stamps by more than [`CountSettings::anew_ns`] either way, or
//!   another rate, is another source: a new count on a new clock.
//! - **Another connection** ([`Counted::another_connection`]) with sound missing before its
//!   first block is a source that started again: a new count on a new clock, however short
//!   that was. Its sound may lie otherwise against its stamps than that of the program before
//!   it: counted on, the difference would be learned as lateness and waited for from then on.
//! - A source with no stamps is counted by the length of its blocks. If it stays later
//!   than [`CountSettings::gap_ns`] for [`CountSettings::pause_ns`], what is missing isn't
//!   on its way: it paused, and the pause is counted in. If it was silent for longer than
//!   [`CountSettings::anew_ns`] it begins anew: how much of that time it made sound in is
//!   not known, and taken for lateness it would be waited for long after.
//! - The time here may go on somewhere else from one block to the next (another clock is
//!   heard): the count goes on, and only when blocks are due is found anew.

use crate::time::{Account, Clock, Ns, SampleNo, length_ns, samples_up};
use std::sync::atomic::{AtomicU64, Ordering};

/// How sound without numbers is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountSettings {
    /// A hole in the source's stamps longer than this is looked into, in nanoseconds, and
    /// so is a source without stamps that is later than this.
    pub gap_ns: i64,
    /// A jump of the stamps longer than this, either way, begins a new count, in
    /// nanoseconds.
    pub anew_ns: i64,
    /// How long the sound that fills a hole in the stamps may take to come before it is
    /// lost, in nanoseconds. A sender that was held up sends all it has at once.
    pub fill_ns: i64,
    /// How long a source without stamps must stay late before that was a pause, in
    /// nanoseconds; and for how long after a hole was counted in it may still turn out
    /// that its sound was only held up.
    pub pause_ns: i64,
    /// A block that comes sooner than it can have been made by no more than this tells
    /// nothing, in nanoseconds: the way here is not always the same.
    pub early_ns: i64,
    /// Over how long a time the soonest block tells when the next ones are due, in
    /// nanoseconds (one to two of these): short enough that a clock's drift is nothing.
    pub due_ns: i64,
}

impl Default for CountSettings {
    fn default() -> Self {
        Self {
            gap_ns: 20_000_000,
            anew_ns: 1_000_000_000,
            fill_ns: 30_000_000,
            pause_ns: 500_000_000,
            early_ns: 1_000_000,
            due_ns: 2_000_000_000,
        }
    }
}

/// Longer than any pause of a source, in nanoseconds (a day): the time here is another
/// clock's then.
const LONGEST_PAUSE_NS: Ns = 86_400_000_000_000;

/// The block counted last.
#[derive(Clone, Copy, Debug)]
struct Last {
    rate: u32,
    /// When it ended, by the source's stamp.
    end: Option<Ns>,
    /// When the next one arrives if the source goes on: its own arrival and its length.
    next_at: Ns,
}

/// Sound that was missing when a block came, until it is known whether it is lost.
#[derive(Clone, Copy, Debug)]
struct Hole {
    /// When it was found, or counted in.
    since: Ns,
    size_ns: i64,
    /// The samples that were counted in for it; 0: none, it is waited for its sound.
    counted: i64,
    /// It was counted in by the stamps, and blocks came too soon for that.
    too_much: bool,
    /// While it is waited for: the least a block was late since, and how long it is.
    least_ns: i64,
    wait_ns: i64,
}

/// When blocks arrive against the count: the least of their arrival less the end of their
/// sound, over a stretch of time and the one before.
#[derive(Clone, Copy, Debug, Default)]
struct Due {
    least: [Option<Ns>; 2],
    since: Ns,
}

impl Due {
    fn note(&mut self, off: Ns, now: Ns, stretch_ns: i64) {
        if self.least[0].is_none() {
            self.since = now;
        } else if now - self.since >= Ns::from(stretch_ns) {
            self.least = [None, self.least[0]];
            self.since = now;
        }
        self.least[0] = Some(self.least[0].map_or(off, |least| least.min(off)));
    }

    fn least(&self) -> Option<Ns> {
        self.least.iter().flatten().min().copied()
    }
}

/// Counts the samples of one source that gives no numbers. See the module's text.
#[derive(Clone, Debug)]
pub struct Counted {
    settings: CountSettings,
    clock: Clock,
    next: SampleNo,
    last: Option<Last>,
    due: Due,
    hole: Option<Hole>,
    /// The next block comes over another connection than the last.
    reconnected: bool,
    /// The last hole in its stamps was filled: it is taken for held up at the next one.
    held_up: bool,
}

impl Default for Counted {
    fn default() -> Self {
        Self::new(CountSettings::default())
    }
}

/// A clock nothing else in this program is counted by. (Another program's counts have the
/// same names: such an account never leaves this one, [`Account::to_bytes`].)
fn new_clock() -> Clock {
    static NAMES: AtomicU64 = AtomicU64::new(1);
    Clock::Counted(NAMES.fetch_add(1, Ordering::Relaxed))
}

impl Counted {
    /// Nothing counted yet.
    pub fn new(settings: CountSettings) -> Self {
        Self {
            settings,
            clock: new_clock(),
            next: 0,
            last: None,
            due: Due::default(),
            hole: None,
            reconnected: false,
            held_up: false,
        }
    }

    /// Counts by other settings from here on.
    pub fn set(&mut self, settings: CountSettings) {
        self.settings = settings;
    }

    /// The source was connected to again: the blocks from here on are perhaps those of
    /// another program. If its sound goes on without a gap, so does the count.
    pub fn another_connection(&mut self) {
        self.reconnected = self.last.is_some();
    }

    /// The account of a block of `len` samples at `rate` that arrived at `now`, stamped
    /// `stamp` (its first sample, in nanoseconds of any clock: [`stamp_of`]) where its
    /// source stamps it. Takes no memory.
    ///
    /// Most blocks go on from the one before. The numbers go ahead where sound was lost,
    /// and back where that turns out to be wrong.
    pub fn account(&mut self, stamp: Option<Ns>, rate: u32, len: usize, now: Ns) -> Account {
        let anew = Ns::from(self.settings.anew_ns.max(0));
        // (No source is silent for so long, and none comes so long before its time.)
        let elsewhere = |last: &Last| {
            let gone = now - last.next_at;
            gone > LONGEST_PAUSE_NS || gone < -anew.max(1_000_000_000)
        };
        let elsewhere = self.last.as_ref().is_some_and(elsewhere);
        if elsewhere {
            (self.due, self.hole) = (Due::default(), None);
        }
        let reconnected = std::mem::take(&mut self.reconnected);
        if let Some(last) = self.last {
            let hole = match (stamp, last.end) {
                (Some(stamp), Some(end)) => stamp - end,
                _ => 0,
            };
            // (With stamps they alone tell: sound that was held up is all there.)
            let silent = stamp.is_none() && !elsewhere && now - last.next_at > anew;
            let gap = Ns::from(self.settings.gap_ns.max(0));
            let missing = hole > gap || (!elsewhere && now - last.next_at > gap);
            let another = reconnected && missing;
            if rate != last.rate || hole.abs() > anew || silent || another {
                self.clock = new_clock();
                self.next = 0;
                (self.due, self.hole) = (Due::default(), None);
                self.held_up &= !another;
            } else {
                // (Held to `anew` above, so it fits.)
                self.look_for_a_hole(stamp.map(|_| hole as i64), rate, len as i64, now);
            }
        }
        let account = Account::taken(self.next, rate, self.clock);
        let length = Ns::from(length_ns(len as i64, rate));
        self.next = self.next.saturating_add(len as i64);
        if self.hole.is_none() {
            let off = now - Ns::from(length_ns(self.next, rate));
            self.due.note(off, now, self.settings.due_ns);
        }
        self.last = Some(Last {
            rate,
            end: stamp.map(|s| s + length),
            next_at: now + length,
        });
        account
    }

    /// How late a block of `len` samples that arrives at `now` is if it goes on from the
    /// one before, in nanoseconds; less than 0: it comes sooner than it can have been made.
    fn late(&self, rate: u32, len: i64, now: Ns) -> i64 {
        let off = now - Ns::from(length_ns(self.next.saturating_add(len), rate));
        let late = off - self.due.least().unwrap_or(off);
        late.clamp(Ns::from(i64::MIN), Ns::from(i64::MAX)) as i64
    }

    /// Moves the count for a block of `len` samples that arrives at `now`, where sound was
    /// lost before it or was wrongly taken for lost. `stamps`: the hole its stamp leaves
    /// after the block before; `None` without stamps.
    fn look_for_a_hole(&mut self, stamps: Option<i64>, rate: u32, len: i64, now: Ns) {
        let s = self.settings;
        let gap = s.gap_ns.max(0);
        // Most of a hole: what is no less is as good as all of it.
        let most_of = |size: i64| size / 4 * 3;
        if let Some(hole) = self.hole.filter(|hole| hole.counted > 0) {
            let early = (length_ns(len, rate) / 2).min(hole.size_ns / 4);
            let early = early.max(s.early_ns);
            if self.late(rate, len, now) < -early {
                // Its sound comes after all.
                self.next = self.next.saturating_sub(hole.counted);
                self.held_up = true;
                self.hole = Some(Hole {
                    since: now,
                    counted: 0,
                    too_much: true,
                    least_ns: i64::MAX,
                    wait_ns: s.fill_ns,
                    ..hole
                });
            } else if now - hole.since >= Ns::from(s.pause_ns) {
                self.hole = None;
                self.held_up &= stamps.is_none();
            }
        }
        let late = self.late(rate, len, now);
        match (stamps, self.hole) {
            // (Stamps that jump with no time gone by: nothing can have been lost.)
            (Some(size), _) if size > gap && late < most_of(size) => {}
            // Another one while the sound of one is waited for.
            (Some(size), Some(hole)) if size > gap && hole.counted == 0 => {
                self.hole = Some(Hole {
                    size_ns: hole.size_ns.saturating_add(size),
                    least_ns: late,
                    ..hole
                });
            }
            (Some(size), _) if size > gap => {
                let counted = if self.held_up {
                    0
                } else {
                    samples_up(size, rate)
                };
                self.next = self.next.saturating_add(counted);
                self.hole = Some(Hole {
                    since: now,
                    size_ns: size,
                    counted,
                    too_much: false,
                    least_ns: late,
                    wait_ns: s.fill_ns,
                });
            }
            (None, None) if late > gap => {
                self.hole = Some(Hole {
                    since: now,
                    size_ns: late,
                    counted: 0,
                    too_much: false,
                    least_ns: late,
                    wait_ns: s.pause_ns,
                });
            }
            _ => {}
        }
        let Some(hole) = self.hole.filter(|hole| hole.counted == 0) else {
            return;
        };
        let (size, least) = (hole.size_ns, hole.least_ns.min(late));
        self.hole = if least <= gap.min(most_of(size)) {
            // All of it has come.
            self.held_up |= stamps.is_some();
            None
        } else if now - hole.since >= Ns::from(hole.wait_ns) {
            // The rest of it isn't coming. (By the stamps again, the next block would come too
            // soon again, and so on without an end.)
            let by_stamps = least >= most_of(size) && !hole.too_much;
            let lost = if by_stamps { size } else { least };
            let counted = samples_up(lost, rate);
            self.next = self.next.saturating_add(counted);
            Some(Hole {
                since: now,
                size_ns: lost,
                counted,
                ..hole
            })
        } else {
            Some(Hole {
                least_ns: least,
                ..hole
            })
        };
    }
}

/// A block's stamp as the formats on the network give it (100 ns), in nanoseconds. `None`
/// for the two values that say there is none: 0 (or less) and the largest.
pub fn stamp_of(timestamp: i64) -> Option<Ns> {
    (timestamp > 0 && timestamp != i64::MAX).then(|| Ns::from(timestamp) * 100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delay::LearnSettings;
    use crate::ends::{Grade, NetIn};
    use crate::fit::FitSettings;
    use crate::ring::ring;
    use crate::take::TakeSettings;

    const RATE: u32 = 48_000;
    /// 10 ms.
    const LEN: usize = 480;
    const MS: Ns = 1_000_000;
    /// The source's stamps are of a clock far from this machine's.
    const STAMPS: Ns = 1_700_000_000_000 * MS;
    const HERE: Ns = 5_000 * MS;

    /// Even blocks follow one another without a break, on one clock, whether stamped,
    /// stamped with some jitter, or not at all.
    #[test]
    fn even_blocks_are_counted_on() {
        for jitter in [Some(0), Some(15), None] {
            let mut counted = Counted::default();
            let mut clock = None;
            for b in 0..500i64 {
                let at = Ns::from(b) * 10 * MS;
                let off = |j: Ns| if b % 7 == 3 { j * MS } else { 0 };
                let stamp = jitter.map(|j| STAMPS + at + off(j));
                let a = counted.account(stamp, RATE, LEN, HERE + at + (at / 7) % (3 * MS));
                assert_eq!((a.first, a.rate, a.added_ns), (b * LEN as i64, RATE, 0));
                assert_eq!(*clock.get_or_insert(a.clock), a.clock, "block {b}");
            }
            assert!(matches!(clock, Some(Clock::Counted(_))));
        }
    }

    /// A hole of 50 ms in the stamps is counted in, on the same clock; one of 20 ms is
    /// not yet, and with a smaller setting it is.
    #[test]
    fn a_hole_in_the_stamps_keeps_its_place() {
        let after = |hole_ms: Ns, settings: CountSettings| {
            let mut counted = Counted::new(settings);
            let a = counted.account(Some(STAMPS), RATE, LEN, HERE);
            let next = 10 * MS + hole_ms * MS;
            let b = counted.account(Some(STAMPS + next), RATE, LEN, HERE + next);
            let then = next + 10 * MS;
            let c = counted.account(Some(STAMPS + then), RATE, LEN, HERE + then);
            assert_eq!(a.clock, b.clock);
            assert_eq!((c.first, c.clock), (b.first + LEN as i64, b.clock));
            b.first - LEN as i64
        };
        let usual = CountSettings::default();
        assert_eq!(after(50, usual), 50 * 48);
        assert_eq!(after(20, usual), 0);
        assert_eq!(after(-50, usual), 0, "stamps that lie back are jitter");
        let fine = CountSettings {
            gap_ns: 5_000_000,
            ..usual
        };
        assert_eq!(after(20, fine), 20 * 48);
    }

    /// The source's clock is set back by up to a second while its blocks go on coming: the
    /// numbers go on, on the same clock, and nothing waits for the stamps to be again where
    /// they were.
    #[test]
    fn a_clock_set_back_while_the_sound_goes_on_moves_nothing() {
        for back in [25, 300, 990] {
            let mut counted = Counted::default();
            let mut clock = None;
            for b in 0..600i64 {
                let at = Ns::from(b) * 10 * MS;
                let set = if b < 300 { back * MS } else { 0 };
                let a = counted.account(Some(STAMPS + at + set), RATE, LEN, HERE + at);
                assert_eq!(a.first, b * LEN as i64, "{back} ms, block {b}");
                assert_eq!(*clock.get_or_insert(a.clock), a.clock);
            }
        }
    }

    /// Blocks of `len` samples, each given by its stamp's and its arrival's distance from
    /// the first one's in ms: how far each one's number is ahead of a plain count, in ms.
    fn ahead(counted: &mut Counted, len: usize, blocks: &[(Option<i64>, i64)]) -> Vec<i64> {
        let ms = |ms: i64| Ns::from(ms) * MS;
        let mut sent = -(len as i64);
        (blocks.iter())
            .map(|&(stamp, at)| {
                sent += len as i64;
                let stamp = stamp.map(|stamp| STAMPS + ms(stamp));
                let account = counted.account(stamp, RATE, len, HERE + ms(at));
                (account.first - sent) / 48
            })
            .collect()
    }

    /// A sender that stamps its blocks as it sends them is held up for 25 ms and then sends
    /// all it has. Its first block looks like the first after a loss; with the second it
    /// shows that nothing was lost, and the count is what it was. The next time none of its
    /// blocks is moved.
    #[test]
    fn sound_that_was_only_held_up_is_not_counted_as_lost() {
        // (The fifth of nine blocks is due at 40 ms, and the tenth at 90.)
        let sent = |from: i64| [0, 10, 20, 30, 65, 65, 65, 70, 80].map(|at| from + at);
        let blocks: Vec<_> = (sent(0).into_iter().chain(sent(90)))
            .map(|at| (Some(at), at))
            .collect();
        let ahead = ahead(&mut Counted::default(), LEN, &blocks);
        assert_eq!(ahead[..9], [0, 0, 0, 0, 25, 0, 0, 0, 0]);
        assert_eq!(ahead[9..], [0; 9]);
    }

    /// The same in blocks of 1 ms: twenty-five of them come at once.
    #[test]
    fn small_blocks_that_were_held_up_are_not_counted_as_lost() {
        let sent = (0..60).map(|b: i64| if (20..45).contains(&b) { 45 } else { b });
        let blocks: Vec<_> = sent.map(|at| (Some(at), at)).collect();
        let ahead = ahead(&mut Counted::default(), 48, &blocks);
        // (One block that comes 1 ms too soon may be the way here.)
        assert!(ahead[20..23].contains(&25), "{ahead:?}");
        assert!(ahead[23..].iter().all(|ms| *ms == 0), "{ahead:?}");
    }

    /// Sound that is lost is counted in at once and stays so. After a time when some was
    /// only held up that takes until it is clear that it isn't coming.
    #[test]
    fn sound_that_does_not_come_is_counted_as_lost() {
        let lost = |b: i64| b * 10 + if b >= 5 { 30 } else { 0 };
        let blocks: Vec<_> = (0..100).map(|b| (Some(lost(b)), lost(b))).collect();
        let mut counted = Counted::default();
        let at_once = ahead(&mut counted, LEN, &blocks);
        assert_eq!(at_once[..5], [0; 5]);
        assert!(at_once[5..].iter().all(|ms| *ms == 30), "{at_once:?}");
        let mut counted = Counted {
            held_up: true,
            ..Counted::default()
        };
        let later = ahead(&mut counted, LEN, &blocks);
        assert_eq!(later[..8], [0; 8]);
        assert!(later[8..].iter().all(|ms| *ms == 30), "{later:?}");
        assert!(!counted.held_up, "known for the next time");
    }

    /// Only a part of what was held up comes: the rest is lost.
    #[test]
    fn a_hole_that_is_filled_in_part_is_counted_in_part() {
        let mut blocks: Vec<_> = (0..5).map(|b| (Some(b * 10), b * 10)).collect();
        // 100 ms with nothing, then 40 ms at once and the rest as it is made.
        blocks.extend([(Some(150), 150); 4]);
        blocks.extend((1..20).map(|b| (Some(150 + b * 10), 150 + b * 10)));
        let ahead = ahead(&mut Counted::default(), LEN, &blocks);
        assert_eq!((ahead[4], ahead[5], ahead[6]), (0, 100, 0));
        assert_eq!(ahead[27], 70, "{ahead:?}");
    }

    /// A sender starts again after 850 ms, and its stamps are 12 ms further ahead of its
    /// blocks than before: by them every block comes too soon. The silence is counted in by
    /// when the blocks come, and from there on the count goes on evenly, whatever the last
    /// hole was. (It went back and forth between the two places for good, and most of the
    /// sound was never heard.)
    #[test]
    fn a_sender_that_starts_again_with_its_stamps_further_ahead_is_counted_evenly() {
        for (len, held_up) in [(LEN, false), (LEN, true), (240, false), (240, true)] {
            let length = len as i64 / 48;
            let blocks: Vec<_> = (0..1_000)
                .map(|b: i64| (b * length, b >= 500))
                .map(|(at, again)| {
                    if again {
                        (at + 862, at + 850)
                    } else {
                        (at, at)
                    }
                })
                .map(|(stamp, at)| (Some(stamp), at))
                .collect();
            let mut counted = Counted {
                held_up,
                ..Counted::default()
            };
            let ahead = ahead(&mut counted, len, &blocks);
            assert!(ahead[..500].iter().all(|ms| *ms == 0), "{len} {held_up}");
            // (Within 80 ms: twice the time a hole may take to be filled, and a little.)
            let from = 500 + (80 / length) as usize;
            assert!(
                ahead[from..].iter().all(|ms| *ms == 850),
                "{len} {held_up}: {:?}",
                &ahead[500..560]
            );
        }
    }

    /// Stamps that jump by half a second while the blocks come as before tell of a clock
    /// that was set, not of lost sound.
    #[test]
    fn stamps_that_jump_with_no_time_gone_by_move_nothing() {
        let set = |b: i64| b * 10 + if b >= 5 { 500 } else { 0 };
        let blocks: Vec<_> = (0..100).map(|b| (Some(set(b)), b * 10)).collect();
        assert_eq!(ahead(&mut Counted::default(), LEN, &blocks), [0; 100]);
    }

    /// Without stamps, sound that was held up is counted on, and a pause of 100 ms is
    /// counted in once it is known to be one.
    #[test]
    fn a_pause_without_stamps_is_counted_in_later() {
        let held = |b: i64| (None, if (5..15).contains(&b) { 150 } else { b * 10 });
        let blocks: Vec<_> = (0..100).map(held).collect();
        assert_eq!(ahead(&mut Counted::default(), LEN, &blocks), [0; 100]);
        let paused = |b: i64| (None, b * 10 + if b >= 5 { 100 } else { 0 });
        let blocks: Vec<_> = (0..100).map(paused).collect();
        let ahead = ahead(&mut Counted::default(), LEN, &blocks);
        assert!(ahead[..55].iter().all(|ms| *ms == 0), "{ahead:?}");
        assert!(ahead[55..].iter().all(|ms| *ms == 100), "{ahead:?}");
    }

    /// A jump of 2 s, ahead or back, and another rate, are another source: another clock.
    #[test]
    fn a_jump_or_another_rate_begins_anew() {
        for jump in [2_000 * MS, -2_000 * MS] {
            let mut counted = Counted::default();
            let a = counted.account(Some(STAMPS), RATE, LEN, HERE);
            let b = counted.account(Some(STAMPS + 10 * MS + jump), RATE, LEN, HERE + 10 * MS);
            assert_ne!(a.clock, b.clock);
            assert_eq!(b.first, 0);
        }
        let mut counted = Counted::default();
        let a = counted.account(Some(STAMPS), RATE, LEN, HERE);
        let b = counted.account(Some(STAMPS + 10 * MS), 44_100, 441, HERE + 10 * MS);
        assert_ne!(a.clock, b.clock);
        assert_eq!((b.first, b.rate), (0, 44_100));
        // Two sources never share a clock.
        assert_ne!(Counted::default().clock, Counted::default().clock);
    }

    /// Without stamps a silence of 2 s begins anew, and a shorter one does not. With
    /// stamps, blocks that were only held up on the way are counted on.
    #[test]
    fn a_long_silence_begins_anew_without_stamps_only() {
        let later = |stamped: bool, ms: Ns| {
            let mut counted = Counted::default();
            let a = counted.account(stamped.then_some(STAMPS), RATE, LEN, HERE);
            let stamp = stamped.then_some(STAMPS + 10 * MS);
            let b = counted.account(stamp, RATE, LEN, HERE + ms * MS);
            a.clock == b.clock && b.first == LEN as i64
        };
        assert!(!later(false, 2_000));
        assert!(later(false, 500));
        assert!(later(true, 2_000));
    }

    #[test]
    fn a_stamp_that_says_nothing_is_none() {
        assert_eq!(stamp_of(0), None);
        assert_eq!(stamp_of(-5), None);
        assert_eq!(stamp_of(i64::MAX), None);
        assert_eq!(stamp_of(12), Some(1_200));
    }

    /// Through the receiving end: a source with a 50 ms hole keeps the time after the hole
    /// where it belongs, so nothing is found late and nothing begins anew; one whose stamps
    /// jump by 2 s begins anew once, and is not late after it either.
    #[test]
    fn a_receiving_end_takes_the_count() {
        for (gap_ms, stamp_jump_ms, anew) in [(0, 0, 0), (50, 50, 0), (0, 2_000, 1)] {
            let (writer, reader) = ring(1 << 16);
            let mut net = NetIn::new(
                RATE,
                vec![writer],
                LearnSettings::default(),
                FitSettings::default(),
                TakeSettings::default(),
            );
            let mut counted = Counted::default();
            let mut worst = 0;
            for b in 0..600i64 {
                let (mut at, mut stamp) = (Ns::from(b) * 10 * MS, STAMPS);
                stamp += at;
                if b >= 300 {
                    at += gap_ms * MS;
                    stamp += stamp_jump_ms * MS;
                }
                let now = HERE + at + 12 * MS;
                let account = counted.account(Some(stamp), RATE, LEN, now);
                let late = net.arrived(&account, &[vec![0.5f32; LEN]], now, Clock::Site(1));
                worst = worst.max(late);
            }
            assert_eq!(net.taken_anew(), anew, "{gap_ms} {stamp_jump_ms}");
            assert_eq!(net.grade(), Some(Grade::Estimated));
            assert!(worst < 1_000_000, "{worst} ns late, {gap_ms}");
            assert!(net.wrote() && reader.newest().is_some());
        }
    }

    /// A sender that is started again within a second, and whose sound comes 25 ms later
    /// against its stamps than that of the program before. Counted on it is late from there on,
    /// and waited for until that is found to be no lateness; known to have been connected to
    /// again it begins anew, and needs what a source that has just begun does.
    #[test]
    fn a_sender_started_again_is_not_late_against_the_one_before() {
        let need = |told: bool| {
            let (writer, _reader) = ring(1 << 16);
            let mut net = NetIn::new(
                RATE,
                vec![writer],
                LearnSettings::default(),
                FitSettings::default(),
                TakeSettings::default(),
            );
            let mut counted = Counted::default();
            let mut now = HERE;
            for (began, way, blocks) in [(0, 12, 1_000), (10_700, 37, 200)] {
                if told && began > 0 {
                    counted.another_connection();
                }
                for b in 0..blocks {
                    let at = (began + b * 10) * MS;
                    now = HERE + at + way * MS;
                    let account = counted.account(Some(STAMPS + at), RATE, LEN, now);
                    net.arrived(&account, &[vec![0.5f32; LEN]], now, Clock::Site(1));
                }
            }
            assert_eq!(net.taken_anew(), u64::from(told));
            net.own_need(now)
        };
        assert!(need(false) > 20_000_000, "{} ns", need(false));
        assert!(need(true) <= 10_000_000, "{} ns", need(true));
    }

    /// Connected to again with no sound missing, the count goes on; with some missing, by
    /// its stamps or by when it comes, it is another, and only once.
    #[test]
    fn another_connection_begins_anew_only_where_sound_is_missing() {
        for (stamped, gap_ms, anew) in [
            (true, 0, false),
            (false, 0, false),
            (true, 200, true),
            (false, 200, true),
        ] {
            let mut counted = Counted::default();
            let block = |counted: &mut Counted, ms: Ns| {
                let stamp = stamped.then_some(STAMPS + ms * MS);
                counted.account(stamp, RATE, LEN, HERE + ms * MS)
            };
            counted.another_connection();
            let a = block(&mut counted, 0);
            let b = block(&mut counted, 10);
            assert_eq!((b.first, b.clock), (LEN as i64, a.clock), "the first one");
            counted.another_connection();
            let c = block(&mut counted, 20 + gap_ms);
            let d = block(&mut counted, 30 + gap_ms);
            assert_eq!(c.clock != a.clock, anew, "{stamped} {gap_ms}");
            assert_eq!(c.first, if anew { 0 } else { 2 * LEN as i64 });
            assert_eq!((d.first, d.clock), (c.first + LEN as i64, c.clock));
        }
    }

    /// Another clock is heard here from one block on, years ahead or back: no sound is
    /// missing for it, stamped or not, and the count goes on.
    #[test]
    fn another_time_here_is_no_silence() {
        for years in [1_800_000_000_000 * MS, -1_800_000_000_000 * MS] {
            for stamped in [true, false] {
                let mut counted = Counted::default();
                for b in 0..200i64 {
                    let at = Ns::from(b) * 10 * MS;
                    let here = if b >= 100 { years } else { 0 };
                    let stamp = stamped.then_some(STAMPS + at);
                    let clock = counted.clock;
                    let a = counted.account(stamp, RATE, LEN, HERE + here + at);
                    assert_eq!((a.clock, a.first), (clock, b * LEN as i64), "block {b}");
                }
            }
        }
    }
}
