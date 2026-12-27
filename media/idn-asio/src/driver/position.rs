//! The position hosts read: samples since start, and the time they were reached on the
//! system's clock.

#[cfg(target_os = "linux")]
use crate::linux;
use std::sync::atomic::{AtomicU64, Ordering};

/// Samples since start and the time they were reached (ns since `epoch`), as one: the
/// count odd while they are written (one writer, the clock's thread), as the desk
/// clock's. Read as two atomics between the writes, a host could get the new count with
/// the old time, a buffer off.
#[derive(Default)]
pub(super) struct Position {
    seq: AtomicU64,
    samples: AtomicU64,
    nanos: AtomicU64,
}

impl Position {
    pub(super) fn set(&self, samples: u64, nanos: u64) {
        self.seq.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.samples.store(samples, Ordering::Relaxed);
        self.nanos.store(nanos, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// The count alone (the clock's own thread, the only writer).
    pub(super) fn samples(&self) -> u64 {
        self.samples.load(Ordering::Relaxed)
    }

    /// The two from one write. No lock (a host may ask from its time-critical
    /// callback): a write takes two stores, so a read tried again while one is under way
    /// settles at once, unless the writer was stopped by the system mid-write (then it
    /// gives the processor up between tries).
    pub(super) fn get(&self) -> (u64, u64) {
        let mut tries = 0u32;
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            let read = (
                self.samples.load(Ordering::Relaxed),
                self.nanos.load(Ordering::Relaxed),
            );
            std::sync::atomic::fence(Ordering::Acquire);
            if s1.is_multiple_of(2) && self.seq.load(Ordering::Relaxed) == s1 {
                return read;
            }
            tries += 1;
            if tries < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

/// The system time hosts read for sample positions, in ns: `timeGetTime` on Windows, the
/// monotonic clock on Linux.
pub(super) fn system_time_ns() -> u64 {
    #[cfg(windows)]
    {
        // SAFETY: no arguments; it can't fail.
        u64::from(unsafe { windows_sys::Win32::Media::timeGetTime() }) * 1_000_000
    }
    #[cfg(target_os = "linux")]
    {
        linux::monotonic_ns()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        0
    }
}

/// `timeGetTime`'s wrap, ns: a 32-bit count of milliseconds (every 49.7 days).
const TIME_GET_TIME_WRAP_NS: u64 = (1 << 32) * 1_000_000;

/// The system time (as [`system_time_ns`]) `elapsed` after `base_ns`: on Windows wrapped as
/// `timeGetTime` wraps, so it stays the clock hosts compare it with past the wrap.
pub(super) fn system_time_after(base_ns: u64, elapsed: std::time::Duration) -> u64 {
    let ns = base_ns + elapsed.as_nanos() as u64;
    if cfg!(windows) {
        wrapped_like_time_get_time(ns)
    } else {
        ns
    }
}

/// `ns` taken modulo `timeGetTime`'s wrap.
fn wrapped_like_time_get_time(ns: u64) -> u64 {
    ns % TIME_GET_TIME_WRAP_NS
}

#[cfg(test)]
mod system_time_tests {
    use super::*;

    /// Past `timeGetTime`'s wrap the stamps start again from 0, as the host's clock does.
    #[test]
    fn stamps_wrap_as_time_get_time_does() {
        let near = TIME_GET_TIME_WRAP_NS - 5_000_000;
        assert_eq!(wrapped_like_time_get_time(near), near);
        assert_eq!(wrapped_like_time_get_time(near + 10_000_000), 5_000_000);
        let after = system_time_after(near, std::time::Duration::from_millis(10));
        if cfg!(windows) {
            assert_eq!(after, 5_000_000);
        } else {
            assert_eq!(after, near + 10_000_000);
        }
    }
}

#[cfg(test)]
mod position_tests {
    use super::Position;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A position read while the clock writes it is always one write's count and time
    /// (the new count with the old time).
    #[test]
    fn a_position_is_read_whole() {
        let p = Arc::new(Position::default());
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (p, stop) = (p.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut k = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    k += 1;
                    p.set(k * 32, k * 1000);
                }
            })
        };
        for _ in 0..200_000 {
            let (samples, nanos) = p.get();
            assert_eq!(samples / 32, nanos / 1000, "{samples} {nanos}");
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }
}
