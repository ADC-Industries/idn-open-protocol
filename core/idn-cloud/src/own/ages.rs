//! How long the dated folders of a copy's `removed` have been there ([`Ages`]), told by the
//! copy's own runs and not by the folders' dates: a date is the machine's local one, of the
//! run's start, and says nothing once the clock was wrong or the time zone changed.
//!
//! The time between two runs that ended well is counted when it is at most [`GAP_MOST_S`] and
//! not below zero; a longer one may be a clock that jumped, and counts nothing. A folder's age
//! is what was counted since the end of the first good run that found it there with no run
//! writing into it, so never more than the time that really passed since its last file was set
//! aside, but for a jump of the clock too short to be told from days without a run.

use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The longest time between two good runs that is believed, in seconds: a machine that is on
/// one day a week still counts all of it.
pub(crate) const GAP_MOST_S: u64 = 8 * 86_400;

/// The ages of one copy's `removed` folders, kept between runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ages {
    /// The clock at the end of the last good run (Unix seconds; 0 none yet).
    seen: u64,
    /// The seconds counted until then.
    counted: u64,
    /// Each dated folder, with what `counted` was when it was first found.
    days: BTreeMap<String, u64>,
}

impl Ages {
    /// As kept ([`Ages::json`]). What is missing or damaged there is not known: its folders'
    /// ages begin again.
    pub(crate) fn read(v: &Value) -> Ages {
        let days = v["days"].as_object().into_iter().flatten();
        Ages {
            seen: v["seen"].as_u64().unwrap_or(0),
            counted: v["counted"].as_u64().unwrap_or(0),
            days: days
                .filter_map(|(day, at)| Some((day.clone(), at.as_u64()?)))
                .collect(),
        }
    }

    /// As it is kept between runs.
    pub(crate) fn json(&self) -> Value {
        json!({"seen": self.seen, "counted": self.counted, "days": self.days})
    }

    /// A run begins that may put files into the folder `day`: its age begins again after it.
    /// Whether it had one.
    pub(crate) fn written(&mut self, day: &str) -> bool {
        self.days.remove(day).is_some()
    }

    /// A run ended well at `now` (Unix seconds): the time since the last one counted. `false`:
    /// it isn't, as the clock is before the last run or more than [`GAP_MOST_S`] after it.
    pub(crate) fn run_ended(&mut self, now: u64) -> bool {
        let last = std::mem::replace(&mut self.seen, now);
        if last == 0 {
            return true;
        }
        match now.checked_sub(last) {
            Some(gap) if gap <= GAP_MOST_S => {
                self.counted = self.counted.saturating_add(gap);
                true
            }
            _ => false,
        }
    }

    /// The folders `there` are the ones in `removed` now: those `keep_days` old or older. One
    /// not known yet is noted, and is new.
    pub(crate) fn old(&mut self, there: &[String], keep_days: u32) -> Vec<String> {
        self.days.retain(|day, _| there.contains(day));
        let keep = u64::from(keep_days.max(1)) * 86_400;
        let mut old = Vec::new();
        for day in there {
            let first = self.days.entry(day.clone()).or_insert(self.counted);
            // (Never from a time to come: a damaged file.)
            *first = (*first).min(self.counted);
            if self.counted - *first >= keep {
                old.push(day.clone());
            }
        }
        old
    }

    /// The folder `day` was deleted.
    pub(crate) fn deleted(&mut self, day: &str) {
        self.days.remove(day);
    }

    /// Ages by which each of `days` is `old` days old.
    #[cfg(test)]
    pub(crate) fn of(days: &[&str], old: u32) -> Ages {
        Ages {
            seen: idn_common::epoch::secs(),
            counted: u64::from(old) * 86_400,
            days: days.iter().map(|d| ((*d).to_owned(), 0)).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;
    /// 2026-12-28, 01:00 UTC: the evening of the 27th at UTC-5.
    const EVENING: u64 = 20_815 * DAY + 3_600;

    fn names(days: &[&str]) -> Vec<String> {
        days.iter().map(|d| (*d).to_owned()).collect()
    }

    /// What a run set aside stays the full days, whatever its folder's local date is in UTC.
    #[test]
    fn a_folder_is_kept_its_full_days_from_the_run_that_made_it() {
        for keep in [1, 30] {
            let mut a = Ages::default();
            let there = names(&["2026-12-27"]);
            a.written("2026-12-27");
            assert!(a.run_ended(EVENING));
            for n in 0..u64::from(keep) {
                assert!(a.run_ended(EVENING + n * DAY));
                assert!(a.old(&there, keep).is_empty(), "{keep}: after {n} days");
            }
            assert!(a.run_ended(EVENING + u64::from(keep) * DAY - 1));
            assert!(a.old(&there, keep).is_empty(), "{keep}: a second early");
            assert!(a.run_ended(EVENING + u64::from(keep) * DAY));
            assert_eq!(a.old(&there, keep), there, "{keep}");
        }
    }

    /// A second run of the same day, or one that ends days after it began, sets files aside
    /// in a folder that was known already.
    #[test]
    fn a_folder_written_into_again_begins_again() {
        let there = names(&["2026-12-27"]);
        let mut a = Ages::default();
        a.run_ended(EVENING);
        assert!(a.old(&there, 1).is_empty());
        assert!(a.written("2026-12-27") && !a.written("2026-12-27"));
        assert!(a.run_ended(EVENING + 3 * DAY));
        assert!(a.old(&there, 1).is_empty());
        a.run_ended(EVENING + 4 * DAY);
        assert_eq!(a.old(&there, 1), there);
    }

    /// A clock far ahead makes nothing old, at its first run and at every later one; nor does
    /// one that comes back.
    #[test]
    fn a_clock_that_jumps_makes_nothing_old() {
        let there = names(&["2026-12-20"]);
        for ahead in [45 * DAY, 3_650 * DAY] {
            let mut a = Ages::default();
            a.run_ended(EVENING);
            assert!(a.old(&there, 30).is_empty());
            assert!(!a.run_ended(EVENING + ahead));
            assert!(a.old(&there, 30).is_empty());
            assert!(a.run_ended(EVENING + ahead + DAY));
            assert!(a.old(&there, 30).is_empty());
            assert!(!a.run_ended(EVENING + 2 * DAY));
            assert!(a.old(&there, 30).is_empty());
            assert_eq!(a.counted, DAY);
        }
    }

    #[test]
    fn it_is_kept_and_read_back() {
        let mut a = Ages::of(&["2026-12-20"], 3);
        a.old(&names(&["2026-12-20", "2026-12-21"]), 30);
        assert_eq!(Ages::read(&a.json()), a);
        assert_eq!(Ages::read(&Value::Null), Ages::default());
        // A folder noted later than what was counted: as one found now.
        let odd = json!({"seen": 5, "counted": 7, "days": {"2026-12-20": 9, "2026-12-21": "x"}});
        let mut a = Ages::read(&odd);
        assert!(a.old(&names(&["2026-12-20", "2026-12-21"]), 1).is_empty());
        assert_eq!(a.json()["days"], json!({"2026-12-20": 7, "2026-12-21": 7}));
    }
}
