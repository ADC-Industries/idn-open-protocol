//! What the receiving thread hands the picture thread: pictures, the oldest given up when
//! the host is behind, and that a session ended.

use idn_common::sync::LockOk as _;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

/// Pictures waiting for the picture thread, at most: as many as an input keeps for a
/// program that is behind.
const MOST: usize = 8;

/// The pictures between the two threads (`T`: a picture).
pub(super) struct Pictures<T> {
    waiting: Mutex<VecDeque<T>>,
    ready: Condvar,
    /// Pictures given up, the host being behind.
    dropped: AtomicU64,
    /// The session ended since this was last asked.
    lost: AtomicBool,
    /// One of the two threads has ended: the other ends too.
    ended: AtomicBool,
}

impl<T> Pictures<T> {
    pub(super) fn new() -> Self {
        Pictures {
            waiting: Mutex::new(VecDeque::with_capacity(MOST)),
            ready: Condvar::new(),
            dropped: AtomicU64::new(0),
            lost: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        }
    }

    /// `p` for the picture thread; the oldest one waiting comes back when there are too
    /// many (counted).
    pub(super) fn put(&self, p: T) -> Option<T> {
        let old = {
            let mut q = self.waiting.lock_ok();
            let old = if q.len() >= MOST { q.pop_front() } else { None };
            q.push_back(p);
            old
        };
        self.ready.notify_one();
        if old.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        old
    }

    /// The next picture, waited for up to `most`.
    pub(super) fn next(&self, most: Duration) -> Option<T> {
        let q = self.waiting.lock_ok();
        let (mut q, _) = self
            .ready
            .wait_timeout_while(q, most, |q| q.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        q.pop_front()
    }

    pub(super) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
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
        let back: Vec<usize> = (0..MOST + 3).filter_map(|i| p.put(i)).collect();
        assert_eq!(back, [0, 1, 2]);
        assert_eq!(p.dropped(), 3);
        for i in 3..MOST + 3 {
            assert_eq!(p.next(Duration::ZERO), Some(i));
        }
        assert_eq!(p.next(Duration::from_millis(1)), None);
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
