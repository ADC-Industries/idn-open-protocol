//! Whether a source is heard at all while its sound arrives.
//!
//! Sound that is missing now and then is covered and counted. A source of which everything
//! is missing for seconds, block after block arriving, is another matter: it is played at a
//! place where its sound is not. Nothing else need show that, so it is looked for here, by
//! the two figures every player has: that a block came, and how many samples were missing
//! so far.

use crate::time::Ns;

/// When a source counts as not heard.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UnheardSettings {
    /// The share of its samples that must be missing.
    pub share: f64,
    /// For how long without a break, in nanoseconds.
    pub for_ns: i64,
    /// How long each look at the count takes, in nanoseconds: the first one that finds less
    /// missing ends it.
    pub look_ns: i64,
}

impl Default for UnheardSettings {
    fn default() -> Self {
        Self {
            share: 0.9,
            for_ns: 3_000_000_000,
            look_ns: 1_000_000_000,
        }
    }
}

/// Looks at one source. See the module's text.
#[derive(Clone, Copy, Debug, Default)]
pub struct Unheard {
    settings: UnheardSettings,
    /// When the running look began, and the samples missing until then.
    look: Option<(Ns, u64)>,
    /// Since when it has not been heard.
    since: Option<Ns>,
    told: bool,
}

impl Unheard {
    /// Nothing seen yet.
    pub fn new(settings: UnheardSettings) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    /// A block of the source, of `rate` samples a second, arrived at `now`, and `missing` of
    /// its samples were missing when they were due so far. Gives whether it is not heard.
    /// Takes no memory.
    ///
    /// Only the time in which blocks arrive counts: a source that pauses is silent by
    /// itself.
    pub fn note(&mut self, missing: u64, rate: u32, now: Ns) -> bool {
        let look = Ns::from(self.settings.look_ns.max(1));
        let runs = |(at, before): (Ns, u64)| {
            let ran = now - at;
            (0..=look * 2).contains(&ran) && missing >= before
        };
        let Some((at, before)) = self.look.filter(|look| runs(*look)) else {
            // (The first block, one after a pause, another clock, or a source counted anew.)
            self.look = Some((now, missing));
            (self.since, self.told) = (None, false);
            return false;
        };
        let ran = now - at;
        if ran >= look {
            let due = ran as f64 * 1e-9 * f64::from(rate);
            let silent = (missing - before) as f64 >= due * self.settings.share;
            self.since = silent.then(|| self.since.unwrap_or(at));
            let long = Ns::from(self.settings.for_ns);
            self.told = self.since.is_some_and(|since| now - since >= long);
            self.look = Some((now, missing));
        }
        self.told
    }

    /// Whether it was not heard as of the last block.
    pub fn told(&self) -> bool {
        self.told
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const BLOCK: u64 = 480;
    const STEP: Ns = 10_000_000;

    /// Blocks of 10 ms for `seconds`, `lost` of each one's samples missing. Gives in which
    /// blocks it was told as not heard: the first and how many.
    fn run(u: &mut Unheard, at: &mut (Ns, u64), seconds: u64, lost: u64) -> (Option<u64>, u64) {
        let (mut first, mut count) = (None, 0);
        for block in 0..seconds * 100 {
            at.0 += STEP;
            at.1 += lost;
            if u.note(at.1, RATE, at.0) {
                first = first.or(Some(block));
                count += 1;
            }
        }
        (first, count)
    }

    /// Nothing heard for five seconds: told after three, and no longer within a second of
    /// its being heard again.
    #[test]
    fn a_source_that_plays_nothing_is_told_and_then_no_more() {
        let (mut u, mut at) = (Unheard::default(), (0, 0));
        assert_eq!(run(&mut u, &mut at, 10, 0), (None, 0));
        let (first, count) = run(&mut u, &mut at, 5, BLOCK);
        let first = first.expect("told");
        assert!((300..=410).contains(&first), "block {first}");
        assert_eq!(count, 500 - first, "without a break");
        let (_, count) = run(&mut u, &mut at, 5, 0);
        assert!(count <= 110, "{count} blocks more");
        assert!(!u.told());
    }

    /// Half of the sound missing, two seconds of all of it, and a source that pauses or is
    /// counted from nothing again are not that.
    #[test]
    fn a_bad_path_and_a_pause_are_not_told() {
        let (mut u, mut at) = (Unheard::default(), (0, 0));
        assert_eq!(run(&mut u, &mut at, 20, BLOCK / 2).1, 0);
        assert_eq!(run(&mut u, &mut at, 2, BLOCK).1, 0);
        assert_eq!(run(&mut u, &mut at, 5, 0).1, 0);
        // A block every ten seconds, all that lies between counted as missing.
        for _ in 0..10 {
            at.0 += 1_000 * STEP;
            at.1 += 1_000 * BLOCK;
            assert!(!u.note(at.1, RATE, at.0));
        }
        // The clock goes on elsewhere, and the count begins again.
        at = (1_800_000_000_000_000_000, 0);
        assert_eq!(run(&mut u, &mut at, 5, 0).1, 0);
    }
}
