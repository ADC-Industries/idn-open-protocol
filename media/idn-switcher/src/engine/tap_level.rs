//! How many of an input's pictures its own recording ([`super::Switcher::tap_input`]) takes:
//! all of them, or fewer while the machine can't keep up. A picture left out is left out before it
//! is read back or converted; the sound and the time go on, so the file keeps its timing.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A recording takes every picture this long after it began, whatever its level: its file
/// begins with one.
const BEGINS: Duration = Duration::from_secs(2);

/// How many pictures an [`InputTap`](super::InputTap) takes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TapLevel {
    /// Every one.
    #[default]
    Full,
    /// Every second one.
    Half,
    /// None: its sound alone.
    Paused,
}

impl TapLevel {
    /// Its name in the API: `full`, `half` or `paused`.
    pub fn name(self) -> &'static str {
        match self {
            TapLevel::Full => "full",
            TapLevel::Half => "half",
            TapLevel::Paused => "paused",
        }
    }
}

/// A tap's level, and the pictures it went without.
#[derive(Debug, Default)]
pub(super) struct TapState {
    level: AtomicU8,
    skipped: AtomicU64,
    /// Its input has had a picture for it.
    pictured: AtomicBool,
    /// Pictures handed to its worker that it hasn't taken yet.
    waiting: AtomicUsize,
}

impl TapState {
    pub(super) fn set(&self, level: TapLevel) {
        self.level.store(level as u8, Ordering::Relaxed);
    }

    /// Pictures left out so far.
    pub(super) fn skipped(&self) -> u64 {
        self.skipped.load(Ordering::Relaxed)
    }

    /// Its input has a picture for it.
    pub(super) fn picture(&self) {
        self.pictured.store(true, Ordering::Relaxed);
    }

    /// Whether its input had one yet.
    pub(super) fn pictured(&self) -> bool {
        self.pictured.load(Ordering::Relaxed)
    }

    /// One goes to its worker.
    pub(super) fn hand(&self) {
        self.waiting.fetch_add(1, Ordering::Relaxed);
    }

    /// Its worker has taken one, or there was no place for the one just handed.
    pub(super) fn taken(&self) {
        self.waiting.fetch_sub(1, Ordering::Relaxed);
    }

    /// How many wait for its worker.
    pub(super) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }

    /// One left out.
    pub(super) fn skip(&self) {
        self.skipped.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the tap begun at `since` takes its picture number `n`; one it doesn't is
    /// counted.
    pub(super) fn takes(&self, n: u64, since: Instant) -> bool {
        let level = self.level.load(Ordering::Relaxed);
        let takes = level == TapLevel::Full as u8
            || since.elapsed() < BEGINS
            || (level == TapLevel::Half as u8 && n.is_multiple_of(2));
        if !takes {
            self.skip();
        }
        takes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_leaves_pictures_out_and_counts_them() {
        let Some(long_ago) = Instant::now().checked_sub(BEGINS * 2) else {
            return; // (A machine started a moment ago.)
        };
        let t = TapState::default();
        let taken = |since| (0..10).filter(|n| t.takes(*n, since)).count();
        assert_eq!((taken(long_ago), t.skipped()), (10, 0));
        t.set(TapLevel::Half);
        assert_eq!((taken(long_ago), t.skipped()), (5, 5));
        t.set(TapLevel::Paused);
        assert_eq!((taken(long_ago), t.skipped()), (0, 15));
        // One just begun has its first pictures.
        assert_eq!((taken(Instant::now()), t.skipped()), (10, 15));
        t.set(TapLevel::Full);
        assert_eq!((taken(long_ago), t.skipped()), (10, 15));
    }
}
