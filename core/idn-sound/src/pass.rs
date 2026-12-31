//! Things handed one by one from one thread to another, neither waiting for the other.
//!
//! A row of places, filled in order by the one thread that gives and emptied in order by
//! the one that takes. A full row refuses, an empty one has nothing: what to do then is
//! the caller's (a sound thread goes on and counts it). Nobody is woken: the side that is
//! not a sound thread looks again after a moment.
//!
//! Each place has a lock, but only ever tried, and never held by both sides at once: the
//! giver touches only places the taker is done with, and the other way round. The room is
//! made at the start; giving and taking make and free nothing.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};

/// See the module's text.
pub struct Pass<T> {
    places: Box<[Mutex<Option<T>>]>,
    /// How many were ever given and taken: the place of the next one, by the row's length.
    given: AtomicUsize,
    taken: AtomicUsize,
    closed: AtomicBool,
}

fn try_lock<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl<T> Pass<T> {
    /// Room for `room` things (one at least).
    pub fn new(room: usize) -> Self {
        Self {
            places: (0..room.max(1)).map(|_| Mutex::new(None)).collect(),
            given: AtomicUsize::new(0),
            taken: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }
    }

    /// Hands `thing` on. It comes back when there is no room, or after [`Pass::close`].
    /// (One thread gives. A second at the same moment is refused, and nothing is lost.)
    pub fn give(&self, thing: T) -> Result<(), T> {
        if self.closed.load(Ordering::Acquire) {
            return Err(thing);
        }
        let n = self.given.load(Ordering::Acquire);
        if n.wrapping_sub(self.taken.load(Ordering::Acquire)) >= self.places.len() {
            return Err(thing);
        }
        let Some(mut place) = try_lock(&self.places[n % self.places.len()]) else {
            return Err(thing);
        };
        if place.is_some() || self.given.load(Ordering::Acquire) != n {
            return Err(thing);
        }
        *place = Some(thing);
        // (Told with the place still held: a second giver that comes to it then sees it.)
        self.given.store(n.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// The next thing, if one is there. (One thread takes, as one gives.)
    pub fn take(&self) -> Option<T> {
        let n = self.taken.load(Ordering::Acquire);
        if n == self.given.load(Ordering::Acquire) {
            return None;
        }
        // (Held for the last instant of its giving, at most: at the next look then.)
        let mut place = try_lock(&self.places[n % self.places.len()])?;
        if self.taken.load(Ordering::Acquire) != n {
            return None;
        }
        let thing = place.take()?;
        self.taken.store(n.wrapping_add(1), Ordering::Release);
        Some(thing)
    }

    /// Whether nothing waits to be taken.
    pub fn is_empty(&self) -> bool {
        self.taken.load(Ordering::Acquire) == self.given.load(Ordering::Acquire)
    }

    /// Nothing more is taken in. What is there can still be taken.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Whether it is closed and all of it was taken: nothing comes any more.
    pub fn over(&self) -> bool {
        self.closed.load(Ordering::Acquire) && self.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In order, all of them, round the row many times; a full row gives back what it was
    /// handed, an empty one has nothing.
    #[test]
    fn what_is_given_is_taken_in_order() {
        let p = Pass::new(3);
        assert_eq!(p.take(), None);
        let (mut given, mut taken) = (0u32, 0u32);
        for round in 0..50 {
            while p.give(given).is_ok() {
                given += 1;
            }
            assert_eq!(given - taken, 3, "round {round}: full");
            for _ in 0..=round % 3 {
                assert_eq!(p.take(), Some(taken));
                taken += 1;
            }
        }
    }

    /// Closed, it takes nothing in, and is over once what it had is taken.
    #[test]
    fn a_closed_one_is_emptied_first() {
        let p = Pass::new(2);
        p.give(1).unwrap();
        assert!(!p.over());
        p.close();
        assert_eq!(p.give(2), Err(2));
        assert!(!p.over(), "one waits");
        assert_eq!(p.take(), Some(1));
        assert!(p.over());
    }

    /// A place held by a thread that was stopped in the middle: the other side goes on at
    /// once, and nothing is lost.
    #[test]
    fn neither_side_waits_for_the_other() {
        let p = Pass::new(1);
        {
            let _held = p.places[0].lock().unwrap();
            assert_eq!(p.give(7), Err(7));
        }
        p.give(7).unwrap();
        {
            let _held = p.places[0].lock().unwrap();
            assert_eq!(p.take(), None);
        }
        assert_eq!(p.take(), Some(7));
    }

    /// Two threads at once: every one arrives, once, in order.
    #[test]
    fn two_threads_lose_nothing() {
        const ALL: u32 = 20_000;
        let p = Pass::new(8);
        std::thread::scope(|s| {
            s.spawn(|| {
                for k in 0..ALL {
                    while p.give(k).is_err() {
                        std::thread::yield_now();
                    }
                }
                p.close();
            });
            let mut next = 0;
            while !p.over() {
                match p.take() {
                    Some(k) => {
                        assert_eq!(k, next);
                        next += 1;
                    }
                    None => std::thread::yield_now(),
                }
            }
            assert_eq!(next, ALL);
        });
    }
}
