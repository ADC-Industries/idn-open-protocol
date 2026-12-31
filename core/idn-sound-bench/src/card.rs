//! Simulated sound cards: callbacks that come unevenly, on a clock of their own.
//!
//! [`Card::start`] calls the user's code the way a card's driver does: once a block, at
//! uneven moments, on a crystal that is a few parts in a million off.
//!
//! # The model
//!
//! - **Frames.** The card counts frames on its own crystal from the moment it starts.
//!   Frame `n` is at the converters at [`CardTime::frame_time`]`(n)`.
//! - **Blocks.** Callback `k` (from 0) covers the frames from `k × block` up to, not
//!   including, `(k + 1) × block`. It is *due* when the last of them is complete, which is
//!   the time of frame `(k + 1) × block`.
//! - **Lateness.** A callback runs at its due time or later, as [`Wake`] says. It never
//!   runs early and never before the callback in front of it. A callback that became due
//!   while an earlier one was held up runs right after that one, a tiny gap behind it.
//! - **Input.** The callback gets the frames of its own block. Each was sound at the jack
//!   [`CardConfig::input_latency_frames`] before it was at the converters.
//! - **Output.** What the callback writes is played in the period right after its block,
//!   plus [`CardConfig::output_latency_frames`]. So output frame `i` of callback `k` is
//!   heard at the time of frame `(k + 1) × block + i + output latency`.
//! - **Underruns.** A callback that runs after its first output frame should have been
//!   heard is too late: the card has played silence there. It is marked
//!   [`Callback::missed`] and counted as one underrun. The whole block counts as missed,
//!   also when only its first frames were late. The next block is played at its own time
//!   as always: an underrun does not move what comes after it.
//!
//! The output latency is thus all the slack a callback has. With the default of 0 a
//! callback that is late at all is an underrun. A card that plays from two buffers in
//! turn has one block of slack: set its output latency to one block.

use crate::rng::Rng;
use crate::sim::{MS, MachineClock, Ns, SECOND, Sim, US};
use std::cell::Cell;
use std::rc::Rc;

/// How late the callbacks of a card run.
///
/// Each callback is late by an ordinary, random length. Now and then the thread is held
/// up for much longer: a stall.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Wake {
    /// The mean of the ordinary lateness, before the cap (exponential).
    pub mean_ns: Ns,
    /// The most the ordinary lateness can be.
    pub max_ns: Ns,
    /// The chance per callback of a stall.
    pub stall_chance: f64,
    /// The shortest stall.
    pub stall_min_ns: Ns,
    /// The longest stall.
    pub stall_max_ns: Ns,
    /// The time between two callbacks that run back to back after a hold-up. It should be
    /// well below one period, or the card never catches up.
    pub catch_up_ns: Ns,
}

impl Wake {
    /// Every callback runs exactly when it is due.
    pub const EVEN: Self = Self {
        mean_ns: 0,
        max_ns: 0,
        stall_chance: 0.0,
        stall_min_ns: 0,
        stall_max_ns: 0,
        catch_up_ns: 20 * US,
    };

    /// A machine with little else to do: small lateness, no stalls. An invented test
    /// shape, not a measurement.
    pub fn quiet() -> Self {
        Self {
            mean_ns: 30 * US,
            max_ns: 300 * US,
            ..Self::EVEN
        }
    }

    /// A machine at work: more lateness and a rare short stall. An invented test shape,
    /// not a measurement.
    pub fn busy() -> Self {
        Self {
            mean_ns: 150 * US,
            max_ns: 2 * MS,
            stall_chance: 0.000_5,
            stall_min_ns: MS,
            stall_max_ns: 4 * MS,
            ..Self::EVEN
        }
    }

    /// A machine that holds its sound thread up often and for long. An invented test
    /// shape, not a measurement.
    pub fn stalling() -> Self {
        Self {
            mean_ns: 100 * US,
            max_ns: MS,
            stall_chance: 0.002,
            stall_min_ns: 5 * MS,
            stall_max_ns: 40 * MS,
            ..Self::EVEN
        }
    }

    /// The ordinary lateness and the stall of one callback. Always takes the same count
    /// of random numbers, so one setting does not change what the others draw.
    fn draw(&self, rng: &mut Rng) -> (Ns, Ns) {
        let late = rng.wait(self.mean_ns as f64).min(self.max_ns as f64) as Ns;
        let stalls = rng.chance(self.stall_chance);
        let stall = rng.range(self.stall_min_ns as f64, self.stall_max_ns as f64) as Ns;
        (late, if stalls { stall } else { 0 })
    }
}

/// What a simulated card is like.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardConfig {
    /// Frames a second, as the card counts them on its own crystal.
    pub rate: u32,
    /// Frames in one callback.
    pub block: usize,
    /// The card's crystal. Only its `ppm` counts: the card counts from its start.
    pub crystal: MachineClock,
    /// The steady clock of the machine the card is in, for [`Callback::card_ns`].
    pub machine: MachineClock,
    /// How late the callbacks run.
    pub wake: Wake,
    /// Frames from the jack to the converters' count, on the way in.
    pub input_latency_frames: usize,
    /// Frames the hardware adds on the way out.
    pub output_latency_frames: usize,
    /// The seed of the card's lateness.
    pub seed: u64,
}

impl CardConfig {
    /// A card with exact clocks, even callbacks and no latency of its own.
    pub fn new(rate: u32, block: usize) -> Self {
        Self {
            rate,
            block,
            crystal: MachineClock::TRUE,
            machine: MachineClock::TRUE,
            wake: Wake::EVEN,
            input_latency_frames: 0,
            output_latency_frames: 0,
            seed: 0,
        }
    }

    /// The same card with a crystal that runs `ppm` parts in a million fast.
    pub fn with_ppm(mut self, ppm: f64) -> Self {
        self.crystal = MachineClock::new(0, ppm);
        self
    }

    /// The same card in a machine with the steady clock `machine`.
    pub fn with_machine(mut self, machine: MachineClock) -> Self {
        self.machine = machine;
        self
    }

    /// The same card with callbacks as late as `wake` says.
    pub fn with_wake(mut self, wake: Wake) -> Self {
        self.wake = wake;
        self
    }

    /// The same card with these latencies of its hardware, in frames.
    pub fn with_latency(mut self, input_frames: usize, output_frames: usize) -> Self {
        self.input_latency_frames = input_frames;
        self.output_latency_frames = output_frames;
        self
    }

    /// The same card with another seed.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }
}

/// When each frame of a card is at its converters, in true time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardTime {
    start: Ns,
    rate: f64,
    crystal: MachineClock,
}

impl CardTime {
    /// The timing of a card with this `rate` and `crystal`, started at the true time
    /// `start`.
    pub fn new(start: Ns, rate: u32, crystal: MachineClock) -> Self {
        Self {
            start,
            rate: f64::from(rate),
            crystal,
        }
    }

    /// The true time at which `frame` is at the converters.
    pub fn frame_time(&self, frame: u64) -> Ns {
        self.time_of(frame as f64)
    }

    /// Which frame is at the converters at the true time `t`, with its fraction. Negative
    /// before the card's start.
    pub fn frame_at(&self, t: Ns) -> f64 {
        let since = if t >= self.start {
            (t - self.start) as f64
        } else {
            -((self.start - t) as f64)
        };
        since * (1.0 + self.crystal.ppm * 1e-6) * self.rate / SECOND as f64
    }

    // Takes frames before the card's start too. Before the run's start is 0.
    fn time_of(&self, frame: f64) -> Ns {
        let local_ns = frame * SECOND as f64 / self.rate;
        let since = self.crystal.true_length(local_ns).round() as i64;
        self.start.saturating_add_signed(since)
    }
}

/// One call of the card's driver: the same frames of input and output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Callback {
    /// Which callback this is, from 0.
    pub index: u64,
    /// The first frame of its block.
    pub first_frame: u64,
    /// How many frames the block has.
    pub frames: usize,
    /// The true time at which it should have run.
    pub due: Ns,
    /// The true time at which it runs: now.
    pub at: Ns,
    /// How late it runs.
    pub late_ns: Ns,
    /// True when it runs too late for its output to be heard.
    pub missed: bool,
    /// When each frame of the card is at the converters.
    pub time: CardTime,
    input_latency: f64,
    output_latency: f64,
    card_ns: i64,
}

impl Callback {
    /// The true time at which input frame `i` of this block was sound at the jack. Before
    /// the run's start is 0.
    pub fn captured_at(&self, i: usize) -> Ns {
        self.time
            .time_of((self.first_frame + i as u64) as f64 - self.input_latency)
    }

    /// The true time at which output frame `i` of this callback is heard, or would have
    /// been if the callback was not [`missed`](Self::missed).
    pub fn heard_at(&self, i: usize) -> Ns {
        let frame = self.first_frame + self.frames as u64 + i as u64;
        self.time.time_of(frame as f64 + self.output_latency)
    }

    /// The time now as the card's machine reads it from its own steady clock.
    pub fn card_ns(&self) -> i64 {
        self.card_ns
    }
}

/// What a card did so far. Inside a callback that callback is counted already.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CardStats {
    /// Callbacks run.
    pub callbacks: u64,
    /// Callbacks that ran too late for their output to be heard.
    pub underruns: u64,
    /// The latest a callback ran after it was due.
    pub worst_late_ns: Ns,
    /// How late the callbacks ran on average. 0 before the first.
    pub mean_late_ns: f64,
}

#[derive(Clone, Copy, Default)]
struct Totals {
    callbacks: u64,
    underruns: u64,
    worst_late: Ns,
    late: Ns,
}

struct Shared {
    config: CardConfig,
    time: CardTime,
    stopped: Cell<bool>,
    totals: Cell<Totals>,
}

/// A running simulated card. A cheap handle: clones are the same card, and the card runs
/// on when every handle is gone.
#[derive(Clone)]
pub struct Card(Rc<Shared>);

impl Card {
    /// Starts a card now. `on_block` is called once a block until [`Card::stop`].
    ///
    /// Panics when the rate or the block is 0.
    pub fn start(
        sim: &mut Sim,
        config: CardConfig,
        on_block: impl FnMut(&mut Sim, &Callback) + 'static,
    ) -> Card {
        assert!(config.rate > 0, "a card needs a rate");
        assert!(config.block > 0, "a card needs a block of at least 1 frame");
        let shared = Rc::new(Shared {
            config,
            time: CardTime::new(sim.now(), config.rate, config.crystal),
            stopped: Cell::new(false),
            totals: Cell::new(Totals::default()),
        });
        let driver = Box::new(Driver {
            shared: shared.clone(),
            on_block,
            rng: Rng::new(config.seed),
            index: 0,
            due: 0,
            last_run: sim.now(),
        });
        driver.schedule(sim);
        Card(shared)
    }

    /// Stops the card: no callback runs after this. Also works from inside a callback.
    pub fn stop(&self) {
        self.0.stopped.set(true);
    }

    /// What the card did so far.
    pub fn stats(&self) -> CardStats {
        let t = self.0.totals.get();
        CardStats {
            callbacks: t.callbacks,
            underruns: t.underruns,
            worst_late_ns: t.worst_late,
            mean_late_ns: t.late as f64 / t.callbacks.max(1) as f64,
        }
    }

    /// The true time at which `frame` is at the converters.
    pub fn frame_time(&self, frame: u64) -> Ns {
        self.0.time.frame_time(frame)
    }

    /// Which frame is at the converters at the true time `t`, with its fraction. Negative
    /// before the card's start.
    pub fn frame_at(&self, t: Ns) -> f64 {
        self.0.time.frame_at(t)
    }

    /// The card's timing, to keep apart from the handle.
    pub fn time(&self) -> CardTime {
        self.0.time
    }

    /// What the card was started with.
    pub fn config(&self) -> CardConfig {
        self.0.config
    }
}

/// The part that calls the user's code. It moves from one event to the next, so only one
/// event of a card waits at a time.
struct Driver<F> {
    shared: Rc<Shared>,
    on_block: F,
    rng: Rng,
    /// The callback that runs next.
    index: u64,
    due: Ns,
    /// When the callback before it ran.
    last_run: Ns,
}

impl<F: FnMut(&mut Sim, &Callback) + 'static> Driver<F> {
    /// Queues the callback `index`.
    fn schedule(mut self: Box<Self>, sim: &mut Sim) {
        let config = &self.shared.config;
        let end = (self.index + 1) * config.block as u64;
        let (late, stall) = config.wake.draw(&mut self.rng);
        self.due = self.shared.time.frame_time(end);
        // A callback that became due while the thread was held up finds it awake: it runs
        // right behind the one before it, with no ordinary lateness of its own.
        let at = if self.index > 0 && self.due <= self.last_run {
            self.last_run.saturating_add(config.wake.catch_up_ns)
        } else {
            self.due.saturating_add(late)
        };
        sim.at(at.saturating_add(stall), move |s| self.run(s));
    }

    /// Runs the callback `index`, then queues the next.
    fn run(mut self: Box<Self>, sim: &mut Sim) {
        if self.shared.stopped.get() {
            return;
        }
        let config = &self.shared.config;
        let at = sim.now();
        let late_ns = at.saturating_sub(self.due);
        let mut callback = Callback {
            index: self.index,
            first_frame: self.index * config.block as u64,
            frames: config.block,
            due: self.due,
            at,
            late_ns,
            missed: false,
            time: self.shared.time,
            input_latency: config.input_latency_frames as f64,
            output_latency: config.output_latency_frames as f64,
            card_ns: config.machine.read(at),
        };
        callback.missed = at > callback.heard_at(0);

        let mut totals = self.shared.totals.get();
        totals.callbacks += 1;
        totals.underruns += u64::from(callback.missed);
        totals.worst_late = totals.worst_late.max(late_ns);
        totals.late = totals.late.saturating_add(late_ns);
        self.shared.totals.set(totals);

        (self.on_block)(sim, &callback);

        if !self.shared.stopped.get() {
            self.index += 1;
            self.last_run = at;
            self.schedule(sim);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Runs a card for `length` and gives every callback and the stats.
    fn record(config: CardConfig, length: Ns) -> (Vec<Callback>, CardStats) {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut sim = Sim::new();
        let s2 = seen.clone();
        let card = Card::start(&mut sim, config, move |s, c| {
            assert_eq!(s.now(), c.at);
            s2.borrow_mut().push(*c);
        });
        sim.run_until(length);
        (seen.take(), card.stats())
    }

    #[test]
    fn an_even_card_calls_exactly_when_due() {
        let mut sim = Sim::new();
        sim.run_until(5 * MS);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let s2 = seen.clone();
        let card = Card::start(&mut sim, CardConfig::new(48_000, 480), move |s, c| {
            s2.borrow_mut().push((s.now(), c.due, c.first_frame));
        });
        sim.run_for(SECOND);
        let seen = seen.borrow();
        assert_eq!(seen.len(), 100);
        for (k, &(at, due, first)) in seen.iter().enumerate() {
            let k = k as u64;
            assert_eq!((at, due, first), ((k + 1) * 10 * MS + 5 * MS, at, k * 480));
        }
        let stats = card.stats();
        assert_eq!((stats.callbacks, stats.underruns), (100, 0));
        assert_eq!((stats.worst_late_ns, stats.mean_late_ns), (0, 0.0));
    }

    #[test]
    fn a_fast_card_makes_more_frames_by_its_parts_in_a_million() {
        let mut sim = Sim::new();
        let config = CardConfig::new(48_000, 480).with_ppm(100.0);
        let card = Card::start(&mut sim, config, |_, _| {});
        let end = 600 * SECOND;
        sim.run_until(end);
        // 28 800 000 frames, and 100 parts in a million of them more.
        assert!((card.frame_at(end) - 28_802_880.0).abs() < 0.001);
        assert_eq!(card.stats().callbacks, 28_802_880 / 480);
        assert_eq!(card.frame_time(28_802_880), end);
    }

    #[test]
    fn the_frame_at_a_time_is_the_inverse_of_the_time_of_a_frame() {
        let time = CardTime::new(7 * MS, 44_100, MachineClock::new(0, -35.0));
        for frame in [0, 1, 63, 44_100, 100_000_007] {
            // A time is whole nanoseconds, so the frame is off by less than that.
            let back = time.frame_at(time.frame_time(frame));
            assert!((back - frame as f64).abs() < 1e-4, "{frame} {back}");
        }
        assert!(time.frame_at(0) < 0.0);
    }

    #[test]
    fn lateness_never_reorders_and_never_runs_early() {
        for wake in [Wake::quiet(), Wake::busy(), Wake::stalling()] {
            let config = CardConfig::new(48_000, 64).with_wake(wake).with_seed(3);
            let (seen, stats) = record(config, 60 * SECOND);
            assert!(seen.len() > 44_000);
            assert!(stats.worst_late_ns > 0 && stats.mean_late_ns > 0.0);
            for (k, c) in seen.iter().enumerate() {
                assert_eq!(c.index, k as u64);
                assert!(c.at >= c.due);
                assert_eq!(c.late_ns, c.at - c.due);
            }
            assert!(seen.windows(2).all(|w| w[0].at <= w[1].at));
        }
    }

    #[test]
    fn a_stall_brings_a_burst_and_underruns() {
        let wake = Wake {
            stall_chance: 0.005,
            stall_min_ns: 10 * MS,
            stall_max_ns: 20 * MS,
            ..Wake::EVEN
        };
        let config = CardConfig::new(48_000, 64)
            .with_wake(wake)
            .with_latency(0, 64)
            .with_seed(1);
        let (seen, stats) = record(config, 20 * SECOND);
        let mut behind = 0;
        for w in seen.windows(2) {
            let gap = w[1].at - w[0].at;
            if w[1].due <= w[0].at {
                behind += 1;
                // Right behind the one before, unless it was held up itself.
                assert!(gap == 20 * US || gap >= 10 * MS, "{gap}");
            }
        }
        // A stall of 10 ms holds back at least 6 more blocks of 1.33 ms.
        let stalls = seen.iter().filter(|c| c.late_ns >= 10 * MS).count();
        assert!(stalls > 10 && behind > 6 * 10, "{stalls} {behind}");
        let missed = seen.iter().filter(|c| c.missed).count() as u64;
        assert_eq!(stats.underruns, missed);
        assert!(missed > 10 && missed < stats.callbacks / 2, "{missed}");
        assert!(stats.worst_late_ns >= 10 * MS);
    }

    #[test]
    fn a_seed_repeats_exactly_and_another_differs() {
        let config = CardConfig::new(48_000, 128).with_wake(Wake::busy());
        let a = record(config.with_seed(5), 10 * SECOND);
        let b = record(config.with_seed(5), 10 * SECOND);
        let c = record(config.with_seed(6), 10 * SECOND);
        assert!(a == b);
        assert!(a != c);
    }

    #[test]
    fn a_stopped_card_calls_no_more() {
        let mut sim = Sim::new();
        let card = Card::start(&mut sim, CardConfig::new(48_000, 48), |_, _| {});
        sim.run_until(10 * MS);
        card.stop();
        sim.run_until(20 * MS);
        assert_eq!(card.stats().callbacks, 10);
        assert_eq!(sim.waiting(), 0);

        // From inside its own callback.
        let handle: Rc<RefCell<Option<Card>>> = Rc::default();
        let h2 = handle.clone();
        let card = Card::start(&mut sim, CardConfig::new(48_000, 48), move |_, c| {
            if c.index == 4
                && let Some(card) = h2.borrow().as_ref()
            {
                card.stop();
            }
        });
        *handle.borrow_mut() = Some(card.clone());
        sim.run_for(20 * MS);
        assert_eq!(card.stats().callbacks, 5);
        assert_eq!(sim.waiting(), 0);
    }

    #[test]
    fn a_callback_knows_when_its_sound_was_captured_and_is_heard() {
        let config = CardConfig::new(48_000, 48)
            .with_latency(24, 96)
            .with_machine(MachineClock::new(1_000, 0.0));
        let (seen, _) = record(config, 10 * MS);
        let c = seen[2];
        assert_eq!((c.first_frame, c.frames, c.due), (96, 48, 3 * MS));
        // Frame 96 less 24, and frame 96 + 48 + 96, at 48 frames a millisecond.
        assert_eq!(c.captured_at(0), 1_500 * US);
        assert_eq!(c.captured_at(24), 2 * MS);
        assert_eq!(c.heard_at(0), 5 * MS);
        assert_eq!(c.heard_at(24), 5_500 * US);
        assert_eq!(c.card_ns(), 3 * MS as i64 + 1_000);
        assert!(!c.missed);
        // Sound from before the run is put at its start.
        assert_eq!(seen[0].captured_at(0), 0);
    }

    #[test]
    fn output_is_missed_only_when_the_slack_is_used_up() {
        // Every callback is half a period late.
        let wake = Wake {
            stall_chance: 1.0,
            stall_min_ns: 500 * US,
            stall_max_ns: 500 * US,
            ..Wake::EVEN
        };
        let config = CardConfig::new(48_000, 48).with_wake(wake);
        let (seen, stats) = record(config, 20 * MS);
        assert!(!seen.is_empty() && seen.iter().all(|c| c.missed));
        assert_eq!(stats.underruns, stats.callbacks);
        let (seen, stats) = record(config.with_latency(0, 48), 20 * MS);
        assert!(!seen.is_empty() && seen.iter().all(|c| !c.missed));
        assert_eq!(stats.underruns, 0);
    }

    #[test]
    fn two_cards_drift_apart_over_an_hour() {
        let mut sim = Sim::new();
        let config = CardConfig::new(48_000, 64);
        let fast = Card::start(&mut sim, config.with_ppm(20.0), |_, _| {});
        let slow = Card::start(&mut sim, config.with_ppm(-30.0), |_, _| {});
        let end = 3600 * SECOND;
        sim.run_until(end);
        // 50 parts in a million of 172 800 000 frames.
        let apart = fast.frame_at(end) - slow.frame_at(end);
        assert!((apart - 8_640.0).abs() < 0.001, "{apart}");
        let blocks = fast.stats().callbacks - slow.stats().callbacks;
        assert!((134..=136).contains(&blocks), "{blocks}");
    }
}
