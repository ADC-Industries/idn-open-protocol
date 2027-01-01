//! Work on pictures, done aside: on a thread of its own, so that the receiving thread, which
//! also hands the sound on, never waits for it. The first picture is the longest: what the
//! screen's GPU needs for it is set up then, and the window's first drawing uses the same GPU.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How many are given to the thread at a time: the one it works on, and the next.
const GIVEN: usize = 2;

/// Pictures (`P`) in line for the work on them, and those it is being done on. Pure: the time is
/// an argument.
///
/// Work that can't keep up makes no more pictures for having many in line: each only comes out
/// as much later as the line is long, and all that is shown and heard then waits for that. So
/// once they come out late only the newest waits, and no other is given ahead.
struct Line<P> {
    /// Those that wait for their turn, no more than `most`, and when they were put here.
    waiting: VecDeque<(Instant, P)>,
    most: usize,
    /// When those that are given were put here.
    given: VecDeque<Instant>,
    /// One that comes out no later than this after it was put here is not late.
    keep: Duration,
    /// The last one came out late.
    late: bool,
    left_out: u64,
}

impl<P> Line<P> {
    fn new(most: usize, keep: Duration) -> Self {
        Line {
            waiting: VecDeque::new(),
            most: most.max(1),
            given: VecDeque::new(),
            keep,
            late: false,
            left_out: 0,
        }
    }

    /// A picture came at `now`. ([`Line::next`] is to be asked after it, and then
    /// [`Line::shorten`].)
    fn put(&mut self, picture: P, now: Instant) {
        self.waiting.push_back((now, picture));
    }

    /// The oldest of those that are given came out at `now`.
    fn done(&mut self, now: Instant) {
        if let Some(put) = self.given.pop_front() {
            self.late = now.saturating_duration_since(put) > self.keep;
        }
    }

    /// The next one to be given at `now`, if there is one and its turn has come.
    fn next(&mut self, now: Instant) -> Option<P> {
        let lies = |put: &Instant| now.saturating_duration_since(*put) > self.keep;
        let late = self.late || self.given.front().is_some_and(lies);
        if late {
            self.leave(1);
        }
        let most = if late { 1 } else { GIVEN };
        if self.given.len() >= most {
            return None;
        }
        let (put, picture) = self.waiting.pop_front()?;
        self.given.push_back(put);
        Some(picture)
    }

    /// No more wait than may.
    fn shorten(&mut self) {
        self.leave(self.most);
    }

    /// Leaves out the oldest, so that no more than `most` wait.
    fn leave(&mut self, most: usize) {
        while self.waiting.len() > most {
            self.waiting.pop_front();
            self.left_out += 1;
        }
    }
}

/// Pictures (`P`) that are made ready to draw (`R`), in the order they came.
pub(super) struct Aside<P, R> {
    /// `None`: the thread is to end.
    give: Option<Sender<P>>,
    done: Receiver<R>,
    thread: Option<JoinHandle<()>>,
    line: Line<P>,
}

impl<P: Send + 'static, R: Send + 'static> Aside<P, R> {
    /// `make` makes, on the thread, what does the work there; `woken` is called after each
    /// picture. No more than `most` wait: with one more the oldest is left out. Once one comes
    /// back later than `keep` after it came, only the newest waits, until one is in time again.
    pub(super) fn new<W: FnMut(P) -> R + 'static>(
        most: usize,
        keep: Duration,
        make: impl FnOnce() -> W + Send + 'static,
        woken: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let (give, given) = channel::<P>();
        let (tell, done) = channel();
        let thread = std::thread::Builder::new()
            .name("idn-display-pics".into())
            .spawn(move || {
                let mut work = make();
                for picture in given {
                    if tell.send(work(picture)).is_err() {
                        return;
                    }
                    woken();
                }
            })?;
        Ok(Aside {
            give: Some(give),
            done,
            thread: Some(thread),
            line: Line::new(most, keep),
        })
    }

    /// A picture that came at `now`. Never waits.
    pub(super) fn put(&mut self, picture: P, now: Instant) {
        self.line.put(picture, now);
        self.next(now);
        self.line.shorten();
    }

    /// The next one that is ready at `now`, if there is one. Never waits.
    pub(super) fn ready(&mut self, now: Instant) -> Option<R> {
        let ready = self.done.try_recv().ok()?;
        self.line.done(now);
        self.next(now);
        Some(ready)
    }

    /// How many were left out, because the ones before took too long.
    pub(super) fn left_out(&self) -> u64 {
        self.line.left_out
    }

    fn next(&mut self, now: Instant) {
        while let Some(give) = &self.give
            && let Some(picture) = self.line.next(now)
        {
            if give.send(picture).is_err() {
                // (The thread is gone: nothing comes back.)
                return;
            }
        }
    }
}

impl<P, R> Drop for Aside<P, R> {
    /// The thread ends with the picture it works on.
    fn drop(&mut self) {
        self.line.waiting.clear();
        self.give = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::together::{Settings, Together};
    use idn_sound::time::Ns;

    const LONG: Duration = Duration::from_secs(10);

    /// While the first picture takes its time nobody waits for it: those after it wait, the
    /// oldest are left out, and what is ready comes back in order, each with a call.
    #[test]
    fn a_first_picture_that_takes_long_holds_nobody_up() {
        let (go, wait) = channel::<()>();
        let (woken, calls) = channel::<()>();
        let make = move || {
            move |k: u32| {
                let _ = wait.recv_timeout(LONG);
                k
            }
        };
        let now = Instant::now();
        let mut aside = Aside::new(3, LONG, make, move || {
            let _ = woken.send(());
        })
        .expect("a thread");
        // (Two are given, three wait.)
        for k in 0..8 {
            aside.put(k, now);
        }
        assert_eq!(aside.ready(now), None, "not waited for");
        assert_eq!(aside.left_out(), 3);
        let mut got = Vec::new();
        for _ in 0..5 {
            go.send(()).expect("it works");
            calls.recv_timeout(LONG).expect("a call");
            got.extend(aside.ready(now));
        }
        assert_eq!(got, [0, 1, 5, 6, 7]);
        assert_eq!(aside.ready(now), None);
        // The end doesn't wait for a picture that nobody gave.
        drop(go);
        drop(aside);
    }

    /// One that comes out late: from then on only the newest waits, and it goes alone. Once one
    /// is in time again they wait in line as before.
    #[test]
    fn after_a_late_one_only_the_newest_waits() {
        let from = Instant::now();
        let at = |ms: u64| from + Duration::from_millis(ms);
        let mut line = Line::new(8, Duration::from_millis(50));
        let put = |line: &mut Line<u32>, k: u32, ms: u64| {
            line.put(k, at(ms));
            line.next(at(ms))
        };
        assert_eq!(put(&mut line, 0, 0), Some(0));
        assert_eq!(put(&mut line, 1, 33), Some(1), "the next one ahead");
        for (k, ms) in [(2, 66), (3, 100), (4, 133), (5, 166)] {
            assert_eq!(put(&mut line, k, ms), None);
        }
        assert_eq!((line.waiting.len(), line.left_out), (1, 3));
        line.done(at(170));
        assert_eq!(line.next(at(170)), None, "one at a time");
        line.done(at(175));
        assert_eq!(line.next(at(175)), Some(5));
        line.done(at(180));
        assert_eq!(put(&mut line, 6, 200), Some(6));
        assert_eq!(put(&mut line, 7, 201), Some(7));
        assert_eq!(put(&mut line, 8, 202), None);
        assert_eq!(put(&mut line, 9, 203), None);
        assert_eq!((line.waiting.len(), line.left_out), (2, 3));
    }

    /// A display that starts on a busy machine, 30 pictures a second: from the third second to
    /// the 14th each takes 80 ms of work. As many are shown as there is time for, none much
    /// later than its own work takes; the delay asked for is no longer than that, and once
    /// nothing has been late for some seconds it is what it is without.
    #[test]
    fn a_start_on_a_busy_machine_asks_for_no_long_wait() {
        const MS: i64 = 1_000_000;
        let from = Instant::now();
        let at = |ns: i64| from + Duration::from_nanos(ns as u64);
        let mut line = Line::new(8, Duration::from_millis(50));
        let mut t: Together<()> = Together::new(Settings {
            learn: idn_sound::delay::LearnSettings::default().just_started(),
            ..Settings::default()
        });
        let work = |now: i64| match now / (1_000 * MS) {
            3..14 => 80 * MS,
            _ => 4 * MS,
        };
        // The picture that is worked on, and until when; the ones given after it.
        let mut works: Option<(i64, i64)> = None;
        let mut given: VecDeque<i64> = VecDeque::new();
        let (mut shown, mut most, mut asks) = (0, 0, Vec::new());
        let mut k = 0;
        while k < 28 * 30 {
            let comes = k * 1_000 * MS / 30;
            let now = works.map_or(comes, |(_, done)| done.min(comes));
            if now == comes {
                line.put(comes, at(now));
                k += 1;
            } else if let Some((came, _)) = works.take() {
                line.done(at(now));
                let busy = (3_000 * MS..14_000 * MS).contains(&now);
                shown += i64::from(busy);
                most = most.max(now - came);
                t.seen(Ns::from(came - 5 * MS), Ns::from(came), Ns::from(now));
                asks.push((now / MS, t.pictures_ns()));
            }
            while let Some(came) = line.next(at(now)) {
                given.push_back(came);
            }
            line.shorten();
            if works.is_none()
                && let Some(came) = given.pop_front()
            {
                works = Some((came, now + work(now)));
            }
        }
        assert!(shown >= 11_000 / 80 - 2, "{shown} shown");
        assert!(most < 150 * MS, "{most} ns after it came");
        let asked = |from: i64, to: i64| {
            let of = asks.iter().filter(|a| (from..to).contains(&a.0));
            of.map(|a| a.1).max().expect("pictures")
        };
        let (busy, after) = (asked(3_000, 15_000), asked(23_000, 28_000));
        assert!(busy < most + 20 * MS, "{busy} ns asked, {most} ns late");
        assert!(after < 30 * MS, "{after} ns asked after it");
    }
}
