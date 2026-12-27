//! The time now as the time since 1970 (the system's clock): one call for what had been
//! written out sixty times; a day since 1970 as a calendar date ([`civil_from_days`]) and
//! back ([`days_from_civil`]); and a time as others write it ([`rfc3339`]), read and
//! written ([`rfc3339_text`]).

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

/// The days from 1970-01-01 to a calendar date (negative before it), proleptic Gregorian:
/// [`civil_from_days`] the other way. (A day past the month's end counts on into the next.)
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// An RFC 3339 time (`2026-12-21T10:00:00.123456789+01:00`; `Z` or an offset, `+hhmm`
/// too, a fraction of a second or none) in seconds since 1970, the fraction dropped;
/// `None` when not understood or before 1970.
pub fn rfc3339(s: &str) -> Option<u64> {
    // The number `s` holds when it is exactly `len` ASCII digits.
    fn digits(s: &str, len: usize) -> Option<i64> {
        (s.len() == len && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    }
    let (date, rest) = s.trim().split_once(['T', 't', ' '])?;
    let mut d = date.split('-');
    let y = digits(d.next()?, 4)?;
    let mo = digits(d.next()?, 2)?;
    let day = digits(d.next()?, 2)?;
    if d.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset) = match rest.strip_suffix(['Z', 'z']) {
        Some(c) => (c, 0),
        None => {
            let at = rest.rfind(['+', '-'])?;
            let (c, zone) = rest.split_at(at);
            let hhmm = match zone[1..].split_once(':') {
                Some((h, m)) => digits(h, 2)? * 100 + digits(m, 2)?,
                None => digits(&zone[1..], 4)?,
            };
            let (zh, zm) = (hhmm / 100, hhmm % 100);
            if zh > 23 || zm > 59 {
                return None;
            }
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            (c, sign * (zh * 3600 + zm * 60))
        }
    };
    let whole = match clock.split_once('.') {
        Some((w, frac)) if !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) => w,
        Some(_) => return None,
        None => clock,
    };
    let mut c = whole.split(':');
    let h = digits(c.next()?, 2)?;
    let mi = digits(c.next()?, 2)?;
    // (60: a leap second.)
    let sec = digits(c.next()?, 2)?;
    if c.next().is_some() || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(y, mo, day);
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec - offset).ok()
}

/// `at` (since 1970) as an RFC 3339 time in UTC with `places` digits of the second (up to 9):
/// `2026-12-21T10:00:00.123Z` with 3. What is past them is cut off.
pub fn rfc3339_text(at: Duration, places: usize) -> String {
    let s = at.as_secs();
    let (y, mo, d) = civil_from_days((s / 86_400) as i64);
    let (h, mi, sec) = (s / 3600 % 24, s / 60 % 60, s % 60);
    let mut out = format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{sec:02}");
    let places = places.min(9);
    if places > 0 {
        out.push('.');
        out.push_str(&format!("{:09}", at.subsec_nanos())[..places]);
    }
    out.push('Z');
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn times_written_are_read_again() {
        use super::{rfc3339, rfc3339_text};
        use std::time::Duration;
        let at = Duration::new(1_893_542_405, 123_456_789);
        assert_eq!(rfc3339_text(at, 3), "2030-01-02T00:00:05.123Z");
        assert_eq!(rfc3339_text(at, 6), "2030-01-02T00:00:05.123456Z");
        assert_eq!(rfc3339_text(at, 0), "2030-01-02T00:00:05Z");
        assert_eq!(rfc3339(&rfc3339_text(at, 9)), Some(at.as_secs()));
        assert_eq!(rfc3339_text(Duration::ZERO, 3), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn dates_as_days_and_back() {
        use super::{civil_from_days, days_from_civil};
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        for days in (-800_000..800_000).step_by(97) {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
    }

    #[test]
    fn times_as_others_write_them() {
        use super::rfc3339;
        const JAN2: u64 = 1_893_542_400;
        for (text, at) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2030-01-02T00:00:00Z", JAN2),
            ("2030-01-02T01:00:00.123456789+01:00", JAN2),
            ("2030-01-01T19:30:00-04:30", JAN2),
            ("2030-01-01T19:30:00-0430", JAN2),
            ("2030-01-02t00:00:05.5z", JAN2 + 5),
            ("2000-02-29T23:59:59.000Z", 951_868_799),
        ] {
            assert_eq!(rfc3339(text), Some(at), "{text}");
        }
        // Not understood, or before 1970.
        for bad in [
            "",
            "yesterday",
            "2030-01-02",
            "2030-01-02T00:00:00",
            "2030-13-02T00:00:00Z",
            "2030-01-02T24:00:00Z",
            "2030-01-02T00:00:00.Z",
            "2030-01-02T00:00:00+010",
            "2030-01-02T00:00:00+24:00",
            "+030-01-02T00:00:00Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(rfc3339(bad), None, "{bad}");
        }
    }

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
