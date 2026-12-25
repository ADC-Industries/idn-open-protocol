//! An answer that is made anew each time it is asked for, but never waited for longer than
//! a moment: what the health is given from, so a check of it is answered while the database
//! it reads is slow or gone.

use idn_common::sync::{CondvarOk as _, LockOk as _};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

struct Slot<T> {
    /// It is being made now.
    making: bool,
    /// How often it was asked to be made.
    asked: u64,
    /// The last one made, and which of those askings it was.
    last: Option<(u64, T)>,
}

/// The last answer made, shared with the thread that makes the next.
pub(super) struct Latest<T> {
    slot: Mutex<Slot<T>>,
    done: Condvar,
}

/// What [`Latest::get`] gives.
#[derive(Debug, PartialEq)]
pub(super) enum Answer<T> {
    /// Made just now.
    Now(T),
    /// Not made in time: the last one before, if there is one.
    Before(Option<T>),
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Latest {
            slot: Mutex::new(Slot {
                making: false,
                asked: 0,
                last: None,
            }),
            done: Condvar::new(),
        }
    }
}

/// Ends a making however it ended (a panic too).
struct Making<T>(Arc<Latest<T>>);

impl<T> Drop for Making<T> {
    fn drop(&mut self) {
        self.0.slot.lock_ok().making = false;
        self.0.done.notify_all();
    }
}

impl<T: Clone + Send + 'static> Latest<T> {
    /// The answer `make` gives, made on a thread of its own, or the last one before when it
    /// isn't there within `wait`. One is made at a time: asked again meanwhile, that one is
    /// waited for (and `make` not called).
    pub(super) fn get(
        self: &Arc<Self>,
        wait: Duration,
        make: impl FnOnce() -> T + Send + 'static,
    ) -> Answer<T> {
        let mut g = self.slot.lock_ok();
        if !g.making {
            g.making = true;
            g.asked += 1;
            let (made, asked) = (Making(self.clone()), g.asked);
            drop(g);
            // (No thread to be had: `made` is dropped with the closure, and the last answer
            // is given.)
            let _ = std::thread::Builder::new()
                .name("idn-sm-health".into())
                .spawn(move || {
                    // (All of it moved in: it ends the making as it is dropped.)
                    let made = made;
                    let v = make();
                    made.0.slot.lock_ok().last = Some((asked, v));
                });
            g = self.slot.lock_ok();
        }
        let asked = g.asked;
        let (g, _) = self
            .done
            .wait_timeout_while_ok(g, wait, |s| s.making && s.asked == asked);
        match &g.last {
            Some((n, v)) if *n >= asked => Answer::Now(v.clone()),
            last => Answer::Before(last.as_ref().map(|(_, v)| v.clone())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const LONG: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(50);

    /// Made anew each time; one that takes long isn't waited for, nor started twice, and
    /// what it gives is there once it ends.
    #[test]
    fn an_answer_that_takes_long_gives_the_last_one() {
        let l = Arc::new(Latest::default());
        assert_eq!(l.get(LONG, || 1), Answer::Now(1));
        assert_eq!(l.get(LONG, || 2), Answer::Now(2));
        let (go, held) = mpsc::channel::<()>();
        let slow = move || {
            let _ = held.recv();
            3
        };
        assert_eq!(l.get(SHORT, slow), Answer::Before(Some(2)));
        let again = l.get(SHORT, || panic!("one at a time"));
        assert_eq!(again, Answer::Before(Some(2)));
        drop(go);
        // (The slow one's, or this one's.)
        assert!(matches!(l.get(LONG, || 3), Answer::Now(3)));
        assert_eq!(l.get(LONG, || 4), Answer::Now(4));
    }

    /// One whose making fails holds nothing up after it.
    #[test]
    fn a_making_that_fails_is_over() {
        let l = Arc::new(Latest::<u8>::default());
        assert_eq!(l.get(LONG, || panic!("on purpose")), Answer::Before(None));
        assert_eq!(l.get(LONG, || 5), Answer::Now(5));
    }
}
