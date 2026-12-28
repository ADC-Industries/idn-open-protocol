//! A lasting step of the sound against its time stamps, brought back gradually.
//!
//! The encoder's count of samples is the sound's clock. Where the stamps move away from it
//! for good (a source that started over, its sound held back otherwise after a cut), the
//! sound is made a thousandth longer or shorter until the two agree: 1 ms a second.
//!
//! How much there is to bring back is measured once and counted down as it is done. (It was
//! eased until a second's mean was within half a millisecond, and turned round only over
//! 2 ms the other way. A second's easing is as long as that window is wide, and was longer
//! where each block took a whole sample, 800 of them to a block: a step whose way led past
//! the window went on past it, and back past it again: 6 s one way, 6 s the other, 7 ms to
//! and fro, for as long as the encode ran.)

use super::*;

/// Sound eased back to its stamps, in samples at the encoder's rate.
pub(super) struct Easing {
    /// What is still to be brought back: above zero the sound is made longer by it (it
    /// comes too early by its stamps), below shorter.
    owed: i64,
    /// Samples that went since the last one added or left out.
    since: usize,
    /// The second under way: since when, the sum of how far the sample clock was ahead of
    /// the stamps beyond what is owed, and of how many blocks.
    from: Instant,
    sum: i64,
    n: i64,
    /// That a step is eased, said in the log now and then.
    said: idn_open_protocol::log::Throttle,
}

impl Easing {
    pub(super) fn new(now: Instant) -> Easing {
        Easing {
            owed: 0,
            since: 0,
            from: now,
            sum: 0,
            n: 0,
            said: idn_open_protocol::log::Throttle::new(Duration::from_secs(60)),
        }
    }

    /// The sound was lined up at once: nothing is owed, and what was seen is from before it.
    pub(super) fn clear(&mut self, now: Instant) {
        self.owed = 0;
        (self.from, self.sum, self.n) = (now, 0, 0);
    }

    /// A block that comes while the sample clock is `ahead` samples ahead of its stamp.
    /// Whether the sound is to be lined up at once instead: over 50 ms off.
    ///
    /// By a second's mean, not each block's, which jitters (eased by it, the pitch swung
    /// either way): over 2 ms beyond what is owed is a step, owed from now on. While one is
    /// eased over half a millisecond counts (the rest of a step that fell in the middle of a
    /// second), but turns nothing round.
    pub(super) fn look(&mut self, ahead: i64, rate: u32, now: Instant) -> bool {
        self.sum += ahead + self.owed;
        self.n += 1;
        if now.saturating_duration_since(self.from) < Duration::from_secs(1) {
            return false;
        }
        let mean = self.sum / self.n;
        (self.from, self.sum, self.n) = (now, 0, 0);
        let rate = i64::from(rate);
        let step = mean.abs() > rate / 500;
        if !step && (self.owed == 0 || mean.abs() <= rate / 2000) {
            return false;
        }
        let owed = self.owed - mean;
        if owed.abs() > rate / 20 {
            return true;
        }
        if self.owed == 0 {
            self.said.log(
                &format!(
                    "gateway: the sound is {:.1} ms off its time stamps: brought back by 1 ms a second",
                    owed.abs() as f64 * 1000.0 / rate.max(1) as f64
                ),
                "such",
            );
        }
        let on = step || owed.signum() == self.owed.signum();
        self.owed = if on { owed } else { 0 };
        false
    }

    /// How long a block of `n` samples is made: a sample more or less for each thousand that
    /// went, over the blocks (a whole number of each block's own left the rest of its
    /// thousand out: 0.52 ms a second at 25 blocks a second, 0.63 at 30, for the 1 it should
    /// be), and no more than is owed.
    pub(super) fn take(&mut self, n: usize) -> usize {
        if self.owed == 0 {
            return n;
        }
        let went = self.since + n;
        self.since = went % 1000;
        let by = self.owed.signum() * self.owed.abs().min((went / 1000) as i64);
        self.owed -= by;
        (n as i64 + by) as usize
    }

    /// What is still to be brought back, µs at `rate`: above zero the sound goes later, below
    /// earlier.
    pub(super) fn owed_us(&self, rate: u32) -> i32 {
        (self.owed * 1_000_000 / i64::from(rate.max(1))) as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// A step is eased out by 1 ms a second whatever the length of the blocks: a sample in each
    /// thousand, those a block doesn't fill counted on into the next; and by no more than it.
    #[test]
    fn a_step_is_eased_by_a_ms_a_second_at_every_frame_rate() {
        for block in [800usize, 960, 1600, 1920, 2000] {
            for way in [1i64, -1] {
                let mut e = Easing::new(Instant::now());
                e.owed = way * 600;
                let mut run = |s: usize| {
                    let blocks = s * RATE as usize / block;
                    let out: usize = (0..blocks).map(|_| e.take(block)).sum();
                    out as i64 - (blocks * block) as i64
                };
                assert_eq!(run(10), way * 480, "blocks of {block}");
                assert_eq!(run(10), way * 120, "blocks of {block}");
            }
        }
    }

    /// What became of a step of the stamps.
    struct Settled {
        /// The sound was made longer at some time, and shorter at some time.
        longer: bool,
        shorter: bool,
        /// Its last eased block, seconds after the step.
        after_s: f64,
        /// How far from its stamps it is at the end, ms.
        off: f64,
        /// The most said to be owed, ms.
        said: f64,
    }

    /// Blocks of `block` samples, whose stamps move by `step` samples with block `at`;
    /// `uneven`: every second one is stamped a block late, as beside a source of half the
    /// frames.
    fn stepped(block: i64, step: i64, at: i64, uneven: bool) -> Settled {
        let t0 = Instant::now();
        let mut e = Easing::new(t0);
        let mut s = Settled {
            longer: false,
            shorter: false,
            after_s: 0.0,
            off: 0.0,
            said: 0.0,
        };
        let secs = step.abs() / 48 + 10;
        let mut clock = 0;
        for k in 0..at + secs * i64::from(RATE) / block {
            let now = t0 + Duration::from_nanos((k * block * 1_000_000_000 / 48_000) as u64);
            let mut stamp = k * block + if k >= at { step } else { 0 };
            if uneven {
                stamp += (k % 2) * block - block / 2;
            }
            assert!(!e.look(clock - stamp, RATE, now), "lined up at once");
            s.said = s.said.max(f64::from(e.owed_us(RATE).abs()) / 1000.0);
            let n = e.take(block as usize) as i64;
            clock += n;
            if n != block {
                s.longer |= n > block;
                s.shorter |= n < block;
                s.after_s = ((k - at) * block) as f64 / 48_000.0;
            }
            s.off = (clock - (k + 1) * block - step) as f64 / 48.0;
        }
        s
    }

    /// The stamps move once, by anything from 2.5 to 48 ms, wherever in a second: the sound
    /// goes there one way, in as many seconds as that is ms and 2.5 at most to see it, stays
    /// there, and what is owed was said. (With blocks of 800, about one step in eight had it
    /// swing by 7 ms for ever.)
    #[test]
    fn a_step_settles_in_one_approach() {
        for block in [800, 960, 1600, 1920] {
            for at in [180, 187, 193, 204] {
                for tenths in (25..480i64).step_by(3) {
                    for (way, uneven) in [(1i64, false), (-1, false), (1, true), (-1, true)] {
                        let what = format!("{way} × {tenths}/10 ms at {at}, blocks of {block}");
                        let s = stepped(block, way * tenths * 48 / 10, at, uneven);
                        assert_eq!((s.longer, s.shorter), (way > 0, way < 0), "{what}");
                        let ms = tenths as f64 / 10.0;
                        assert!(s.after_s < ms + 2.5, "{what}: {} s", s.after_s);
                        assert!(s.off.abs() < 1.0, "{what}: {} ms off", s.off);
                        assert!((s.said - ms).abs() < 2.5, "{what}: said {} ms", s.said);
                    }
                }
            }
        }
    }

    /// Up to 2 ms is left as it is, over 50 ms lined up at once, and then nothing is owed.
    #[test]
    fn small_steps_stay_and_large_ones_are_not_eased() {
        let t0 = Instant::now();
        let mut e = Easing::new(t0);
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(!e.look(90, RATE, at(1)));
        assert_eq!((e.take(4000), e.owed_us(RATE)), (4000, 0));
        assert!(!e.look(-480, RATE, at(2)));
        assert_eq!(e.owed_us(RATE), 10_000);
        assert!(e.look(-3000, RATE, at(3)));
        e.clear(at(3));
        assert_eq!((e.take(4000), e.owed_us(RATE)), (4000, 0));
    }
}
