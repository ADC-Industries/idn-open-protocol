//! Looking whether the GPU is done with something, for threads that must not wait for it:
//! a picture's own thread looks and does the next thing, a thread that may wait looks
//! again and again up to a limit of its own. (One long wait inside the driver's own call
//! can hold up what other threads hand to the same device meanwhile; a look never does.)

use idn_common::sync::LockOk as _;
use std::time::{Duration, Instant};

/// Between two looks of a thread that waits.
pub const LOOK_EVERY: Duration = Duration::from_micros(200);

/// Whether the GPU is done with everything up to `sub` (`None`: everything handed to it),
/// without waiting. A failed device says no: the caller's own limit decides then.
pub fn submission_done(device: &wgpu::Device, sub: &Option<wgpu::SubmissionIndex>) -> bool {
    device
        .poll(wgpu::PollType::Wait {
            submission_index: sub.clone(),
            timeout: Some(Duration::ZERO),
        })
        .is_ok()
}

/// Looks with `done` until it says yes (`true`) or `limit` has passed (`false`), at least
/// once, sleeping `every` between looks. `now` is the time since any fixed moment and
/// `sleep` lets time pass (both given, so that a test needs neither a clock nor a GPU).
pub fn look_until(
    limit: Duration,
    every: Duration,
    now: impl Fn() -> Duration,
    mut sleep: impl FnMut(Duration),
    mut done: impl FnMut() -> bool,
) -> bool {
    let from = now();
    loop {
        if done() {
            return true;
        }
        let left = limit.saturating_sub(now().saturating_sub(from));
        if left.is_zero() {
            return false;
        }
        sleep(every.min(left));
    }
}

/// Work handed to the GPU, to be looked at later (by another thread too).
pub struct GpuWork {
    /// Whether it is done, without waiting. Behind a lock: only one looks at a time.
    look: std::sync::Mutex<Box<dyn FnMut() -> bool + Send>>,
    /// When it was handed over.
    at: Instant,
}

impl GpuWork {
    /// The work up to `sub` on `device`, handed over just now.
    pub fn new(device: &wgpu::Device, sub: Option<wgpu::SubmissionIndex>) -> GpuWork {
        let device = device.clone();
        GpuWork::looked_at(move || submission_done(&device, &sub))
    }

    /// Work that `look` tells about.
    pub fn looked_at(look: impl FnMut() -> bool + Send + 'static) -> GpuWork {
        GpuWork {
            look: std::sync::Mutex::new(Box::new(look)),
            at: Instant::now(),
        }
    }

    /// Whether it is done, without waiting.
    pub fn done(&self) -> bool {
        (self.look.lock_ok())()
    }

    /// How long ago it was handed over.
    pub fn age(&self) -> Duration {
        self.at.elapsed()
    }

    /// Waits until it is done, `limit` at most from when it was handed over; whether it
    /// is. Not for a thread that carries pictures.
    pub fn wait(&self, limit: Duration) -> bool {
        look_until(
            limit.saturating_sub(self.age()),
            LOOK_EVERY,
            || self.age(),
            std::thread::sleep,
            || self.done(),
        )
    }
}

impl std::fmt::Debug for GpuWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuWork").field("at", &self.at).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// The looks made until work that is done after `done_after` is seen done, within
    /// `limit`, on pretend time.
    fn looks(limit: u64, done_after: u64) -> (bool, u32, Duration) {
        let us = Duration::from_micros;
        let (time, count) = (Cell::new(Duration::ZERO), Cell::new(0));
        let done = look_until(
            us(limit),
            us(200),
            || time.get(),
            |d| time.set(time.get() + d),
            || {
                count.set(count.get() + 1);
                time.get() >= us(done_after)
            },
        );
        (done, count.get(), time.get())
    }

    #[test]
    fn work_that_is_done_is_seen_at_the_first_look() {
        assert_eq!(looks(0, 0), (true, 1, Duration::ZERO));
        assert_eq!(looks(5_000, 0), (true, 1, Duration::ZERO));
    }

    #[test]
    fn a_look_without_a_limit_never_lets_time_pass() {
        assert_eq!(looks(0, 1), (false, 1, Duration::ZERO));
    }

    #[test]
    fn looks_go_on_until_it_is_done_or_the_limit() {
        assert_eq!(looks(5_000, 900), (true, 6, Duration::from_micros(1_000)));
        // The last sleep ends at the limit, not after it.
        assert_eq!(looks(500, 900), (false, 4, Duration::from_micros(500)));
    }

    #[test]
    fn work_is_looked_at_and_given_up_after_its_limit() {
        let w = GpuWork::looked_at(|| true);
        assert!(w.done() && w.wait(Duration::ZERO));
        let w = GpuWork::looked_at(|| false);
        assert!(!w.done() && !w.wait(Duration::ZERO));
    }
}
