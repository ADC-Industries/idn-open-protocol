//! The desk on this machine as a clock: its sound's frames and when they came, written by
//! the router, read by the driver's clock.

use idn_common::sync::LockOk as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};

/// The sound of one transmitter on this machine (through shared memory: the desk) as it
/// arrives: its frames, when, and its rate. The driver times the program's buffers by it,
/// so the desk's clock (its card, or site time) runs the program too and nothing drifts
/// between them (roadmap R.26). The first such transmitter is taken.
#[derive(Default)]
pub(super) struct DeskClock {
    tx: Mutex<Option<String>>,
    /// The change count (see `write`).
    seq: AtomicU64,
    frames: AtomicU64,
    at: AtomicI64,
    rate: AtomicU32,
    /// The latency for the desk's sound once it clocks the program: one buffer of the
    /// program's, the desk's 2 ms block and 1 ms (ms; 0 before the clock starts).
    pub(super) want_ms: AtomicU32,
}

impl DeskClock {
    /// A change of (frames, at, rate), as one: the count odd while it is written (one
    /// writer: the `tx` lock is held). Read as three atomics, a new time could come with
    /// the old count: the clock off by a block now and then.
    fn write(&self, f: impl FnOnce()) {
        self.seq.fetch_add(1, Ordering::Relaxed);
        // (A fence: the odd count seen before any of the new values, on every CPU.)
        std::sync::atomic::fence(Ordering::Release);
        f();
        self.seq.fetch_add(1, Ordering::Release);
    }

    pub(super) fn arrived(&self, tx: &str, frames: usize, rate: u32) {
        let mut t = self.tx.lock_ok();
        if t.is_none() {
            *t = Some(tx.to_owned());
        }
        if t.as_deref() == Some(tx) {
            let now = idn_open_protocol::ptp::mono_ns();
            self.write(|| {
                self.at.store(now, Ordering::Relaxed);
                self.frames.fetch_add(frames as u64, Ordering::Relaxed);
                self.rate.store(rate, Ordering::Relaxed);
            });
        }
    }

    pub(super) fn gone(&self, tx: &str) {
        let mut t = self.tx.lock_ok();
        if t.as_deref() == Some(tx) {
            *t = None;
            self.write(|| {
                self.at.store(0, Ordering::Relaxed);
                self.frames.store(0, Ordering::Relaxed);
            });
        }
    }

    /// As the pacer reads a reference clock: the three from one change (never waiting on
    /// the writer: a few tries, then nothing this time).
    pub(super) fn read(&self) -> Option<(u64, i64, u32)> {
        for _ in 0..8 {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let (at, frames, rate) = (
                self.at.load(Ordering::Relaxed),
                self.frames.load(Ordering::Relaxed),
                self.rate.load(Ordering::Relaxed),
            );
            std::sync::atomic::fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == s1 {
                return (at != 0).then_some((frames, at, rate));
            }
        }
        None
    }
}
