//! Work done behind the thread that asks for it, one piece after another in the order
//! given: a command that may wait on a disk, asked for by a thread that must go on
//! ([`Line`]). The thread that does it lives only while there is work.

use crate::sync::{CondvarOk as _, LockOk as _};
use std::collections::VecDeque;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex};

type Job = Box<dyn FnOnce() + Send>;

/// Why a [`Line`] didn't take a job: as many as it holds wait already, or the system gave
/// no thread. The job is not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

impl fmt::Display for Full {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("too much waits already")
    }
}

impl std::error::Error for Full {}

#[derive(Default)]
struct State {
    waiting: VecDeque<Job>,
    /// A thread does them: until it finds none left.
    running: bool,
}

/// Jobs done one after another, in the order given, on a thread of their own. Dropped, it
/// waits for nothing: what it was given is still done ([`Line::end`] otherwise).
pub struct Line {
    name: String,
    most: usize,
    state: Arc<(Mutex<State>, Condvar)>,
}

impl Line {
    /// With a thread named `name` while there is work; at most `most` jobs wait.
    pub fn new(name: &str, most: usize) -> Line {
        Line {
            name: name.to_owned(),
            most,
            state: Arc::default(),
        }
    }

    /// Whether a job given before is waiting or being done.
    pub fn busy(&self) -> bool {
        self.state.0.lock_ok().running
    }

    /// `job` done after those given before it; this returns at once.
    pub fn give(&self, job: impl FnOnce() + Send + 'static) -> Result<(), Full> {
        let mut s = self.state.0.lock_ok();
        if s.waiting.len() >= self.most {
            return Err(Full);
        }
        s.waiting.push_back(Box::new(job));
        if s.running {
            return Ok(());
        }
        let state = self.state.clone();
        let thread = std::thread::Builder::new().name(self.name.clone());
        // (Started with the lock held: it takes its first job once this lets go.)
        match thread.spawn(move || work(&state)) {
            Ok(_) => {
                s.running = true;
                Ok(())
            }
            Err(_) => {
                s.waiting.pop_back();
                Err(Full)
            }
        }
    }

    /// The jobs not begun are let go of, and the one being done is waited for.
    pub fn end(&self) {
        let (state, done) = &*self.state;
        let mut s = state.lock_ok();
        let left = std::mem::take(&mut s.waiting);
        while s.running {
            s = done.wait_ok(s);
        }
        drop(s);
        drop(left);
    }
}

/// The line's thread: until nothing waits.
fn work(state: &(Mutex<State>, Condvar)) {
    let (state, done) = state;
    loop {
        let job = {
            let mut s = state.lock_ok();
            let Some(job) = s.waiting.pop_front() else {
                s.running = false;
                done.notify_all();
                return;
            };
            job
        };
        // (One that panics is reported where it did; those after it are done all the same.)
        let _ = catch_unwind(AssertUnwindSafe(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    const LONG: Duration = Duration::from_secs(10);

    /// A line whose first job waits for the sender given back.
    fn held(most: usize) -> (Line, std::sync::mpsc::Sender<()>, Receiver<()>) {
        let line = Line::new("line-test", most);
        let (go, wait) = channel::<()>();
        let (began, first) = channel();
        line.give(move || {
            began.send(()).unwrap();
            let _ = wait.recv();
        })
        .unwrap();
        (line, go, first)
    }

    /// Giving a job waits for none before it; they are done in the order given, a panic
    /// among them or not, and after the last the line is idle and takes more.
    #[test]
    fn jobs_are_done_in_order_behind_the_one_that_asks() {
        let (line, go, first) = held(8);
        first.recv_timeout(LONG).unwrap();
        let (tx, rx) = channel();
        for n in 0..3 {
            let tx = tx.clone();
            line.give(move || {
                tx.send(n).unwrap();
                assert!(n != 1, "one that fails");
            })
            .unwrap();
        }
        assert!(line.busy() && rx.try_recv().is_err());
        go.send(()).unwrap();
        let done: Vec<i32> = (0..3).map(|_| rx.recv_timeout(LONG).unwrap()).collect();
        assert_eq!(done, [0, 1, 2]);
        line.end();
        assert!(!line.busy());
        line.give(move || tx.send(3).unwrap()).unwrap();
        assert_eq!(rx.recv_timeout(LONG), Ok(3));
    }

    /// Only so many wait; one too many is refused and not done. At the line's end those not
    /// begun aren't done either.
    #[test]
    fn a_full_line_refuses_and_an_ended_one_lets_go() {
        let (line, go, first) = held(1);
        first.recv_timeout(LONG).unwrap();
        let (tx, rx) = channel();
        let late = tx.clone();
        line.give(move || tx.send("waits").unwrap()).unwrap();
        assert_eq!(line.give(move || late.send("late").unwrap()), Err(Full));
        std::thread::scope(|s| {
            let ending = s.spawn(|| line.end());
            // (Let go of by `end`, before the first is over: their sender goes with them.)
            let let_go = || line.state.0.lock_ok().waiting.is_empty();
            crate::testing::wait_for("the waiting one let go", LONG, let_go);
            go.send(()).unwrap();
            ending.join().unwrap();
        });
        assert!(rx.recv_timeout(LONG).is_err(), "neither was done");
    }
}
