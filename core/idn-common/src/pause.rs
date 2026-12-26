//! A moment's pause now and then for a real-time thread whose work can come without a
//! break (a flood of packets, a queue that never empties). A thread at real-time priority
//! ([`crate::rt`]) that never blocks keeps its CPU from every other thread, and past the
//! system's limit (200 ms with RealtimeKit) the kernel stops the whole process.

use std::time::{Duration, Instant};

/// How long a thread goes on before it pauses: well within the soft half of the 200 ms.
const EVERY: Duration = Duration::from_millis(50);

/// The pause: long enough that the thread really blocks.
const PAUSE: Duration = Duration::from_micros(50);

/// When a loop last paused. Its [`turn`](Self::turn) is called each time round, whatever
/// the loop waits on itself: a turn costs one look at the clock.
pub struct Pause {
    last: Instant,
}

impl Default for Pause {
    fn default() -> Self {
        Self::new()
    }
}

impl Pause {
    pub fn new() -> Pause {
        Pause {
            last: Instant::now(),
        }
    }

    /// Pauses for a moment when the last pause is 50 ms ago or more; whether it did. On
    /// Linux only: elsewhere there is no such limit, and the shortest sleep is longer.
    pub fn turn(&mut self) -> bool {
        let due = cfg!(target_os = "linux") && self.last.elapsed() >= EVERY;
        if due {
            std::thread::sleep(PAUSE);
            self.last = Instant::now();
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A loop that never blocks pauses every 50 ms, not at every turn.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_loop_without_a_break_pauses_now_and_then() {
        let mut p = Pause::new();
        p.last = Instant::now() - EVERY;
        assert!(p.turn(), "50 ms without one");
        p.last = Instant::now() + Duration::from_secs(60);
        assert!(!p.turn(), "just paused");
    }
}
