//! What is under way now: nothing is done twice at once, nor too much at once.

use super::*;
use idn_common::sync::CondvarOk as _;
use std::collections::BTreeSet;
use std::sync::Condvar;

/// How often one waiting for its turn looks whether it still wants it.
const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// The things (files fetched, inputs tried) under way now.
pub(super) struct UnderWay<K: Ord + Clone> {
    now: Mutex<BTreeSet<K>>,
    ended: Condvar,
}

/// One of them, under way until this is dropped.
pub(super) struct Turn<K: Ord + Clone> {
    of: Arc<UnderWay<K>>,
    what: K,
}

impl<K: Ord + Clone> Default for UnderWay<K> {
    fn default() -> Self {
        UnderWay {
            now: Mutex::new(BTreeSet::new()),
            ended: Condvar::new(),
        }
    }
}

impl<K: Ord + Clone> UnderWay<K> {
    /// Whether `what` is under way.
    #[cfg(any(test, feature = "ffmpeg"))]
    pub(super) fn has(&self, what: &K) -> bool {
        self.now.lock_ok().contains(what)
    }

    /// Begins `what`; `None` when it is under way already.
    pub(super) fn begin(self: &Arc<Self>, what: K) -> Option<Turn<K>> {
        let new = self.now.lock_ok().insert(what.clone());
        new.then(|| Turn {
            of: self.clone(),
            what,
        })
    }

    /// Begins `what` once it isn't under way and fewer than `most` are; `None` when `gone`
    /// says it is no longer wanted.
    pub(super) fn wait(
        self: &Arc<Self>,
        what: K,
        most: usize,
        gone: &dyn Fn() -> bool,
    ) -> Option<Turn<K>> {
        loop {
            // (Asked with nothing held: it looks at the service.)
            if gone() {
                return None;
            }
            let busy = |now: &BTreeSet<K>| now.contains(&what) || now.len() >= most;
            let mut now = self.now.lock_ok();
            if busy(&now) {
                now = self.ended.wait_timeout_ok(now, LOOK_AGAIN).0;
            }
            if !busy(&now) {
                now.insert(what.clone());
                drop(now);
                return Some(Turn {
                    of: self.clone(),
                    what,
                });
            }
        }
    }
}

impl<K: Ord + Clone> Drop for Turn<K> {
    fn drop(&mut self) {
        self.of.now.lock_ok().remove(&self.what);
        self.of.ended.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One thing is under way once; no more than so many at once; one no longer wanted
    /// stops waiting.
    #[test]
    fn a_turn_is_waited_for_and_given_back() {
        let all = Arc::new(UnderWay::<u32>::default());
        let one = all.begin(1).unwrap();
        assert!(all.begin(1).is_none());
        assert!(all.wait(1, usize::MAX, &|| true).is_none());
        // Another one: not past the most there may be.
        let asked = std::cell::Cell::new(0);
        let twice = || {
            asked.set(asked.get() + 1);
            asked.get() > 2
        };
        assert!(all.wait(2, 1, &twice).is_none());
        let two = all.wait(2, 2, &|| false).unwrap();
        // It comes once the one under way has ended.
        std::thread::scope(|s| {
            let next = s.spawn(|| all.wait(1, usize::MAX, &|| false).is_some());
            std::thread::sleep(Duration::from_millis(50));
            assert!(!next.is_finished());
            drop(one);
            assert!(next.join().unwrap());
        });
        drop(two);
        assert!(all.now.lock_ok().is_empty());
    }
}
