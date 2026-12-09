//! The monotonic clock in nanoseconds: Android's `System.nanoTime()`, MediaCodec's
//! `releaseOutputBufferAtTime` and AAudio's timestamps all count on `CLOCK_MONOTONIC`.

use std::time::Instant;

/// Now on `CLOCK_MONOTONIC`, in nanoseconds.
pub fn now_ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid out-pointer for clock_gettime.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    // (`time_t` and `c_long` are 32 bits on armv7: the casts are needed there.)
    #[allow(clippy::unnecessary_cast)]
    let ns = ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64;
    ns
}

/// Seconds since the device booted (`CLOCK_BOOTTIME`: Android doesn't let apps read
/// `/proc/uptime`).
pub fn uptime_s() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid out-pointer for clock_gettime.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    // (`time_t` is 32 bits on armv7.)
    #[allow(clippy::unnecessary_cast)]
    let s = ts.tv_sec as u64;
    s
}

/// `at` on `CLOCK_MONOTONIC`, in nanoseconds.
pub fn mono_ns(at: Instant) -> i64 {
    let (ns, now) = (now_ns(), Instant::now());
    match at.checked_duration_since(now) {
        Some(ahead) => ns.saturating_add(ahead.as_nanos() as i64),
        None => ns.saturating_sub(now.duration_since(at).as_nanos() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn an_instant_maps_onto_the_monotonic_clock() {
        let now = now_ns();
        let later = mono_ns(Instant::now() + Duration::from_millis(100));
        let earlier = mono_ns(Instant::now() - Duration::from_millis(100));
        assert!(
            (later - now - 100_000_000).abs() < 20_000_000,
            "{}",
            later - now
        );
        assert!(
            (now - earlier - 100_000_000).abs() < 20_000_000,
            "{}",
            now - earlier
        );
    }
}
