//! What a thread's blocks took against their time, for a run in real time: how much of it
//! was the block's own work, how long the thread was ready but not run by the system, and
//! how late it was woken.
//!
//! [`RunWaits`] reads the thread's time in the system's run queue (Linux); [`Tally`] takes
//! one [`Block`] after another and gives their [`Summary`].

/// The calling thread's time spent ready to run and not run (in the run queue), as the
/// Linux kernel counts it in `/proc/thread-self/schedstat`. The file is opened once and
/// read again at each ask: about a microsecond, no allocation.
pub struct RunWaits {
    #[cfg(target_os = "linux")]
    file: std::fs::File,
}

impl RunWaits {
    /// For the calling thread: the numbers stay this thread's, wherever they are read.
    /// `None` where the system doesn't say (not Linux, or a kernel that doesn't count).
    pub fn of_this_thread() -> Option<RunWaits> {
        #[cfg(target_os = "linux")]
        {
            let file = std::fs::File::open("/proc/thread-self/schedstat").ok()?;
            let waits = RunWaits { file };
            waits.total_ns()?;
            Some(waits)
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// All the thread has waited so far, ns.
    pub fn total_ns(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::FileExt as _;
            // (Three numbers of at most 20 digits.)
            let mut text = [0u8; 96];
            let n = self.file.read_at(&mut text, 0).ok()?;
            waited_ns(std::str::from_utf8(&text[..n]).ok()?)
        }
        #[cfg(not(target_os = "linux"))]
        None
    }
}

/// The run-queue wait in a `schedstat` line: the second of its three numbers (ns run, ns
/// waited, times run). `None` for a line that isn't one, and for the zeros of a kernel
/// that doesn't count: a thread that reads its own has run.
pub fn waited_ns(line: &str) -> Option<u64> {
    let mut numbers = line.split_whitespace().map(str::parse::<u64>);
    let mut next = || numbers.next()?.ok();
    let (ran, waited, times) = (next()?, next()?, next()?);
    (ran > 0 || times > 0).then_some(waited)
}

/// One block as measured, in ns.
#[derive(Clone, Copy, Debug, Default)]
pub struct Block {
    /// From its start to its end.
    pub took: u64,
    /// The part of that in which the thread was ready and not run, where it is known.
    pub waited: Option<u64>,
    /// The same between the end of the block before and this one's start.
    pub waited_before: Option<u64>,
    /// How late the thread was woken for it, in a run that sleeps until each block.
    pub woke_late: Option<u64>,
}

/// The blocks of one run.
#[derive(Debug)]
pub struct Tally {
    budget: u64,
    late_over: u64,
    took: Vec<u64>,
    worst: Block,
    over_budget: usize,
    wait_max: Option<u64>,
    late: Option<Late>,
}

/// The late wakes of a run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Late {
    /// How many were later than the run's limit.
    pub count: usize,
    /// The latest of all, ns.
    pub max: u64,
}

/// What a run's blocks came to; times in ns.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub mean: f64,
    pub p99: u64,
    pub worst: u64,
    /// The worst block without the time its thread was not run, where that is known.
    pub worst_own: Option<u64>,
    /// The longest the thread was ready and not run, within one block or between two.
    pub wait_max: Option<u64>,
    /// Blocks that took longer than their budget.
    pub over_budget: usize,
    /// `None` in a run that doesn't sleep.
    pub late: Option<Late>,
}

impl Tally {
    /// For `blocks` blocks (their room is made here), each with `budget` ns to be done in;
    /// a wake more than `late_over` ns late is counted.
    pub fn new(blocks: usize, budget: u64, late_over: u64) -> Tally {
        Tally {
            budget,
            late_over,
            took: Vec::with_capacity(blocks),
            worst: Block::default(),
            over_budget: 0,
            wait_max: None,
            late: None,
        }
    }

    pub fn add(&mut self, block: Block) {
        if self.took.is_empty() || block.took > self.worst.took {
            self.worst = block;
        }
        self.took.push(block.took);
        if block.took > self.budget {
            self.over_budget += 1;
        }
        // (`None` is less than any number.)
        self.wait_max = self.wait_max.max(block.waited).max(block.waited_before);
        if let Some(by) = block.woke_late {
            let late = self.late.get_or_insert_default();
            late.count += usize::from(by > self.late_over);
            late.max = late.max.max(by);
        }
    }

    /// `None` for a run without a block.
    pub fn summary(mut self) -> Option<Summary> {
        self.took.sort_unstable();
        let n = self.took.len();
        let worst = *self.took.last()?;
        Some(Summary {
            mean: self.took.iter().map(|&t| t as f64).sum::<f64>() / n as f64,
            p99: self.took[n * 99 / 100],
            worst,
            worst_own: self.worst.waited.map(|w| worst.saturating_sub(w)),
            wait_max: self.wait_max,
            over_budget: self.over_budget,
            late: self.late,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_is_the_second_number() {
        assert_eq!(waited_ns("7442136 9628 2\n"), Some(9628));
        assert_eq!(waited_ns("7442136 0 1"), Some(0));
        assert_eq!(
            waited_ns("18446744073709551615 18446744073709551615 1\n"),
            Some(u64::MAX)
        );
    }

    #[test]
    fn a_line_without_a_count_is_unknown() {
        for line in ["", "\n", "12 34", "12 x 3", "12 -4 3", "0 0 0\n"] {
            assert_eq!(waited_ns(line), None, "{line:?}");
        }
    }

    #[test]
    fn blocks_over_their_budget_are_counted() {
        let mut t = Tally::new(4, 100, 0);
        // One that takes all its time is still in it.
        for took in [50, 100, 101, 400] {
            t.add(Block {
                took,
                ..Block::default()
            });
        }
        let s = t.summary().expect("blocks");
        assert_eq!((s.over_budget, s.worst, s.p99), (2, 400, 400));
        assert_eq!(s.mean, 162.75);
        assert_eq!((s.worst_own, s.wait_max, s.late), (None, None, None));
    }

    /// The worst block's own work is that block's time less that block's wait, not the
    /// longest wait of the run, which may be between two blocks.
    #[test]
    fn the_worst_block_is_told_without_its_own_wait() {
        let mut t = Tally::new(3, 100, 0);
        for (took, waited, waited_before) in [(60, 0, 900), (350, 300, 0), (340, 310, 5)] {
            t.add(Block {
                took,
                waited: Some(waited),
                waited_before: Some(waited_before),
                woke_late: None,
            });
        }
        let s = t.summary().expect("blocks");
        assert_eq!((s.worst, s.worst_own), (350, Some(50)));
        assert_eq!(s.wait_max, Some(900));
    }

    #[test]
    fn wakes_past_the_limit_are_counted_and_the_latest_is_kept() {
        let run = |wakes: &[u64]| {
            let mut t = Tally::new(wakes.len(), 100, 50);
            for &by in wakes {
                t.add(Block {
                    woke_late: Some(by),
                    ..Block::default()
                });
            }
            t.summary().and_then(|s| s.late)
        };
        assert_eq!(run(&[3, 50, 51, 700]), Some(Late { count: 2, max: 700 }));
        assert_eq!(run(&[3, 4]), Some(Late { count: 0, max: 4 }));
        assert_eq!(run(&[]), None);
    }
}
