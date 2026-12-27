//! When a recording's files start: the moment of each one's first picture, by the stamp the
//! picture carries, and its timecode. Files whose gateways share one [`StartClock`] count
//! from the same moment, so they line up in an editor by their timecodes.

use super::*;
use std::sync::{OnceLock, Weak};

/// What the timecode of recordings says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimecodeBase {
    /// The machine's local time.
    #[default]
    TimeOfDay,
    /// UTC.
    Utc,
}

/// When a file starts ([`DestinationStatus::start`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStart {
    /// Its first picture's stamp: 100 ns since 1970, UTC.
    pub stamp: i64,
    /// That moment as a non-drop timecode at the recording's frame rate (`hh:mm:ss:ff`);
    /// empty when the rate isn't known.
    pub timecode: String,
}

impl FileStart {
    /// The first picture's time in UTC (RFC 3339) with `places` digits of the second.
    pub fn utc(&self, places: usize) -> String {
        let at = Duration::from_nanos((self.stamp.max(0) as u64).saturating_mul(100));
        idn_common::epoch::rfc3339_text(at, places)
    }
}

/// What the timecodes of recordings count from. Share one among gateways
/// ([`Gateway::with_start_clock`]) whose files are to line up.
///
/// The first file started while no other is written reads the time of day; every file started
/// while one is under way counts frames on from it. So the timecodes of files recorded
/// together are apart by the frames between their first pictures, at 29.97 and 59.94 too,
/// where non-drop timecode counted from the time of day anew would gain 3.6 s an hour on the
/// pictures. The time zone is looked at then too: summer time beginning while files are
/// written doesn't move them apart.
#[derive(Default)]
pub struct StartClock {
    base: Mutex<TimecodeBase>,
    now: Mutex<Weak<Counting>>,
}

impl StartClock {
    /// What the timecode says, from the next recording added on.
    pub fn set_base(&self, base: TimecodeBase) {
        *self.base.lock_ok() = base;
    }

    /// What the timecode says ([`set_base`](Self::set_base)).
    pub fn base(&self) -> TimecodeBase {
        *self.base.lock_ok()
    }

    /// What a recording added now counts from, to be held for as long as it is written: the
    /// same as the others under way.
    pub(super) fn counting(&self) -> Arc<Counting> {
        let base = self.base();
        let mut now = self.now.lock_ok();
        if let Some(c) = now.upgrade().filter(|c| c.base == base) {
            return c;
        }
        let offset_s = match base {
            TimecodeBase::TimeOfDay => idn_open_protocol::localtime::utc_offset_s(),
            TimecodeBase::Utc => 0,
        };
        let c = Arc::new(Counting::new(base, offset_s));
        *now = Arc::downgrade(&c);
        c
    }
}

/// What the recordings under way together count their timecodes from.
pub(super) struct Counting {
    base: TimecodeBase,
    /// The timecode's time of day ahead of UTC, seconds.
    offset_s: i64,
    /// The stamp of the first file's first picture.
    first: OnceLock<i64>,
}

impl Counting {
    fn new(base: TimecodeBase, offset_s: i64) -> Self {
        Counting {
            base,
            offset_s,
            first: OnceLock::new(),
        }
    }

    /// The start of a file whose first picture is stamped `stamp`, at `rate` frames a second.
    pub(super) fn start(&self, stamp: i64, rate: (u32, u32)) -> FileStart {
        FileStart {
            stamp,
            timecode: self.timecode(stamp, rate).unwrap_or_default(),
        }
    }

    /// `stamp` as a timecode: the first file's time of day, and the frames since.
    fn timecode(&self, stamp: i64, rate: (u32, u32)) -> Option<String> {
        const SECOND: i128 = 10_000_000;
        const DAY_S: i128 = 86_400;
        let (num, den) = (i128::from(rate.0), i128::from(rate.1.max(1)));
        // Frames a timecode second counts: 30 at 29.97.
        let count = (num + den / 2) / den;
        if count == 0 {
            return None;
        }
        let first = i128::from(*self.first.get_or_init(|| stamp));
        let of_day = (first + i128::from(self.offset_s) * SECOND).rem_euclid(DAY_S * SECOND);
        // (Stamps are on the frames but for a few µs: the nearest frame.)
        let one = den * SECOND;
        let since = ((i128::from(stamp) - first) * num + one / 2).div_euclid(one);
        let n = (of_day * count / SECOND + since).rem_euclid(DAY_S * count);
        let (s, f) = (n / count, n % count);
        Some(format!(
            "{:02}:{:02}:{:02}:{f:02}",
            s / 3600,
            s / 60 % 60,
            s % 60
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2030-01-02T10:00:00Z, 100 ns.
    const TEN: i64 = (1_893_542_400 + 36_000) * 10_000_000;

    /// Files recorded together are apart by the frames between their first pictures, at a
    /// fractional rate too; the first says the time of day.
    #[test]
    fn timecodes_are_apart_by_the_frames_between() {
        let c = Counting::new(TimecodeBase::Utc, 0);
        let at = |c: &Counting, s: i64, rate| c.start(s, rate).timecode;
        assert_eq!(at(&c, TEN + 5_000_000, (30, 1)), "10:00:00:15");
        assert_eq!(at(&c, TEN + 5_000_000 + 333_333, (30, 1)), "10:00:00:16");
        // A program's picture comes out a frame after an input's: one stamped before the first.
        assert_eq!(at(&c, TEN + 5_000_000 - 333_340, (30, 1)), "10:00:00:14");
        // 29.97: 107 892 frames in an hour of the clock, less than 3600 timecode seconds of 30.
        let c = Counting::new(TimecodeBase::Utc, 0);
        let ntsc = (30_000, 1_001);
        assert_eq!(at(&c, TEN, ntsc), "10:00:00:00");
        let frames = 107_892_i64;
        let later = TEN + frames * 10_000_000 * 1_001 / 30_000;
        assert_eq!(at(&c, later, ntsc), "10:59:56:12");
        // 59.94 counts to 59.
        let c = Counting::new(TimecodeBase::Utc, 0);
        assert_eq!(at(&c, TEN + 9_900_000, (60_000, 1_001)), "10:00:00:59");
        assert_eq!(at(&c, TEN, (0, 1)), "", "no rate, no timecode");
    }

    /// Local time across midnight.
    #[test]
    fn a_timecode_goes_round_at_midnight() {
        let c = Counting::new(TimecodeBase::TimeOfDay, -11 * 3600);
        assert_eq!(c.start(TEN, (25, 1)).timecode, "23:00:00:00");
        let later = TEN + 3601 * 10_000_000;
        assert_eq!(c.start(later, (25, 1)).timecode, "00:00:01:00");
    }

    /// Recordings under way together count from one moment; another base, or none under way,
    /// begins anew.
    #[test]
    fn recordings_under_way_share_what_they_count_from() {
        let clock = StartClock::default();
        assert_eq!(clock.base(), TimecodeBase::TimeOfDay);
        let a = clock.counting();
        let b = clock.counting();
        assert!(Arc::ptr_eq(&a, &b));
        clock.set_base(TimecodeBase::Utc);
        let c = clock.counting();
        assert!(!Arc::ptr_eq(&a, &c) && c.offset_s == 0);
        c.start(TEN, (30, 1));
        drop(c);
        assert!(clock.counting().first.get().is_none());
    }

    #[test]
    fn a_start_in_utc() {
        let s = FileStart {
            stamp: TEN + 1_234_567,
            timecode: String::new(),
        };
        assert_eq!(s.utc(3), "2030-01-02T10:00:00.123Z");
        assert_eq!(s.utc(6), "2030-01-02T10:00:00.123456Z");
    }
}
