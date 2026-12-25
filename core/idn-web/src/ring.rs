//! The newest of what a program tells its push channels, numbered in the order it came: a
//! client's place is the number of the last one it has. One copy for the typed events
//! ([`crate::problems`]) and the audit ([`crate::audit`]).

use std::collections::VecDeque;

/// The newest `KEPT` entries, each with its number, from 1.
pub(crate) struct Ring<T, const KEPT: usize> {
    /// The newest entry's number; 0: none yet.
    seq: u64,
    kept: VecDeque<(u64, T)>,
}

impl<T, const KEPT: usize> Default for Ring<T, KEPT> {
    fn default() -> Self {
        Ring {
            seq: 0,
            kept: VecDeque::new(),
        }
    }
}

impl<T, const KEPT: usize> Ring<T, KEPT> {
    /// `entry` as the newest, the oldest let go past `KEPT`.
    pub fn put(&mut self, entry: T) {
        self.seq += 1;
        self.kept.push_back((self.seq, entry));
        if self.kept.len() > KEPT {
            self.kept.pop_front();
        }
    }

    /// The newest entry's number (0: none yet).
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The entries kept after place `seq`, oldest first, each with its number.
    pub fn since(&self, seq: u64) -> impl Iterator<Item = &(u64, T)> {
        self.kept.iter().filter(move |(s, _)| *s > seq)
    }

    /// Whether some entries after place `seq` are no longer kept.
    pub fn lost(&self, seq: u64) -> bool {
        let oldest = self.kept.front().map_or(self.seq + 1, |(s, _)| *s);
        seq + 1 < oldest && seq < self.seq
    }

    /// The entries kept, newest first.
    pub fn newest(&self) -> impl Iterator<Item = &T> {
        self.kept.iter().rev().map(|(_, e)| e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_are_kept_by_number() {
        let mut r = Ring::<char, 3>::default();
        assert_eq!((r.seq(), r.newest().count(), r.lost(0)), (0, 0, false));
        for c in ['a', 'b', 'c', 'd', 'e'] {
            r.put(c);
        }
        assert_eq!(r.seq(), 5);
        assert_eq!(r.newest().copied().collect::<String>(), "edc");
        assert_eq!(
            r.since(3).copied().collect::<Vec<_>>(),
            [(4, 'd'), (5, 'e')]
        );
        assert_eq!(r.since(5).count(), 0);
        // The third is the oldest kept: a place from the second on has missed nothing.
        assert!(r.lost(1) && !r.lost(2) && !r.lost(5));
    }
}
