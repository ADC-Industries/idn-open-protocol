//! How the desk's clock keeps up when it runs late: the blocks it still makes, one after
//! another without a pause, and those it leaves out. Pure: the time is an argument.

use std::time::Duration;

/// The clock may be later than this at most, whatever is asked for: its queues hold as much.
const CATCH_UP_MOST: Duration = Duration::from_millis(200);

/// A clock that never waits pauses this often at the least, whatever is asked for: a
/// real-time thread may run 200 ms without a pause, and is put back to normal priority at
/// half of that.
const BREATHE_MOST: Duration = Duration::from_millis(75);

/// The pause, long enough that the thread really blocks. A wait at least as long counts as
/// one.
const BREATH: Duration = Duration::from_micros(50);

/// What the queues behind the clock hold beyond the blocks it makes up at once.
const HELD_BESIDE: Duration = Duration::from_millis(10);

/// How the desk's clock keeps up on a machine short of processor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeepUpConfig {
    /// A block is still made when it starts up to this late, and the late ones are made one
    /// after another without a pause. Later than that, the clock goes on from now and leaves
    /// out the blocks whose time has gone by. The queues to the network and to the in-ears
    /// hold as much. Default 50 ms, 200 at most.
    pub catch_up: Duration,
    /// A clock that has blocks to make all the time pauses for a moment this often. (A
    /// real-time thread must; and on a busy machine each pause costs the wait for its next
    /// turn, which can be a whole block.) 0: before every block. Default 50 ms, 75 at most.
    /// Not used on Windows, where the clock needs no such pause.
    pub breathe: Duration,
}

impl Default for KeepUpConfig {
    fn default() -> Self {
        KeepUpConfig {
            catch_up: Duration::from_millis(50),
            breathe: Duration::from_millis(50),
        }
    }
}

impl KeepUpConfig {
    /// Blocks of `block` samples a queue behind the clock holds: all it may make at once when
    /// it catches up, and 10 ms more; 8 at least.
    pub(in crate::engine) fn blocks_held(&self, rate: u32, block: usize) -> usize {
        let held = self.catch_up.min(CATCH_UP_MOST) + HELD_BESIDE;
        let samples = (held.as_micros() as u64 * u64::from(rate)).div_ceil(1_000_000);
        (samples as usize).div_ceil(block.max(1)).max(8)
    }
}

/// The clock's own state of it. Times are since the clock's start.
pub(in crate::engine) struct KeepUp {
    catch_up: Duration,
    breathe: Duration,
    period: Duration,
    /// When the thread last blocked.
    blocked: Duration,
}

impl KeepUp {
    /// For blocks of `period`.
    pub(in crate::engine) fn new(cfg: &KeepUpConfig, period: Duration) -> KeepUp {
        KeepUp {
            catch_up: cfg.catch_up.min(CATCH_UP_MOST),
            breathe: cfg.breathe.min(BREATHE_MOST),
            period,
            blocked: Duration::ZERO,
        }
    }

    /// The wait for a block began at `from` and was over at `now`. (One whose sound was
    /// there already didn't block.)
    pub(in crate::engine) fn waited(&mut self, from: Duration, now: Duration) {
        if now.saturating_sub(from) >= BREATH {
            self.blocked = now;
        }
    }

    /// How long to pause before the block at `now`: `None` when the thread has blocked
    /// lately.
    pub(in crate::engine) fn breath(&self, now: Duration) -> Option<Duration> {
        (now.saturating_sub(self.blocked) >= self.breathe).then_some(BREATH)
    }

    /// That pause was over at `now`.
    pub(in crate::engine) fn breathed(&mut self, now: Duration) {
        self.blocked = now;
    }

    /// How many blocks to leave out before a block that would start `late`: none while it
    /// can be caught up, else those whose time has gone by, never more than that.
    pub(in crate::engine) fn skip(&self, late: Duration) -> u64 {
        if late <= self.catch_up {
            return 0;
        }
        (late.as_nanos() / self.period.as_nanos().max(1)) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    /// 128 samples at 48 kHz, as the clock reckons it.
    const PERIOD: u64 = 2_666_000;
    /// The busy time, of the 15 s looked at.
    const LOADED: std::ops::Range<u64> = 1_000 * MS..13_000 * MS;
    /// On the busy machine a thread that blocked waits this long for its next turn, by
    /// turns: 2.5 ms on the average.
    const QUEUE: [u64; 4] = [MS, 4 * MS, 2 * MS, 3 * MS];
    /// And one that runs on is set aside after this long, for as long: half the time.
    const SLICE: u64 = 3 * MS;

    /// The clock's thread on a machine whose processor others want too, in pretend time.
    struct Machine {
        now: u64,
        turns: usize,
        left: u64,
        /// Since when it has run without blocking, and the longest it did.
        since: u64,
        longest: u64,
    }

    impl Machine {
        fn blocks_until(&mut self, until: u64) {
            self.longest = self.longest.max(self.now - self.since);
            self.now = self.now.max(until);
            self.now += if LOADED.contains(&self.now) {
                self.turns += 1;
                QUEUE[self.turns % QUEUE.len()]
            } else {
                MS / 20
            };
            self.left = SLICE;
            self.since = self.now;
        }

        fn works(&mut self, mut ns: u64) {
            while ns > 0 {
                if !LOADED.contains(&self.now) {
                    self.now += ns;
                    return;
                }
                let part = ns.min(self.left);
                self.now += part;
                self.left -= part;
                ns -= part;
                if self.left == 0 {
                    self.now += SLICE;
                    self.left = SLICE;
                }
            }
        }
    }

    /// 15 s of a clock whose blocks take `work` each, 12 of them on the busy machine: the
    /// sound left out, ns, and the longest it ran without blocking, ns.
    fn run(cfg: KeepUpConfig, work: u64) -> (u64, u64) {
        let ns = Duration::from_nanos;
        let mut m = Machine {
            now: 0,
            turns: 0,
            left: SLICE,
            since: 0,
            longest: 0,
        };
        let mut keep = KeepUp::new(&cfg, ns(PERIOD));
        let (mut k, mut left_out) = (0, 0);
        while m.now < 15_000 * MS {
            let due = (k + 1) * PERIOD;
            let from = m.now;
            if due > m.now {
                m.blocks_until(due);
            }
            keep.waited(ns(from), ns(m.now));
            if let Some(pause) = keep.breath(ns(m.now)) {
                m.blocks_until(m.now + pause.as_nanos() as u64);
                keep.breathed(ns(m.now));
            }
            let skip = keep.skip(ns(m.now.saturating_sub(due)));
            if skip > 0 {
                assert!(skip * PERIOD <= m.now - due, "more than its lateness");
                left_out += skip;
                k += skip;
                continue;
            }
            m.works(work);
            k += 1;
        }
        (left_out * PERIOD, m.longest)
    }

    /// Half the processor is enough for blocks that need a tenth of it: none is left out,
    /// however long each turn is waited for.
    #[test]
    fn half_the_processor_costs_a_light_desk_nothing() {
        for work in [MS / 4, MS * 2 / 5] {
            assert_eq!(run(KeepUpConfig::default(), work).0, 0, "{work} ns a block");
        }
    }

    /// A pause before every block gives the processor away each time, and the waits for the
    /// next turn, not the work, then decide how many blocks are made.
    #[test]
    fn a_pause_before_every_block_loses_sound_there_was_time_for() {
        let every = KeepUpConfig {
            breathe: Duration::ZERO,
            ..KeepUpConfig::default()
        };
        let (lost, _) = run(every, MS / 4);
        assert!(lost > 300 * MS, "{lost} ns");
    }

    /// Blocks that need three quarters of the processor and get half: what is left out is
    /// the time they truly lack, but for the few pauses.
    #[test]
    fn a_heavy_desk_loses_no_more_than_the_time_it_lacks() {
        let work = 2 * MS;
        let given = (LOADED.end - LOADED.start) / 2;
        let lacked = (LOADED.end - LOADED.start) - given / work * PERIOD;
        let (lost, longest) = run(KeepUpConfig::default(), work);
        assert!(
            lost <= lacked + lacked / 10,
            "{lost} ns of {lacked} ns lacked"
        );
        // And it blocks well within the 200 ms a real-time thread has.
        assert!(longest < 100 * MS, "{longest} ns without a pause");
    }

    /// One stop: caught up whole up to the limit, past it no more left out than it took.
    #[test]
    fn one_stop_is_caught_up_or_left_out() {
        let ms = Duration::from_millis;
        let keep = KeepUp::new(&KeepUpConfig::default(), Duration::from_micros(2_666));
        assert_eq!(keep.skip(Duration::ZERO), 0);
        assert_eq!(keep.skip(ms(50)), 0);
        assert_eq!(keep.skip(ms(60)), 22);
        // Another limit; one past the most is that.
        let limit = |catch_up| {
            let cfg = KeepUpConfig {
                catch_up,
                ..KeepUpConfig::default()
            };
            KeepUp::new(&cfg, ms(2))
        };
        assert_eq!(limit(ms(20)).skip(ms(21)), 10);
        assert_eq!(limit(ms(900)).skip(ms(200)), 0);
        assert_eq!(limit(ms(900)).skip(ms(202)), 101);
    }

    /// A wait that blocked is a pause; one whose sound was there already isn't.
    #[test]
    fn a_wait_that_blocked_is_a_pause() {
        let ms = Duration::from_millis;
        let mut keep = KeepUp::new(&KeepUpConfig::default(), ms(2));
        assert_eq!(keep.breath(ms(49)), None);
        assert_eq!(keep.breath(ms(50)), Some(BREATH));
        keep.waited(ms(50), ms(50) + Duration::from_micros(5));
        assert_eq!(keep.breath(ms(51)), Some(BREATH));
        keep.waited(ms(51), ms(52));
        assert_eq!(keep.breath(ms(101)), None);
        keep.breathed(ms(110));
        assert_eq!(keep.breath(ms(159)), None);
        assert_eq!(keep.breath(ms(160)), Some(BREATH));
    }

    /// The queues hold what the clock makes at once when it catches up, and 10 ms more,
    /// whatever the block and the rate.
    #[test]
    fn the_queues_hold_what_is_caught_up() {
        let cfg = KeepUpConfig::default();
        for rate in [44_100, 48_000, 96_000] {
            for block in [16, 32, 64, 128, 256, 1024] {
                let n = cfg.blocks_held(rate, block);
                assert!(
                    n >= 8 && n * block >= rate as usize * 6 / 100,
                    "{rate} {block}: {n}"
                );
            }
        }
        assert_eq!(cfg.blocks_held(48_000, 128), 23);
        assert_eq!(cfg.blocks_held(48_000, 1024), 8);
        assert_eq!(cfg.blocks_held(96_000, 32), 180);
    }
}
