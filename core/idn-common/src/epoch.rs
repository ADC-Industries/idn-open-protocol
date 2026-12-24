//! The time now as the time since 1970 (the system's clock): one call for what had been
//! written out sixty times; and a day since 1970 as a calendar date ([`civil_from_days`]).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The time since 1970 now (zero on a clock set before it): `.as_secs()`, `.as_millis()`
/// and so on as needed.
pub fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// Whole seconds since 1970 now (Unix time).
pub fn secs() -> u64 {
    now().as_secs()
}

/// `at` (Unix seconds) unless it has passed: when something is tried next, said a while ago,
/// is no longer said once that time has come.
pub fn still_to_come(at: u64) -> Option<u64> {
    (at > secs()).then_some(at)
}

/// Milliseconds since 1970 now.
pub fn millis() -> u64 {
    now().as_millis() as u64
}

/// The calendar date `days` days after 1970-01-01 (before it when negative), proleptic
/// Gregorian: (year, month 1–12, day 1–31). Whole 400-year eras, then the day within one.
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    #[test]
    fn days_as_dates() {
        use super::civil_from_days as c;
        assert_eq!(c(0), (1970, 1, 1));
        assert_eq!(c(-1), (1969, 12, 31));
        assert_eq!(c(11_016), (2000, 2, 29));
        assert_eq!(c(20_454), (2026, 1, 1));
    }

    #[test]
    fn a_time_that_has_come_is_not_still_to_come() {
        let now = super::secs();
        assert_eq!(super::still_to_come(now + 60), Some(now + 60));
        assert_eq!(super::still_to_come(now), None);
        assert_eq!(super::still_to_come(now - 60), None);
        assert_eq!(super::still_to_come(0), None);
    }

    #[test]
    fn after_2026() {
        assert!(super::now().as_secs() > 1_767_225_600);
        let (s, ms) = (super::secs(), super::millis());
        assert!(ms / 1000 >= s && ms / 1000 - s <= 1, "{s} {ms}");
    }
}
