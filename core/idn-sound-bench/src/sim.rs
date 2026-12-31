//! Pretend time: one queue of events, run in order on one thread.
//!
//! A run has one true time, [`Ns`], counted in nanoseconds from the run's start. It
//! stands for the site's time. Each simulated machine reads it through a clock of its
//! own that may be off and may run fast or slow ([`MachineClock`]).
//!
//! Nothing sleeps. [`Sim::at`] and [`Sim::after`] put work in the queue; [`Sim::run_until`]
//! takes it out in order of time, and work due at the same instant runs in the order it
//! was put in. So a run repeats exactly.
//!
//! Work is a closure that gets the [`Sim`], so it may queue more work, itself again
//! included. What several pieces of work share is held in an `Rc<RefCell<..>>`: there is
//! one thread only.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// True time of a run: nanoseconds since its start.
pub type Ns = u64;

/// Nanoseconds in a second.
pub const SECOND: Ns = 1_000_000_000;
/// Nanoseconds in a millisecond.
pub const MS: Ns = 1_000_000;
/// Nanoseconds in a microsecond.
pub const US: Ns = 1_000;

type Work = Box<dyn FnOnce(&mut Sim)>;

struct Event {
    at: Ns,
    seq: u64,
    work: Work,
}

impl PartialEq for Event {
    fn eq(&self, other: &Self) -> bool {
        self.at == other.at && self.seq == other.seq
    }
}
impl Eq for Event {}
impl PartialOrd for Event {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Event {
    // The heap gives its largest first: the earliest time, then the earliest put in.
    fn cmp(&self, other: &Self) -> Ordering {
        other.at.cmp(&self.at).then(other.seq.cmp(&self.seq))
    }
}

/// A run in pretend time.
#[derive(Default)]
pub struct Sim {
    now: Ns,
    seq: u64,
    queue: BinaryHeap<Event>,
    ran: u64,
}

impl Sim {
    /// A run at time 0 with nothing to do.
    pub fn new() -> Self {
        Self::default()
    }

    /// The true time now.
    pub fn now(&self) -> Ns {
        self.now
    }

    /// How many events have run.
    pub fn ran(&self) -> u64 {
        self.ran
    }

    /// How many events wait.
    pub fn waiting(&self) -> usize {
        self.queue.len()
    }

    /// Runs `work` at the time `at`. A time already past means now: time never goes
    /// back.
    pub fn at(&mut self, at: Ns, work: impl FnOnce(&mut Sim) + 'static) {
        let at = at.max(self.now);
        self.seq += 1;
        self.queue.push(Event {
            at,
            seq: self.seq,
            work: Box::new(work),
        });
    }

    /// Runs `work` in `delay` from now.
    pub fn after(&mut self, delay: Ns, work: impl FnOnce(&mut Sim) + 'static) {
        self.at(self.now.saturating_add(delay), work);
    }

    /// Runs the next event, if one waits. False when the queue is empty.
    pub fn step(&mut self) -> bool {
        let Some(event) = self.queue.pop() else {
            return false;
        };
        self.now = event.at;
        self.ran += 1;
        (event.work)(self);
        true
    }

    /// Runs every event due up to and including `end`, then sets the time to `end`.
    /// Events after `end` stay in the queue for a later call.
    pub fn run_until(&mut self, end: Ns) {
        while self.queue.peek().is_some_and(|e| e.at <= end) {
            self.step();
        }
        self.now = self.now.max(end);
    }

    /// Runs for `length` from now.
    pub fn run_for(&mut self, length: Ns) {
        self.run_until(self.now.saturating_add(length));
    }
}

/// One machine's steady clock, as seen against true time.
///
/// The machine reads `offset_ns + true time × (1 + ppm / 1 000 000)`. A sound card's own
/// clock is one of these too: its `ppm` is how far its crystal is off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MachineClock {
    /// What the clock reads at true time 0.
    pub offset_ns: i64,
    /// How fast it runs: parts in a million above (positive) or below true time.
    pub ppm: f64,
}

impl MachineClock {
    /// A clock that reads true time.
    pub const TRUE: Self = Self {
        offset_ns: 0,
        ppm: 0.0,
    };

    /// A clock that is `offset_ns` off at the start and `ppm` fast.
    pub fn new(offset_ns: i64, ppm: f64) -> Self {
        Self { offset_ns, ppm }
    }

    /// What this clock reads at the true time `t`.
    pub fn read(&self, t: Ns) -> i64 {
        self.offset_ns + scaled(t as f64, self.ppm)
    }

    /// The true time at which this clock reads `local`. Before the run's start is 0.
    pub fn true_at(&self, local: i64) -> Ns {
        let since = (local - self.offset_ns) as f64;
        (since / (1.0 + self.ppm * 1e-6)).round().max(0.0) as Ns
    }

    /// How long, in true time, this clock takes to count `local_ns`.
    pub fn true_length(&self, local_ns: f64) -> f64 {
        local_ns / (1.0 + self.ppm * 1e-6)
    }
}

// f64 holds whole nanoseconds exactly up to 2^53: 104 days. Runs are hours at most.
fn scaled(t: f64, ppm: f64) -> i64 {
    (t * (1.0 + ppm * 1e-6)).round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn events_run_in_order_of_time_then_of_asking() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut sim = Sim::new();
        for (at, name) in [(30, "c"), (10, "a1"), (20, "b"), (10, "a2")] {
            let seen = seen.clone();
            sim.at(at, move |s| seen.borrow_mut().push((s.now(), name)));
        }
        sim.run_until(100);
        assert_eq!(
            *seen.borrow(),
            [(10, "a1"), (10, "a2"), (20, "b"), (30, "c")]
        );
        assert_eq!((sim.now(), sim.ran(), sim.waiting()), (100, 4, 0));
    }

    #[test]
    fn work_may_queue_itself_again() {
        fn tick(sim: &mut Sim, count: Rc<RefCell<u32>>) {
            *count.borrow_mut() += 1;
            sim.after(MS, move |s| tick(s, count));
        }
        let count = Rc::new(RefCell::new(0));
        let mut sim = Sim::new();
        let c = count.clone();
        sim.at(0, move |s| tick(s, c));
        // An hour of one event a millisecond.
        sim.run_until(3600 * SECOND);
        assert_eq!(*count.borrow(), 3_600_001);
        assert_eq!(sim.waiting(), 1);
    }

    #[test]
    fn a_run_stops_at_its_end_and_goes_on_later() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut sim = Sim::new();
        for at in [5, 15] {
            let seen = seen.clone();
            sim.at(at, move |s| seen.borrow_mut().push(s.now()));
        }
        sim.run_until(10);
        assert_eq!((*seen.borrow()).clone(), [5]);
        assert_eq!(sim.now(), 10);
        // A time already past runs now, not in the past.
        let s2 = seen.clone();
        sim.at(3, move |s| s2.borrow_mut().push(s.now()));
        sim.run_for(10);
        assert_eq!(*seen.borrow(), [5, 10, 15]);
        assert_eq!(sim.now(), 20);
    }

    #[test]
    fn a_machine_clock_drifts_by_its_parts_in_a_million() {
        let c = MachineClock::new(1_000, 50.0);
        assert_eq!(c.read(0), 1_000);
        // 50 parts in a million of one second are 50 microseconds.
        assert_eq!(c.read(SECOND), 1_000 + SECOND as i64 + 50_000);
        assert_eq!(c.true_at(c.read(SECOND)), SECOND);
        assert_eq!(c.true_at(c.read(3600 * SECOND)), 3600 * SECOND);
        assert_eq!(c.true_at(0), 0);
        assert_eq!(MachineClock::TRUE.read(12_345), 12_345);
        let slow = MachineClock::new(0, -100.0);
        assert!(slow.true_length(1e9) > 1e9);
    }
}
