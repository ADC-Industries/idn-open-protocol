//! Choosing a way to do a picture's work by measuring it on the real machine, the GPU
//! first (the rule: test on the machine and keep the best, GPU first). Each candidate
//! way (the GPU's, in the order given, then the CPU's) runs on the stream's own pictures
//! for a moment; the one kept is the GPU's that keeps up unless the CPU's keeps up for
//! clearly less CPU (by [`Choice::gpu_must_save`]). Chosen again when the picture format
//! changes, after the GPU falls behind, and every 10 minutes (the content decides: a
//! grainy camera costs the CPU far more than a slide). One candidate: fixed, nothing
//! tried.
//!
//! Used by the OBS plugin's SpeedHQ decode (GPU f64, f32, the CPU decoder) and the
//! network H.264/HEVC/AV1 decoders (the GPU's, software).

use std::fmt::Display;
use std::time::{Duration, Instant};

/// A way to do the work. [`Candidate::CPU`] is the one left when the GPU fails.
pub trait Candidate: Copy + Eq + Display {
    /// The CPU's way.
    const CPU: Self;

    /// Whether this way runs on the GPU (pictures from it count for any GPU trial).
    fn on_gpu(self) -> bool {
        self != Self::CPU
    }
}

/// One way's pictures in a trial.
#[derive(Debug, Clone, Copy)]
pub struct Measured {
    /// CPU per picture, ms.
    pub cpu_ms: f64,
    /// Hold-back (the picture's time through the work), median, ms.
    pub hold_ms: f64,
    /// It kept up with the stream.
    pub kept_up: bool,
}

struct Trial<M> {
    mode: M,
    started: Instant,
    /// Its pictures seen (the first few, still settling, not counted).
    seen: u32,
    cpu: Duration,
    holds: Vec<f32>,
    /// GPU pictures that took most of a frame period.
    slow: u32,
}

/// Pictures of a trial's own way passed before counting.
pub const SETTLE: u32 = 5;
/// Pictures a trial counts at least.
pub const COUNT: usize = 45;
/// A trial's shortest time.
pub const MIN_TRIAL: Duration = Duration::from_millis(1500);
/// A decision looked at again after this.
pub const AGAIN: Duration = Duration::from_secs(600);
/// GPU pictures in a row over 85% of the frame period that start a new choice.
pub const SLOW_RUN: u32 = 30;

/// The measured choice among a stream's candidate ways.
pub struct Choice<M: Candidate> {
    /// What may be tried, in order (one: fixed, nothing tried).
    candidates: Vec<M>,
    /// The same as given, while the GPU's are out after a failure.
    all: Vec<M>,
    /// Still to try this round.
    queue: Vec<M>,
    trial: Option<Trial<M>>,
    results: Vec<(M, Measured)>,
    /// In use now.
    pub mode: M,
    format: Option<([u8; 4], u32, u32)>,
    decided: Instant,
    /// GPU pictures in a row over 85% of the frame period, outside trials.
    slow_run: u32,
    /// A trial's shortest time ([`MIN_TRIAL`]; tests shorten it).
    pub min_trial: Duration,
    /// The share of the CPU's CPU the GPU must save to be kept: positive where the GPU
    /// costs delay (OBS's SpeedHQ read-back: 0.10), negative where the GPU is the way
    /// unless the CPU is clearly cheaper (network decoders).
    pub gpu_must_save: f64,
    /// A decision looked at again after this ([`AGAIN`]); `None`: only when the format
    /// changes or the GPU falls behind.
    pub again: Option<Duration>,
    /// The decision's log line starts with this (`SpeedHQ decoded by`).
    what: &'static str,
}

/// What the caller should do after a picture: switch to a way (a trial's, or the one
/// decided), and say something in the log (the decision).
#[derive(Debug, PartialEq)]
pub struct Step<M> {
    /// The way to use from now on, if it changes.
    pub switch: Option<M>,
    /// A line for the log (a decision).
    pub log: Option<String>,
}

impl<M> Default for Step<M> {
    fn default() -> Self {
        Step {
            switch: None,
            log: None,
        }
    }
}

impl<M: Candidate> Choice<M> {
    /// `candidates` in the order to try them (the GPU's first); the first is used until
    /// the first picture. `what` starts the decision's log line.
    pub fn new(candidates: Vec<M>, gpu_must_save: f64, what: &'static str) -> Choice<M> {
        let mode = candidates.first().copied().unwrap_or(M::CPU);
        Choice {
            all: candidates.clone(),
            candidates,
            queue: Vec::new(),
            trial: None,
            results: Vec::new(),
            mode,
            format: None,
            decided: Instant::now(),
            slow_run: 0,
            min_trial: MIN_TRIAL,
            gpu_must_save,
            again: Some(AGAIN),
            what,
        }
    }

    /// The way to use for pictures of `format`, known from before (this machine measured
    /// it once): in use from now on, nothing tried. A way that isn't among the candidates
    /// is no answer (the next picture starts a trial).
    pub fn known(&mut self, format: ([u8; 4], u32, u32), mode: M) -> Step<M> {
        if !self.candidates.contains(&mode) {
            return Step::default();
        }
        self.queue.clear();
        self.trial = None;
        self.format = Some(format);
        self.decided = Instant::now();
        self.slow_run = 0;
        let switch = (mode != self.mode).then_some(mode);
        self.mode = mode;
        Step { switch, log: None }
    }

    /// The GPU, out since [`gpu_failed`](Self::gpu_failed), is tried again: its ways are
    /// candidates again, and the next picture starts a trial. With one candidate there is
    /// none to start: that one is switched to now.
    pub fn gpu_back(&mut self) -> Step<M> {
        self.candidates.clone_from(&self.all);
        self.queue.clear();
        self.trial = None;
        self.format = None;
        let only = match self.candidates[..] {
            [m] if m != self.mode => m,
            _ => return Step::default(),
        };
        self.mode = only;
        Step {
            switch: Some(only),
            log: None,
        }
    }

    /// The GPU failed: only the CPU from now on (until [`gpu_back`](Self::gpu_back)).
    pub fn gpu_failed(&mut self) {
        self.candidates.retain(|m| !m.on_gpu());
        if self.candidates.is_empty() {
            self.candidates.push(M::CPU);
        }
        self.queue.clear();
        self.trial = None;
        self.mode = M::CPU;
    }

    /// The first of the GPU's ways among the candidates, if there is one now.
    pub fn first_on_gpu(&self) -> Option<M> {
        self.candidates.iter().copied().find(|m| m.on_gpu())
    }

    /// Whether a trial is running (pictures are being measured).
    pub fn trying(&self) -> bool {
        self.trial.is_some()
    }

    fn start_round(&mut self) -> Step<M> {
        self.results.clear();
        self.queue = self.candidates.clone();
        self.queue.reverse();
        self.next_trial()
    }

    fn next_trial(&mut self) -> Step<M> {
        // A later GPU way only when an earlier one didn't keep up (the CPU's share is
        // about the same: SpeedHQ's f32 after f64).
        if self.results.iter().any(|(m, r)| m.on_gpu() && r.kept_up) {
            self.queue.retain(|m| !m.on_gpu());
        }
        match self.queue.pop() {
            Some(m) => {
                self.trial = Some(Trial {
                    mode: m,
                    started: Instant::now(),
                    seen: 0,
                    cpu: Duration::ZERO,
                    holds: Vec::new(),
                    slow: 0,
                });
                let switch = (m != self.mode).then_some(m);
                self.mode = m;
                Step { switch, log: None }
            }
            None => self.decide(),
        }
    }

    fn decide(&mut self) -> Step<M> {
        self.trial = None;
        self.decided = Instant::now();
        let get = |m: M| self.results.iter().find(|(r, _)| *r == m).map(|(_, r)| *r);
        let gpu = self
            .candidates
            .iter()
            .copied()
            .filter(|m| m.on_gpu())
            .find_map(|m| get(m).filter(|r| r.kept_up).map(|r| (m, r)));
        let cpu = get(M::CPU);
        let (mode, why) = match (gpu, cpu) {
            (Some((m, g)), Some(c)) if c.kept_up => {
                if g.cpu_ms <= c.cpu_ms * (1.0 - self.gpu_must_save) {
                    let why = if g.cpu_ms <= c.cpu_ms {
                        "less CPU".to_owned()
                    } else {
                        "the GPU first, at about the same CPU".to_owned()
                    };
                    (m, why)
                } else if self.gpu_must_save > 0.0 {
                    (M::CPU, "the GPU saves too little for its delay".to_owned())
                } else {
                    (M::CPU, "the GPU costs clearly more CPU".to_owned())
                }
            }
            (Some((m, _)), _) => (m, format!("{} doesn't keep up", M::CPU)),
            // The GPU as set, though behind: its last way (the quickest: SpeedHQ's f32).
            (None, _) if !self.candidates.contains(&M::CPU) => {
                let m = self
                    .candidates
                    .iter()
                    .copied()
                    .rfind(|m| m.on_gpu())
                    .unwrap_or(self.mode);
                (m, "set to the GPU, though it falls behind".to_owned())
            }
            (None, _) => (M::CPU, "the GPU doesn't keep up".to_owned()),
        };
        let fmt = |m: M| match get(m) {
            Some(r) => format!(
                "{m}: {:.1} ms of CPU a picture, hold-back {:.1} ms{}",
                r.cpu_ms,
                r.hold_ms,
                if r.kept_up { "" } else { ", behind" }
            ),
            None => format!("{m}: not tried"),
        };
        let tried: Vec<String> = self.results.iter().map(|(m, _)| fmt(*m)).collect();
        let switch = (mode != self.mode).then_some(mode);
        self.mode = mode;
        Step {
            switch,
            log: Some(format!(
                "{} {mode} ({why}; {})",
                self.what,
                tried.join("; ")
            )),
        }
    }

    /// A picture done: its format (a fourcc, width, height), the way it was done in, its
    /// CPU, the GPU's time for it (where it went there), its hold-back and the frame
    /// period, seconds.
    pub fn picture(
        &mut self,
        format: ([u8; 4], u32, u32),
        done_by: M,
        cpu: Duration,
        gpu_secs: Option<f64>,
        hold_ms: f32,
        period: f64,
    ) -> Step<M> {
        if self.candidates.len() < 2 {
            return Step::default();
        }
        let slow = gpu_secs.is_some_and(|s| s > 0.85 * period);
        if self.format != Some(format) {
            self.format = Some(format);
            return self.start_round();
        }
        let Some(t) = self.trial.as_mut() else {
            // Decided: the GPU falling behind, or time for another look.
            self.slow_run = if slow { self.slow_run + 1 } else { 0 };
            let again = self.again.is_some_and(|t| self.decided.elapsed() >= t);
            if self.slow_run >= SLOW_RUN || again {
                self.slow_run = 0;
                return self.start_round();
            }
            return Step::default();
        };
        // Pictures still on their way from the way before don't count (a GPU trial counts
        // any GPU picture: a new precision takes over at once).
        if done_by.on_gpu() != t.mode.on_gpu() {
            return Step::default();
        }
        t.seen += 1;
        if t.seen <= SETTLE {
            return Step::default();
        }
        t.cpu += cpu;
        t.holds.push(hold_ms);
        t.slow += u32::from(slow);
        // Clearly behind: ended at once (a 4K60 trial of f64 and then f32, both behind,
        // held pictures back up to 102 ms and lost 13 of them). Over a frame period behind
        // on any picture counted, or GPU pictures too slow for one in ten of the full
        // count.
        let behind = hold_ms as f64 > 2.0 * period * 1e3 || t.slow as usize > COUNT / 10;
        if !behind && (t.holds.len() < COUNT || t.started.elapsed() < self.min_trial) {
            return Step::default();
        }
        let n = t.holds.len();
        t.holds.sort_by(|a, b| a.total_cmp(b));
        let hold = t.holds[n / 2] as f64;
        let measured = Measured {
            cpu_ms: t.cpu.as_secs_f64() * 1e3 / n as f64,
            hold_ms: hold,
            // Nine in ten GPU pictures within 85% of the period, and the pictures not
            // held back a frame period or more.
            kept_up: !behind && (t.slow as usize) * 10 <= n && hold < period * 1e3,
        };
        self.results.push((t.mode, measured));
        self.next_trial()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OBS's SpeedHQ ways: the GPU in f64 and f32, the CPU decoder.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Mode {
        F64,
        F32,
        Cpu,
    }

    impl Display for Mode {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Mode::F64 => write!(f, "the GPU (f64)"),
                Mode::F32 => write!(f, "the GPU (f32)"),
                Mode::Cpu => write!(f, "the CPU decoder"),
            }
        }
    }

    impl Candidate for Mode {
        const CPU: Self = Mode::Cpu;
    }

    use Mode::{F32, F64};
    const FMT: ([u8; 4], u32, u32) = (*b"SHQ2", 3840, 2160);
    const PERIOD: f64 = 1.0 / 30.0;

    /// Feeds pictures the way a source would: done in the way in use, costing what
    /// `cost` says for it (CPU ms, GPU ms, hold-back ms). Returns the log lines.
    fn run(
        c: &mut Choice<Mode>,
        cost: impl Fn(Mode) -> (f64, Option<f64>, f32),
        n: usize,
    ) -> Vec<String> {
        let mut logs = Vec::new();
        for _ in 0..n {
            let m = c.mode;
            let (cpu, gpu, hold) = cost(m);
            let step = c.picture(
                FMT,
                m,
                Duration::from_secs_f64(cpu / 1e3),
                gpu.map(|g| g / 1e3),
                hold,
                PERIOD,
            );
            if let Some(s) = step.switch {
                assert_eq!(s, c.mode);
            }
            logs.extend(step.log);
        }
        logs
    }

    fn quick(candidates: Vec<Mode>) -> Choice<Mode> {
        let mut c = Choice::new(candidates, 0.10, "SpeedHQ decoded by");
        c.min_trial = Duration::ZERO;
        c
    }

    #[test]
    fn a_gpu_that_saves_enough_is_kept_and_f32_not_tried() {
        let mut c = quick(vec![F64, F32, Mode::Cpu]);
        let logs = run(
            &mut c,
            |m| match m {
                Mode::Cpu => (40.0, None, 6.0),
                _ => (20.0, Some(10.0), 18.0),
            },
            200,
        );
        assert_eq!(c.mode, F64);
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].contains("the GPU (f64) (less CPU"), "{}", logs[0]);
        assert!(!logs[0].contains("f32"), "{}", logs[0]);
    }

    #[test]
    fn a_gpu_that_saves_little_gives_way_to_the_cpu() {
        // On the test card the GPU path cost more.
        let mut c = quick(vec![F64, F32, Mode::Cpu]);
        let logs = run(
            &mut c,
            |m| match m {
                Mode::Cpu => (8.0, None, 3.6),
                _ => (11.0, Some(17.0), 17.0),
            },
            200,
        );
        assert_eq!(c.mode, Mode::Cpu);
        assert!(logs[0].contains("saves too little"), "{}", logs[0]);
    }

    /// GPU first (network decoders): kept at a little more CPU, given up only when it
    /// costs clearly more.
    #[test]
    fn gpu_first_keeps_the_gpu_unless_clearly_dearer() {
        let mut c = quick(vec![F64, Mode::Cpu]);
        c.gpu_must_save = -0.10;
        let logs = run(
            &mut c,
            |m| match m {
                Mode::Cpu => (10.0, None, 6.0),
                _ => (10.5, Some(10.0), 12.0),
            },
            200,
        );
        assert_eq!(c.mode, F64, "{logs:?}");
        assert!(logs[0].contains("the GPU first"), "{}", logs[0]);
        let mut c = quick(vec![F64, Mode::Cpu]);
        c.gpu_must_save = -0.10;
        let logs = run(
            &mut c,
            |m| match m {
                Mode::Cpu => (10.0, None, 6.0),
                _ => (15.0, Some(10.0), 12.0),
            },
            200,
        );
        assert_eq!(c.mode, Mode::Cpu, "{logs:?}");
        assert!(logs[0].contains("clearly more CPU"), "{}", logs[0]);
    }

    #[test]
    fn a_slow_f64_tries_f32() {
        let mut c = quick(vec![F64, F32, Mode::Cpu]);
        let logs = run(
            &mut c,
            |m| match m {
                F64 => (20.0, Some(31.0), 40.0),
                F32 => (20.0, Some(12.0), 15.0),
                Mode::Cpu => (45.0, None, 8.0),
            },
            300,
        );
        assert_eq!(c.mode, F32, "{logs:?}");
        assert!(
            logs[0].contains("the GPU (f64): 20.0 ms of CPU a picture, hold-back 40.0 ms, behind")
        );
    }

    #[test]
    fn the_gpu_when_the_cpu_cant_keep_up() {
        let mut c = quick(vec![F64, Mode::Cpu]);
        let logs = run(
            &mut c,
            |m| match m {
                Mode::Cpu => (50.0, None, 45.0),
                _ => (45.0, Some(20.0), 25.0),
            },
            200,
        );
        assert_eq!(c.mode, F64);
        assert!(
            logs[0].contains("the CPU decoder doesn't keep up"),
            "{}",
            logs[0]
        );
    }

    #[test]
    fn a_new_format_or_a_gpu_falling_behind_chooses_again() {
        let mut c = quick(vec![F64, Mode::Cpu]);
        let cheap_gpu = |m| match m {
            Mode::Cpu => (40.0, None, 6.0),
            _ => (20.0, Some(10.0), 18.0),
        };
        assert_eq!(run(&mut c, cheap_gpu, 200).len(), 1);
        // The GPU slows down for good (another program took it): a new round, the CPU.
        let logs = run(
            &mut c,
            |m| match m {
                Mode::Cpu => (40.0, None, 6.0),
                _ => (20.0, Some(31.0), 40.0),
            },
            200,
        );
        assert_eq!(c.mode, Mode::Cpu, "{logs:?}");
        // Another format: another round.
        let step = c.picture(
            (*b"SHQ0", 3840, 2160),
            Mode::Cpu,
            Duration::ZERO,
            None,
            5.0,
            PERIOD,
        );
        assert_eq!(step.switch, Some(F64));
    }

    #[test]
    fn set_to_the_gpu_it_stays_there_even_behind() {
        let mut c = quick(vec![F64, F32]);
        let logs = run(&mut c, |_| (20.0, Some(40.0), 50.0), 200);
        assert_eq!(c.mode, F32, "{logs:?}");
        assert!(logs[0].contains("set to the GPU"), "{}", logs[0]);
    }

    #[test]
    fn a_trial_far_behind_ends_at_once() {
        // 4K60 trials of f64 and f32, both behind, cost 13 pictures.
        let mut c = quick(vec![F64, F32, Mode::Cpu]);
        c.min_trial = MIN_TRIAL;
        let mut n = 0;
        while c.mode != Mode::Cpu && n < 100 {
            let m = c.mode;
            c.picture(
                FMT,
                m,
                Duration::from_millis(8),
                Some(0.030),
                70.0,
                1.0 / 60.0,
            );
            n += 1;
        }
        // The first picture starts the round; then each GPU trial its settling pictures
        // and one counted.
        assert_eq!(n, 1 + 2 * (SETTLE as usize + 1), "{n} pictures");
    }

    /// A way known from before is used with nothing tried, until the GPU falls behind.
    #[test]
    fn a_known_way_is_used_untried() {
        let cost = |m| match m {
            Mode::Cpu => (10.0, None, 6.0),
            _ => (20.0, Some(10.0), 12.0),
        };
        let mut c = quick(vec![F64, Mode::Cpu]);
        c.again = None;
        assert_eq!(c.known(FMT, Mode::Cpu).switch, Some(Mode::Cpu));
        assert!(run(&mut c, cost, 200).is_empty());
        assert_eq!((c.mode, c.trying()), (Mode::Cpu, false));
        // A way that isn't offered here isn't taken.
        assert_eq!(c.known(FMT, F32), Step::default());
        assert_eq!(c.known(FMT, F64).switch, Some(F64));
        let behind = |m| match m {
            Mode::Cpu => (10.0, None, 6.0),
            _ => (20.0, Some(40.0), 12.0),
        };
        assert_eq!(run(&mut c, behind, 200).len(), 1);
        assert_eq!(c.mode, Mode::Cpu);
    }

    /// Out after a failure, the GPU's ways are candidates again once it is back.
    #[test]
    fn a_gpu_that_is_back_is_tried() {
        let mut c = quick(vec![F64, Mode::Cpu]);
        c.gpu_failed();
        assert!(run(&mut c, |_| (40.0, None, 6.0), 100).is_empty());
        assert_eq!(c.gpu_back(), Step::default());
        let logs = run(
            &mut c,
            |m| match m {
                Mode::Cpu => (40.0, None, 6.0),
                _ => (20.0, Some(10.0), 18.0),
            },
            200,
        );
        assert_eq!((c.mode, logs.len()), (F64, 1), "{logs:?}");
        // Set to the GPU: at once.
        let mut c = quick(vec![F64]);
        c.gpu_failed();
        assert_eq!(c.mode, Mode::Cpu);
        assert_eq!(c.gpu_back().switch, Some(F64));
        assert_eq!(c.mode, F64);
    }

    #[test]
    fn one_candidate_is_never_tried_against_anything() {
        let mut c = quick(vec![Mode::Cpu]);
        assert!(run(&mut c, |_| (40.0, None, 6.0), 100).is_empty());
        assert_eq!(c.mode, Mode::Cpu);
        c = quick(vec![F64, Mode::Cpu]);
        c.gpu_failed();
        assert!(run(&mut c, |_| (40.0, None, 6.0), 100).is_empty());
        assert_eq!(c.mode, Mode::Cpu);
    }
}
