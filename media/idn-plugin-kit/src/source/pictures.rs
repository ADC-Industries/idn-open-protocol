//! What the receiving thread hands the picture thread: pictures, the oldest given up when
//! the host is behind, and that a session ended.

use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_common::waiting::{self, Limit};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Pictures waiting for the picture thread, at most, beside the time they may wait: as many
/// as an input keeps for a program that is behind.
const MOST: usize = 8;

/// The pictures between the two threads (`T`: a picture).
pub(super) struct Pictures<T> {
    /// (It counts the pictures given up, the host being behind.)
    waiting: Mutex<waiting::Pictures<T>>,
    ready: Condvar,
    /// The session ended since this was last asked.
    lost: AtomicBool,
    /// One of the two threads has ended: the other ends too.
    ended: AtomicBool,
}

impl<T> Pictures<T> {
    pub(super) fn new() -> Self {
        Pictures {
            waiting: Mutex::new(waiting::Pictures::new(Limit::of(MOST))),
            ready: Condvar::new(),
            lost: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        }
    }

    /// `p`, come at `now`, for the picture thread; the oldest ones waiting come back when
    /// they waited too long or are too many (counted).
    pub(super) fn put(&self, now: Instant, p: T) -> Vec<T> {
        let old = self.waiting.lock_ok().put(now, p);
        self.ready.notify_one();
        old
    }

    /// The next picture, waited for up to `most`.
    pub(super) fn next(&self, most: Duration) -> Option<T> {
        let q = self.waiting.lock_ok();
        let (mut q, _) = self.ready.wait_timeout_while_ok(q, most, |q| q.is_empty());
        q.take()
    }

    pub(super) fn dropped(&self) -> u64 {
        self.waiting.lock_ok().waited(Instant::now()).dropped
    }

    pub(super) fn session_lost(&self) {
        self.lost.store(true, Ordering::Relaxed);
    }

    /// Whether a session ended since this was last asked.
    pub(super) fn take_lost(&self) -> bool {
        self.lost.swap(false, Ordering::Relaxed)
    }

    pub(super) fn ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    /// Held by each of the two threads: says that it ended, also by a panic.
    pub(super) fn until_end(&self) -> UntilEnd<'_> {
        UntilEnd(&self.ended)
    }
}

pub(super) struct UntilEnd<'a>(&'a AtomicBool);

impl Drop for UntilEnd<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host that is behind gets the newest pictures, in order; the older ones come back
    /// to the thread that receives, which never waits.
    #[test]
    fn a_host_behind_gets_the_newest_pictures() {
        let p = Pictures::new();
        let t = Instant::now();
        let back: Vec<usize> = (0..MOST + 3).flat_map(|i| p.put(t, i)).collect();
        assert_eq!(back, [0, 1, 2]);
        assert_eq!(p.dropped(), 3);
        for i in 3..MOST + 3 {
            assert_eq!(p.next(Duration::ZERO), Some(i));
        }
        assert_eq!(p.next(Duration::from_millis(1)), None);
        // One that waited longer than it may goes too, few as they are.
        assert!(p.put(t, 100).is_empty());
        assert_eq!(p.put(t + Duration::from_secs(10), 101), [100]);
        assert_eq!(p.next(Duration::ZERO), Some(101));
        assert_eq!(p.dropped(), 4);
    }

    /// Either thread's end is seen by the other; a session's end is told once.
    #[test]
    fn an_end_is_seen() {
        let p = Pictures::<u8>::new();
        p.session_lost();
        assert!(p.take_lost() && !p.take_lost());
        let held = p.until_end();
        assert!(!p.ended());
        drop(held);
        assert!(p.ended());
    }
}
