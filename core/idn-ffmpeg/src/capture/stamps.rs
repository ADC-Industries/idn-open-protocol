//! When a device's picture was captured, from its timestamp and the moment it came.

/// The longest a picture is taken to have waited between its capture and its arrival
/// here: a timestamp further back, or ahead, is on some other clock.
const MAX_AGE_NS: i64 = 500_000_000;

/// How long before `now` (ns) a picture timestamped `pts` (ns, on the clock `now` is
/// read from) was captured, when that is a plausible age: 0 to 500 ms.
pub(crate) fn plausible_age(pts: i64, now: i64) -> Option<i64> {
    let age = now.checked_sub(pts)?;
    (0..=MAX_AGE_NS).contains(&age).then_some(age)
}

/// The clock a capture device's timestamps were found on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PtsClock {
    /// This machine's monotonic clock ([`idn_open_protocol::ptp::mono_ns`]): V4L2's kernel
    /// timestamps (CLOCK_MONOTONIC, as FFmpeg passes them on by default), FFmpeg's own
    /// relative clock where a device stamps with it.
    Monotonic,
    /// The system's clock (ns since 1970): FFmpeg's wall clock, where a device stamps
    /// with it (x11grab, as FFmpeg's versions do).
    Wall,
}

/// The moment of capture (monotonic ns) of a device's picture whose timestamp is
/// `pts_ns` (ns, on a clock FFmpeg doesn't name), its packet having come at `arrived`
/// (monotonic ns, before decoding) while the system's clock said `wall` (ns since 1970):
/// the timestamp's age on whichever of the two clocks it is a plausible age on
/// ([`plausible_age`]), taken back from the arrival; else the arrival itself (a device
/// counting from its own start, DirectShow's graph clock, no timestamp at all). With the
/// clock it was found on.
pub(crate) fn capture_moment(
    pts_ns: Option<i64>,
    arrived: i64,
    wall: i64,
) -> (i64, Option<PtsClock>) {
    if let Some(pts) = pts_ns {
        if let Some(age) = plausible_age(pts, arrived) {
            return (arrived - age, Some(PtsClock::Monotonic));
        }
        if let Some(age) = plausible_age(pts, wall) {
            return (arrived - age, Some(PtsClock::Wall));
        }
    }
    (arrived, None)
}

/// A timestamp of `pts` stream ticks of `time_base` (seconds a tick) in ns, if it fits.
pub(super) fn pts_ns(pts: i64, time_base: (i32, i32)) -> Option<i64> {
    let (num, den) = time_base;
    if num <= 0 || den <= 0 {
        return None;
    }
    i64::try_from(pts as i128 * num as i128 * 1_000_000_000 / den as i128).ok()
}

/// The system's clock now, ns since 1970.
pub(super) fn wall_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

/// A device capture's frame timestamps: the moment each picture was captured
/// ([`capture_moment`]), never before the previous picture's. Says in the log which
/// clock the device's timestamps were found on, the first time each way is taken.
#[derive(Default)]
pub(super) struct DeviceStamps {
    last: i64,
    /// The ways taken so far (monotonic, wall clock, arrival), not to say again.
    said: [bool; 3],
}

impl DeviceStamps {
    /// The timestamp of a picture timestamped `pts_ns` that came at (`arrived`, `wall`).
    pub(super) fn stamp(&mut self, pts_ns: Option<i64>, arrived: i64, wall: i64) -> i64 {
        let (moment, clock) = capture_moment(pts_ns, arrived, wall);
        let (i, how) = match clock {
            Some(PtsClock::Monotonic) => (0, "on the monotonic clock: stamped when captured"),
            Some(PtsClock::Wall) => (1, "on the system's clock: stamped when captured"),
            None => (
                2,
                "on no clock known here: stamped when the picture came, before decoding",
            ),
        };
        if !self.said[i] {
            self.said[i] = true;
            idn_open_protocol::log::log(&format!("capture: the device's timestamps {how}"));
        }
        let t = idn_open_protocol::api::timestamp_at(moment).max(self.last);
        self.last = t;
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_age_is_plausible_from_0_to_500_ms() {
        assert_eq!(plausible_age(1_000, 1_000), Some(0));
        assert_eq!(plausible_age(0, 40_000_000), Some(40_000_000));
        assert_eq!(plausible_age(0, 500_000_000), Some(500_000_000));
        assert_eq!(plausible_age(0, 500_000_001), None, "older: another clock");
        assert_eq!(plausible_age(1_000, 999), None, "ahead: another clock");
        assert_eq!(plausible_age(i64::MIN, 1), None, "no overflow");
    }

    #[test]
    fn a_devices_timestamps_are_read_on_the_clock_they_fit() {
        let (arrived, wall) = (3_600_000_000_000, 1_765_000_000_000_000_000);
        // V4L2: the kernel's monotonic time of capture, 25 ms before it came.
        assert_eq!(
            capture_moment(Some(arrived - 25_000_000), arrived, wall),
            (arrived - 25_000_000, Some(PtsClock::Monotonic))
        );
        // FFmpeg's wall clock (x11grab), 3 ms before.
        assert_eq!(
            capture_moment(Some(wall - 3_000_000), arrived, wall),
            (arrived - 3_000_000, Some(PtsClock::Wall))
        );
        // Counted from the device's start, or none: when it came.
        assert_eq!(
            capture_moment(Some(4_000_000_000), arrived, wall),
            (arrived, None)
        );
        assert_eq!(capture_moment(None, arrived, wall), (arrived, None));
        // A second old on its clock: not believed.
        assert_eq!(
            capture_moment(Some(arrived - 1_000_000_000), arrived, wall),
            (arrived, None)
        );
    }

    #[test]
    fn stream_ticks_become_nanoseconds() {
        assert_eq!(pts_ns(1_500_000, (1, 1_000_000)), Some(1_500_000_000));
        assert_eq!(pts_ns(15_000_000, (1, 10_000_000)), Some(1_500_000_000));
        assert_eq!(pts_ns(3, (1001, 30_000)), Some(100_100_000));
        assert_eq!(pts_ns(1, (0, 1)), None);
        assert_eq!(pts_ns(i64::MAX, (1, 1)), None, "too far to fit");
    }

    #[test]
    fn device_stamps_never_go_back() {
        let mut s = DeviceStamps::default();
        let now = idn_open_protocol::ptp::mono_ns();
        let a = s.stamp(None, now, wall_ns());
        // A picture captured before the last one was stamped: kept at the last one's.
        let b = s.stamp(Some(now - 400_000_000), now, wall_ns());
        assert!(b >= a);
        assert!(b <= idn_open_protocol::api::timestamp_now() + 10_000);
    }
}
