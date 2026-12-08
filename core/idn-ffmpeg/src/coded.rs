//! Compressed pictures (or sound) kept by their time while the decoder works, then
//! attached to what it decodes from them: a stream passed through as it came beside the
//! decoded one (§E.19.2: the file player, ingest, the site link's received sources).

use std::collections::VecDeque;

/// The last `cap` coded items, by time stamp, oldest first.
pub(crate) struct CodedByPts<T> {
    items: VecDeque<(i64, T)>,
    cap: usize,
}

impl<T> CodedByPts<T> {
    /// Keeping at most `cap` (the oldest dropped: their pictures never came).
    pub(crate) fn new(cap: usize) -> Self {
        CodedByPts {
            items: VecDeque::with_capacity(cap),
            cap,
        }
    }

    pub(crate) fn push(&mut self, pts: i64, item: T) {
        self.items.push_back((pts, item));
        while self.items.len() > self.cap {
            self.items.pop_front();
        }
    }

    /// The item of time `pts`, taken out, wherever it is (a decoder that reorders).
    pub(crate) fn take(&mut self, pts: i64) -> Option<T> {
        let i = self.items.iter().position(|c| c.0 == pts)?;
        self.items.remove(i).map(|c| c.1)
    }

    /// The item of time `pts`, decoded in order: older ones are dropped (they never got a
    /// picture).
    pub(crate) fn take_in_order(&mut self, pts: i64) -> Option<T> {
        while self.items.front().is_some_and(|c| c.0 < pts) {
            self.items.pop_front();
        }
        if self.items.front().is_some_and(|c| c.0 == pts) {
            self.items.pop_front().map(|c| c.1)
        } else {
            None
        }
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coded_items_are_found_by_time() {
        let mut c = CodedByPts::new(3);
        for t in 0..5 {
            c.push(t, t * 10);
        }
        // Only the last three kept.
        assert_eq!(c.take(1), None);
        assert_eq!(c.take(3), Some(30));
        assert_eq!(c.take(3), None);
        assert_eq!(c.take_in_order(4), Some(40), "2 dropped on the way");
        assert_eq!(c.take(2), None);
        c.push(7, 70);
        c.clear();
        assert_eq!(c.take_in_order(7), None);
    }
}
