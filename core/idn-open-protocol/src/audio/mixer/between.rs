//! The sound a source has made between its blocks, counted into the level a lane reads.
//!
//! What a callback finds in the ring after taking its block steps up by a whole source
//! block as each arrives. Read as it is, the level depends on where the callbacks fall
//! between two arrivals: with blocks of one length on two clocks a little apart that place
//! slides slowly, the reading stands still for minutes while the true level moves, and
//! then steps by a block's length at once. (A card's callbacks against a mixer's blocks of
//! the same 256 frames, the clocks 10 ppm apart: an offset of 5.3 ms that came from
//! nowhere, cut, and played twice when the beat came round.)
//!
//! So the callbacks count in what the source has made of its next block by their time: the
//! time since the source's blocks were made ([`Made`]: their arrivals, smoothed), at the
//! device's rate. The sum moves as the true level does, a little every second, and steps
//! at nothing. Its mean over a source block is half a block above the old reading's, taken
//! off again where it is read ([`centre`]), so a lane whose blocks and callbacks slide
//! past each other many times a second holds the level it always did.

/// How fast the time the source's sound was made follows its arrivals: a 16th of what an
/// arrival is off by, so a block a millisecond late moves the reading by a 16th of one.
const FOLLOW: i64 = 16;

/// An arrival further than this from where the blocks before it put it (ns), and further
/// than [`RESTART_BLOCKS`] blocks: the source stopped and started; counted from here.
const RESTART_NS: i64 = 100_000_000;
const RESTART_BLOCKS: i64 = 8;

/// When the sound a source has pushed so far was made: the end of its last block, by this
/// machine's clock ([`crate::ptp::mono_ns`]), its arrivals' jitter smoothed away.
#[derive(Debug, Default)]
pub(crate) struct Made {
    at: Option<i64>,
}

impl Made {
    /// A block of `block_ns` arrived at `now`: when its end was made. Each block moves the
    /// time by its own length, and a 16th of the way to its arrival: blocks that come
    /// late and then all at once are counted as made when they were due.
    pub(crate) fn pushed(&mut self, now: i64, block_ns: i64) -> i64 {
        let at = match self.at {
            None => now,
            Some(before) => {
                let due = before + block_ns;
                let off = now - due;
                if off.abs() > RESTART_NS.max(RESTART_BLOCKS * block_ns) {
                    now
                } else {
                    due + off / FOLLOW
                }
            }
        };
        self.at = Some(at);
        at
    }
}

/// What a callback at `cb` adds to the frames it found in the ring: the frames the source
/// has made since `made`, at `dev_rate`, plus a block (`block` device frames) so the sum
/// is never negative: from none (a block came a whole block early) to three blocks (the
/// next is two blocks late: a source that stopped is not counted on for more).
pub(crate) fn counted(cb: i64, made: i64, block: u32, dev_rate: u32) -> u64 {
    let b = i64::from(block);
    let since = cb.saturating_sub(made).clamp(-4_000_000_000, 4_000_000_000);
    let frames = since * i64::from(dev_rate) / 1_000_000_000;
    (b + frames.clamp(-b, 2 * b)) as u64
}

/// What [`counted`] added on average over a source block of `block` device frames, in
/// frames: the block it adds, and the half block the source has made at a callback that
/// falls anywhere.
pub(crate) fn centre(block: u32) -> f64 {
    1.5 * f64::from(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const BLOCK: u32 = 256;

    fn block_ns() -> i64 {
        i64::from(BLOCK) * 1_000_000_000 / i64::from(RATE)
    }

    /// The level read over a second of a source and a device with blocks of one length,
    /// the device's clock `ppm` fast, the source's first block `phase_ns` after a
    /// callback: the old reading (the ring after each callback) and the new one, frames.
    fn second(phase_ns: i64, ppm: f64, from_s: i64) -> (f64, f64) {
        let b = block_ns();
        let cb_every = (b as f64 * (1.0 - ppm * 1e-6)) as i64;
        let (t0, t1) = (from_s * 1_000_000_000, (from_s + 1) * 1_000_000_000);
        let mut made = Made::default();
        let (mut ring, mut next_push, mut next_cb) = (4 * i64::from(BLOCK), phase_ns, 0i64);
        let mut at = 0;
        let (mut old, mut new, mut n) = (0.0, 0.0, 0);
        while next_cb < t1 {
            if next_push <= next_cb {
                ring += i64::from(BLOCK);
                at = made.pushed(next_push, b);
                next_push += b;
                continue;
            }
            ring -= i64::from(BLOCK);
            if next_cb >= t0 {
                old += ring as f64;
                new += ring as f64 + counted(next_cb, at, BLOCK, RATE) as f64 - centre(BLOCK);
                n += 1;
            }
            next_cb += cb_every;
        }
        (old / f64::from(n), new / f64::from(n))
    }

    #[test]
    fn the_level_moves_with_the_clocks_and_never_by_a_block() {
        // 10 ppm apart: the callbacks slide past the source's blocks once in 533 s. Over
        // 20 minutes the old reading stands still and then steps by a block; the new one
        // moves by what the clocks did in each second, and no more.
        let phase = block_ns() / 3;
        let (mut old_step, mut new_step) = (0.0f64, 0.0f64);
        let (mut before_old, mut before_new) = second(phase, 10.0, 0);
        let first = before_new;
        for s in (10..1200).step_by(10) {
            let (old, new) = second(phase, 10.0, s);
            old_step = old_step.max((old - before_old).abs());
            new_step = new_step.max((new - before_new).abs());
            (before_old, before_new) = (old, new);
        }
        assert!(
            old_step > 200.0,
            "the old reading stepped by {old_step} frames"
        );
        // (10 ppm for 10 s is 4.8 frames.)
        assert!(
            new_step < 8.0,
            "the new reading stepped by {new_step} frames"
        );
        // (And it went where the clocks did: 10 ppm of 1190 s is 571 frames.)
        let moved = (before_new - first).abs();
        assert!((moved - 571.0).abs() < 12.0, "moved {moved} frames");
    }

    #[test]
    fn the_level_on_one_clock_is_the_same_wherever_the_callbacks_fall() {
        // On one clock the true level is the same whatever the place between two blocks;
        // the old reading differed by up to a block with it.
        let b = block_ns();
        let levels: Vec<(f64, f64)> = (0..8).map(|k| second(b * k / 8 + 1000, 0.0, 2)).collect();
        let spread = |f: fn(&(f64, f64)) -> f64| {
            let (lo, hi) = levels
                .iter()
                .map(f)
                .fold((f64::MAX, f64::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)));
            hi - lo
        };
        // (The old one here is the same ring count each time: its place shows as the true
        // level's difference instead, which the new reading says.)
        assert!(spread(|l| l.0) < 1.0);
        let new = spread(|l| l.1);
        assert!((new - 224.0).abs() < 4.0, "the readings span {new} frames");
    }

    #[test]
    fn late_blocks_that_come_at_once_are_counted_as_made_when_due() {
        let b = block_ns();
        let mut made = Made::default();
        let mut at = 0;
        for k in 0..200 {
            at = made.pushed(k * b, b);
        }
        assert_eq!(at, 199 * b);
        // Six blocks 30 ms late, all at once: the first counts as made a little after it
        // was due, the last near its arrival.
        let now = 205 * b + 3_000_000;
        let first = made.pushed(now, b);
        assert!((first - 200 * b) < 3_000_000, "{}", first - 200 * b);
        for _ in 0..5 {
            at = made.pushed(now, b);
        }
        assert!((now - at).abs() < 6_000_000, "{}", now - at);
        // A source that stopped for a second starts from its arrival.
        let later = now + 1_000_000_000;
        assert_eq!(made.pushed(later, b), later);
    }

    #[test]
    fn what_is_counted_is_bounded() {
        let b = block_ns();
        assert_eq!(counted(0, 0, BLOCK, RATE), u64::from(BLOCK));
        assert_eq!(counted(b / 2, 0, BLOCK, RATE), u64::from(BLOCK) + 127);
        assert_eq!(counted(10 * b, 0, BLOCK, RATE), 3 * u64::from(BLOCK));
        assert_eq!(counted(-10 * b, 0, BLOCK, RATE), 0);
        assert_eq!(
            counted(i64::MAX, i64::MIN / 2, BLOCK, RATE),
            3 * u64::from(BLOCK)
        );
    }
}
