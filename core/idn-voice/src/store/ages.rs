//! How long Voice's records have been there ([`Ages`]), counted at the retention's own looks
//! and not told by the records' times alone: a clock far ahead made every record old at once,
//! and what was recorded while the clock was far behind was old once it was put right.
//!
//! The time between two looks is counted when it isn't below zero and at most
//! [`GAP_RUNNING_S`], or [`GAP_STOPPED_S`] over a time Voice was stopped; a longer one may be a
//! clock that jumped, and counts nothing. Every record has a number, given in order: about
//! once a day the next numbers are noted ([`Mark`]), so what has a lower one than a mark's has
//! been there at least as long as was counted since the mark.

use super::*;

/// The longest time believed between two looks of one run of Voice (it looks every hour),
/// seconds: a machine that sleeps at night still counts all of it.
const GAP_RUNNING_S: u64 = 86_400;
/// ... and from the last look before a stop to the first after the start: a machine that is
/// on one day a week still counts all of it.
const GAP_STOPPED_S: u64 = 8 * 86_400;
/// The time counted between two marks.
const MARK_S: u64 = 86_400;
/// Marks are kept for this many days at least, however soon the site's records go: with a
/// longer retention set later, what is older than the first of them waits longer.
const MARKS_DAYS: u32 = 400;
/// Where they are kept, in `meta`.
const KEY: &str = "ages";

/// For each kind of record, the first number that isn't meant: those below it are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Numbers {
    pub(crate) messages: u64,
    pub(crate) transmissions: u64,
    pub(crate) sos: u64,
    pub(crate) notes: u64,
    pub(crate) listened: u64,
}

impl Numbers {
    /// Every record.
    pub(crate) const ALL: Numbers = Numbers {
        messages: u64::MAX,
        transmissions: u64::MAX,
        sos: u64::MAX,
        notes: u64::MAX,
        listened: u64::MAX,
    };
}

/// The next numbers at one look.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    /// What was counted then, seconds.
    at: u64,
    next: Numbers,
}

/// A day's folder of files set aside, as the looks found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Aside {
    /// What was counted when it was first found with this many files.
    at: u64,
    files: u64,
}

/// What the looks counted, kept between runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Ages {
    /// The clock at the last look (Unix seconds; 0 none yet).
    seen: u64,
    /// The seconds counted until then.
    counted: u64,
    /// Oldest first.
    marks: Vec<Mark>,
    /// The folders of files set aside, by their day's name.
    aside: BTreeMap<String, Aside>,
}

impl Ages {
    /// A look at `now` (Unix seconds), `running`: not the first since Voice's start; `next`
    /// the numbers given next. `false`: the time since the last look isn't counted.
    fn looked(&mut self, now: u64, running: bool, next: Numbers) -> bool {
        let last = std::mem::replace(&mut self.seen, now);
        let most = if running {
            GAP_RUNNING_S
        } else {
            GAP_STOPPED_S
        };
        let believed = match now.checked_sub(last) {
            _ if last == 0 => true,
            Some(gap) if gap <= most => {
                self.counted = self.counted.saturating_add(gap);
                true
            }
            _ => false,
        };
        let due = |m: &Mark| self.counted.saturating_sub(m.at) >= MARK_S;
        if self.marks.last().is_none_or(due) {
            self.marks.push(Mark {
                at: self.counted,
                next,
            });
        }
        believed
    }

    /// Whether what was noted at `at` is `keep_days` old.
    fn is_old(&self, at: u64, keep_days: u32) -> bool {
        // (Never from a time to come: a damaged record.)
        self.counted.saturating_sub(at) >= u64::from(keep_days) * 86_400
    }

    /// The marks no retention of `keep_days` (or [`MARKS_DAYS`]) needs are let go.
    fn trim(&mut self, keep_days: u32) {
        let keep = keep_days.max(MARKS_DAYS);
        let old = self.marks.iter().filter(|m| self.is_old(m.at, keep));
        // (The newest of the old ones is the one asked for.)
        let needless = old.count().saturating_sub(1);
        self.marks.drain(..needless);
    }

    /// The folders of files set aside that are there now, each with its number of files. The
    /// age of one not known yet, or with more files than before, begins now.
    fn aside_now(&mut self, there: &[(String, u64)]) {
        self.aside
            .retain(|day, _| there.iter().any(|(d, _)| d == day));
        for (day, files) in there {
            let at = self.counted;
            let known = self
                .aside
                .entry(day.clone())
                .or_insert(Aside { at, files: *files });
            if *files > known.files {
                known.at = at;
            }
            known.files = *files;
        }
    }

    /// The records that have been there `keep_days` or longer.
    pub(crate) fn older_than(&self, keep_days: u32) -> Numbers {
        let old = |m: &&Mark| self.is_old(m.at, keep_days);
        self.marks
            .iter()
            .rev()
            .find(old)
            .map_or(Numbers::default(), |m| m.next)
    }

    /// Whether the folder of files set aside on `day` has been as it is for `keep_days` or
    /// longer.
    pub(crate) fn aside_older_than(&self, day: &str, keep_days: u32) -> bool {
        self.aside
            .get(day)
            .is_some_and(|a| self.is_old(a.at, keep_days))
    }
}

impl Store {
    /// The retention's look at the clock (`now_ms`), with the folders of files set aside
    /// (`aside`: day and number of files): the ages of what is kept as they are now, and
    /// whether the time since the last look was counted. `keep_days`: the longest the site
    /// keeps anything.
    pub(crate) fn look_at_ages(
        &self,
        now_ms: i64,
        keep_days: u32,
        aside: &[(String, u64)],
    ) -> io::Result<(Ages, bool)> {
        let now = now_ms.max(0) as u64 / 1000;
        let running = self.looked.load(Ordering::Relaxed);
        let looked = self.kv.write(|w| {
            let next = self.next_numbers(w)?;
            // (None, or damaged: not known. The ages begin again.)
            let mut ages: Ages = w
                .get(META, KEY)?
                .and_then(|v| serde_json::from_slice(&v).ok())
                .unwrap_or_default();
            let counted = ages.looked(now, running, next);
            ages.trim(keep_days);
            ages.aside_now(aside);
            let v = serde_json::to_vec(&ages).map_err(db_err)?;
            w.insert(META, KEY, v.as_slice())?;
            Ok((ages, counted))
        })?;
        self.looked.store(true, Ordering::Relaxed);
        Ok(looked)
    }

    /// The numbers given next.
    fn next_numbers(&self, r: &idn_store::Read<'_>) -> io::Result<Numbers> {
        Ok(Numbers {
            messages: self.next_message.load(Ordering::Relaxed),
            transmissions: self.next_transmission.load(Ordering::Relaxed),
            sos: self.next_sos.load(Ordering::Relaxed),
            notes: meta_u64(r.get(META, "next_note")?),
            listened: meta_u64(r.get(META, "next_listened")?),
        })
    }

    /// All that was handed in until now has been there for `days`.
    #[cfg(test)]
    pub(crate) fn aged(&self, days: u32) {
        let next = self.kv.read(|r| self.next_numbers(r)).unwrap();
        let ages = Ages {
            seen: crate::hub::now_ms() as u64 / 1000,
            counted: u64::from(days) * 86_400,
            marks: vec![Mark { at: 0, next }],
            aside: BTreeMap::new(),
        };
        let v = serde_json::to_vec(&ages).unwrap();
        self.kv
            .write(|w| w.insert(META, KEY, v.as_slice()))
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;
    const NOW: u64 = 20_815 * DAY;

    fn next(n: u64) -> Numbers {
        Numbers {
            messages: n,
            transmissions: n,
            sos: n,
            notes: n,
            listened: n,
        }
    }

    /// A record is as old as the looks since it was given its number say, a day later at most.
    #[test]
    fn a_record_ages_with_the_looks() {
        let mut a = Ages::default();
        for day in 0..40u64 {
            assert!(a.looked(NOW + day * DAY, true, next(day + 1)));
            // (Those below `day + 1` were there on that day.)
            let old = a.older_than(30).messages;
            assert_eq!(old, (day + 1).saturating_sub(30), "day {day}");
        }
        // One day more, off for a week: counted.
        assert!(a.looked(NOW + 47 * DAY, false, next(41)));
        assert_eq!(a.older_than(30).transmissions, 18);
    }

    /// A clock far ahead makes nothing old, at its first look and at every later one; nor does
    /// one that was far behind and is put right.
    #[test]
    fn a_clock_that_jumps_makes_nothing_old() {
        for off in [2 * DAY, 45 * DAY, 3_650 * DAY] {
            let mut a = Ages::default();
            assert!(a.looked(NOW, false, next(10)));
            assert!(!a.looked(NOW + off, true, next(10)));
            assert!(a.looked(NOW + off + 3_600, true, next(10)));
            assert_eq!(a.older_than(1), Numbers::default());
            assert!(!a.looked(NOW + 7_200, true, next(10)));
            assert_eq!(a.older_than(1), Numbers::default());
            assert_eq!(a.counted, 3_600);
        }
        // Behind at a start, right an hour later.
        let mut a = Ages::default();
        a.looked(NOW, false, next(10));
        assert!(!a.looked(5, false, next(10)));
        assert!(!a.looked(NOW + 3_600, true, next(20)));
        assert_eq!(a.older_than(1), Numbers::default());
    }

    /// The marks a retention may need stay, the others go.
    #[test]
    fn marks_are_kept_as_long_as_they_are_needed() {
        let mut a = Ages::default();
        for day in 0..1_000u64 {
            a.looked(NOW + day * DAY, true, next(day + 1));
            a.trim(30);
        }
        assert_eq!(a.marks.len(), MARKS_DAYS as usize + 1);
        assert_eq!(a.older_than(30).messages, 970);
        assert_eq!(a.older_than(MARKS_DAYS).messages, 600);
        assert_eq!(a.older_than(500), Numbers::default());
    }

    /// A folder of files set aside begins again when more files come into it.
    #[test]
    fn a_folder_set_aside_ages_from_its_last_file() {
        let mut a = Ages::default();
        a.looked(NOW, false, next(1));
        let there = |files| [("1970-01-01".to_owned(), files)];
        a.aside_now(&there(1));
        a.looked(NOW + DAY, true, next(1));
        a.aside_now(&there(1));
        assert!(a.aside_older_than("1970-01-01", 1));
        a.aside_now(&there(2));
        assert!(!a.aside_older_than("1970-01-01", 1));
        a.aside_now(&[]);
        assert!(!a.aside_older_than("1970-01-01", 0), "gone");
    }
}
