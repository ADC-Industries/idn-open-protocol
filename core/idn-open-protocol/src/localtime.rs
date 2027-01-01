//! The machine's local time (a clock on a title, a recording's folder name): the operating
//! system's own conversion (`localtime_r`, `GetLocalTime`), so the time zone and summer
//! time are the machine's. (Rust's standard library has no local time; the `time` crate
//! refuses it once a process has threads.)

/// A moment in local time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    /// The year, e.g. 2026.
    pub year: i32,
    /// 1–12.
    pub month: u8,
    /// 1–31.
    pub day: u8,
    /// 0–23.
    pub hour: u8,
    /// 0–59.
    pub minute: u8,
    /// 0–59.
    pub second: u8,
    /// 0 Sunday – 6 Saturday.
    pub weekday: u8,
}

impl LocalTime {
    /// Seconds since midnight.
    pub fn of_day(&self) -> u32 {
        self.hour as u32 * 3600 + self.minute as u32 * 60 + self.second as u32
    }
}

/// Now, in the machine's time zone.
#[cfg(unix)]
pub fn now() -> LocalTime {
    // SAFETY: `time` and `localtime_r` with a zeroed `tm` of our own; no shared state.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        LocalTime {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u8,
            day: tm.tm_mday as u8,
            hour: tm.tm_hour as u8,
            minute: tm.tm_min as u8,
            second: tm.tm_sec.min(59) as u8,
            weekday: tm.tm_wday as u8,
        }
    }
}

#[cfg(windows)]
#[repr(C)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLocalTime(st: *mut SystemTime);
}

/// Now, in the machine's time zone.
#[cfg(windows)]
pub fn now() -> LocalTime {
    let mut st = SystemTime {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    // SAFETY: GetLocalTime fills the struct we own.
    unsafe { GetLocalTime(&mut st) };
    LocalTime {
        year: st.year as i32,
        month: st.month as u8,
        day: st.day as u8,
        hour: st.hour as u8,
        minute: st.minute as u8,
        second: st.second as u8,
        weekday: st.day_of_week as u8,
    }
}

/// How far the machine's local time is ahead of UTC now, seconds (behind: below zero).
pub fn utc_offset_s() -> i64 {
    offset_from(&now(), idn_common::epoch::secs() as i64)
}

/// The local day and time at `utc_s` (seconds since 1970), a moment ago, as
/// [`LocalTime::text`] writes it: with the offset from UTC of now.
pub(crate) fn text_at(utc_s: i64) -> String {
    text_with(utc_s, utc_offset_s())
}

fn text_with(utc_s: i64, offset_s: i64) -> String {
    let t = utc_s + offset_s;
    let (days, s) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let (y, m, d) = idn_common::epoch::civil_from_days(days);
    let (h, min, s) = (s / 3600, s / 60 % 60, s % 60);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02}")
}

/// How far `local` is ahead of the same moment in UTC (`utc_s`, seconds since 1970), to the
/// minute: the two clocks are read one after the other.
fn offset_from(local: &LocalTime, utc_s: i64) -> i64 {
    let days = idn_common::epoch::days_from_civil(
        i64::from(local.year),
        i64::from(local.month),
        i64::from(local.day),
    );
    let apart = days * 86_400 + i64::from(local.of_day()) - utc_s;
    (apart + 30).div_euclid(60) * 60
}

impl LocalTime {
    /// As a file or folder name: `2026-10-29 14.05`.
    pub fn stamp(&self) -> String {
        format!(
            "{}-{:02}-{:02} {:02}.{:02}",
            self.year, self.month, self.day, self.hour, self.minute
        )
    }

    /// The day: `2026-10-29`.
    pub fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// The day and the time to the second, for people: `2026-10-29 14:05:09`.
    pub fn text(&self) -> String {
        let (h, m, s) = (self.hour, self.minute, self.second);
        format!("{} {h:02}:{m:02}:{s:02}", self.date())
    }

    /// The day in a file's name: `20261029`.
    pub fn day_stamp(&self) -> String {
        format!("{:04}{:02}{:02}", self.year, self.month, self.day)
    }

    /// In a file's name, to the second, in the order of time: `20261029-140509`.
    pub fn file_stamp(&self) -> String {
        let (h, m, s) = (self.hour, self.minute, self.second);
        format!("{}-{h:02}{m:02}{s:02}", self.day_stamp())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn now_is_plausible() {
        let t = super::now();
        assert!(t.year >= 2024 && (1..=12).contains(&t.month) && (1..=31).contains(&t.day));
        assert!(t.hour < 24 && t.minute < 60 && t.weekday < 7);
        assert_eq!(t.stamp().len(), 16);
    }

    /// A moment ago in local time, over midnight and the year's end either way.
    #[test]
    fn a_moment_ago_in_local_time() {
        // 2026-12-31 23:30:05 UTC.
        let at = 1_798_759_805;
        assert_eq!(super::text_with(at, 0), "2026-12-31 23:30:05");
        assert_eq!(super::text_with(at, 3_600), "2027-01-01 00:30:05");
        assert_eq!(super::text_with(at, -18_000), "2026-12-31 18:30:05");
    }

    /// The distance from UTC, across midnight and with the two clocks read a second apart.
    #[test]
    fn local_time_against_utc() {
        let t = |day, hour, minute, second| super::LocalTime {
            year: 2030,
            month: 1,
            day,
            hour,
            minute,
            second,
            weekday: 0,
        };
        // 2030-01-02T00:00:00Z.
        let utc = 1_893_542_400;
        assert_eq!(super::offset_from(&t(2, 0, 0, 0), utc), 0);
        assert_eq!(super::offset_from(&t(1, 19, 0, 0), utc), -5 * 3600);
        assert_eq!(super::offset_from(&t(2, 5, 45, 1), utc), 5 * 3600 + 2700);
        assert_eq!(super::offset_from(&t(1, 18, 59, 59), utc), -5 * 3600);
        assert!(super::utc_offset_s().abs() <= 15 * 3600);
    }

    #[test]
    fn as_text() {
        let t = super::LocalTime {
            year: 2026,
            month: 1,
            day: 9,
            hour: 4,
            minute: 5,
            second: 6,
            weekday: 5,
        };
        assert_eq!(t.stamp(), "2026-01-09 04.05");
        assert_eq!(t.date(), "2026-01-09");
        assert_eq!(t.text(), "2026-01-09 04:05:06");
        assert_eq!(t.day_stamp(), "20260109");
        assert_eq!(t.file_stamp(), "20260109-040506");
    }
}
