//! What waits between two threads of a source or a receiver, in order: pictures by the
//! shared rule ([`idn_common::waiting`]: the oldest go, by their time), and everything else
//! (sound, metadata) up to a number.

use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_common::waiting::{Limit, Pictures, Waited};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub(crate) struct Line<T> {
    q: Mutex<Pictures<T>>,
    /// Something came, or was taken.
    changed: Condvar,
    /// Items of any kind at most.
    most: usize,
}

impl<T> Line<T> {
    /// `pictures` pictures and `most` items in all, at most.
    pub(crate) fn new(pictures: usize, most: usize) -> Line<T> {
        Line {
            q: Mutex::new(Pictures::new(Limit::of(pictures))),
            changed: Condvar::new(),
            most,
        }
    }

    /// A picture come at `now`; the oldest waiting ones go for it by the rule.
    pub(crate) fn picture(&self, now: Instant, p: T) {
        // (Those that go are freed after the lock is let go.)
        let _went = self.q.lock_ok().put(now, p);
        self.changed.notify_all();
    }

    /// Anything else; with too much of any kind waiting, the oldest goes.
    pub(crate) fn other(&self, x: T) {
        let _went = {
            let mut q = self.q.lock_ok();
            let went = (q.len() >= self.most).then(|| q.give_up());
            q.put_other(x);
            went
        };
        self.changed.notify_all();
    }

    /// Anything else, nothing dropped for it: waits for room, unless `stop` is set.
    pub(crate) fn other_in_turn(&self, x: T, stop: &AtomicBool) {
        let mut q = self.q.lock_ok();
        while q.len() >= self.most {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            // (Woken by a take; the time is only for a look at `stop`.)
            q = self
                .changed
                .wait_timeout_ok(q, Duration::from_millis(100))
                .0;
        }
        q.put_other(x);
        drop(q);
        self.changed.notify_all();
    }

    /// The oldest, waited for up to `most`.
    pub(crate) fn next(&self, most: Duration) -> Option<T> {
        let (mut q, _) = self
            .changed
            .wait_timeout_while_ok(self.q.lock_ok(), most, |q| q.is_empty());
        let x = q.take();
        drop(q);
        if x.is_some() {
            self.changed.notify_all();
        }
        x
    }

    pub(crate) fn waited(&self) -> Waited {
        self.q.lock_ok().waited(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(l: &Line<&'static str>) -> Vec<&'static str> {
        std::iter::from_fn(|| l.next(Duration::ZERO)).collect()
    }

    /// Behind, the newest picture is kept (it was the one dropped), the sound between
    /// them stays, and the picture that went is counted.
    #[test]
    fn behind_the_oldest_picture_goes_and_the_sound_stays() {
        let l = Line::new(2, 8);
        let t = Instant::now();
        l.picture(t, "picture 0");
        l.other("sound 0");
        l.picture(t, "picture 1");
        l.picture(t, "picture 2");
        assert_eq!((l.waited().waiting, l.waited().dropped), (2, 1));
        assert_eq!(all(&l), ["sound 0", "picture 1", "picture 2"]);
    }

    /// A receiver that takes nothing is held to a number of blocks of sound, the newest
    /// kept.
    #[test]
    fn everything_else_is_bounded_by_its_number() {
        let l = Line::new(2, 3);
        for x in ["a", "b", "c", "d"] {
            l.other(x);
        }
        assert_eq!(all(&l), ["b", "c", "d"]);
        assert_eq!(l.waited().dropped, 0, "no picture went");
    }

    /// A program that stopped its receiver doesn't leave the connection's thread waiting
    /// for room.
    #[test]
    fn waiting_for_room_ends_with_a_stop() {
        let l = Line::new(2, 1);
        l.other("a");
        l.other_in_turn("b", &AtomicBool::new(true));
        assert_eq!(all(&l), ["a"]);
    }
}
