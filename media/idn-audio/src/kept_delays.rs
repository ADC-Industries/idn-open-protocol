//! What a program has learned of the ways its network sources' sound takes, kept from one
//! run to the next: a source heard again begins with the delay its path needed, and does
//! not click its way up to it once more.
//!
//! What is kept of a source is the lateness its need rested on
//! ([`idn_sound::delay::Learned::learned`]), when that was seen and when the source was
//! last heard. It is a starting value and no more: it counts as an arrival of then would,
//! so it falls away when it is as old as what is learned is remembered for (a quarter of
//! an hour), and a path that is worse now raises the delay at once. The time the source
//! was not heard for is not counted: it says nothing of the path.
//!
//! The file is small JSON:
//! `{"version": 1, "sources": [{"source", "late_ns", "seen", "heard"}]}`, the two times in
//! seconds since 1970.

use idn_common::fsutil;
use idn_sound::delay::Remembered;
use serde_json::{Value, json};
use std::path::PathBuf;

/// The version of the file's form.
const VERSION: u64 = 1;
/// The longest lateness that is believed of a file, in nanoseconds.
const MOST_LATE_NS: i64 = 5_000_000_000;
/// The longest name of a source that is taken from a file, in bytes.
const MOST_NAME: usize = 1_024;
const SECOND: i64 = 1_000_000_000;

/// How much is remembered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeepSettings {
    /// How long a source that is not heard is remembered, in days. 0: none is.
    pub days: u32,
    /// The most sources; those not heard for the longest go first.
    pub most: usize,
}

impl Default for KeepSettings {
    fn default() -> Self {
        Self {
            days: 30,
            most: 256,
        }
    }
}

/// What is remembered of one source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptDelay {
    /// The transmitter.
    pub source: String,
    /// The lateness its need rested on, in nanoseconds.
    pub late_ns: i64,
    /// When that was seen, and when the source was last heard, in seconds since 1970.
    pub seen_s: u64,
    pub heard_s: u64,
}

impl KeptDelay {
    /// What was `learned` of a source that is silent for `silent_ns` at `now_s` (seconds
    /// since 1970).
    pub fn new(source: &str, learned: Remembered, silent_ns: i64, now_s: u64) -> Self {
        let seconds = |ns: i64| (ns.max(0) / SECOND) as u64;
        let heard_s = now_s.saturating_sub(seconds(silent_ns));
        Self {
            source: source.to_owned(),
            late_ns: learned.late_ns,
            seen_s: heard_s.saturating_sub(seconds(learned.age_ns)),
            heard_s,
        }
    }

    /// What a path begins with: as old as it was when the source was last heard.
    pub fn start(&self) -> Remembered {
        let age_s = self.heard_s.saturating_sub(self.seen_s);
        Remembered {
            late_ns: self.late_ns,
            age_ns: i64::try_from(age_s)
                .unwrap_or(i64::MAX)
                .saturating_mul(SECOND),
        }
    }
}

/// What a file holds. `None`: it is damaged, or of another version. An entry that makes no
/// sense is left out.
pub fn parse(bytes: &[u8]) -> Option<Vec<KeptDelay>> {
    let all: Value = serde_json::from_slice(bytes).ok()?;
    if all["version"].as_u64() != Some(VERSION) {
        return None;
    }
    let one = |v: &Value| {
        Some(KeptDelay {
            source: v["source"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= MOST_NAME)?
                .to_owned(),
            late_ns: v["late_ns"]
                .as_i64()
                .filter(|ns| (0..=MOST_LATE_NS).contains(ns))?,
            seen_s: v["seen"].as_u64()?,
            heard_s: v["heard"].as_u64()?,
        })
    };
    Some(all["sources"].as_array()?.iter().filter_map(one).collect())
}

/// The file that holds `list`.
pub fn to_bytes(list: &[KeptDelay]) -> Vec<u8> {
    let sources: Vec<Value> = list
        .iter()
        .map(|k| {
            json!({"source": k.source, "late_ns": k.late_ns, "seen": k.seen_s,
                   "heard": k.heard_s})
        })
        .collect();
    let all = json!({"version": VERSION, "sources": sources});
    serde_json::to_vec_pretty(&all).unwrap_or_default()
}

/// `old` with what `new` says of the same sources in its place, held to `settings` at
/// `now_s` (seconds since 1970); by name.
pub fn merged(
    old: Vec<KeptDelay>,
    new: Vec<KeptDelay>,
    settings: &KeepSettings,
    now_s: u64,
) -> Vec<KeptDelay> {
    let mut all: std::collections::BTreeMap<String, KeptDelay> = old
        .into_iter()
        .chain(new)
        .map(|k| (k.source.clone(), k))
        .collect();
    let most_s = u64::from(settings.days) * 86_400;
    all.retain(|_, k| settings.days > 0 && now_s.saturating_sub(k.heard_s) <= most_s);
    let mut list: Vec<KeptDelay> = all.into_values().collect();
    list.sort_by_key(|k| std::cmp::Reverse(k.heard_s));
    list.truncate(settings.most);
    list.sort_by(|a, b| a.source.cmp(&b.source));
    list
}

/// A lateness that moved by no more than this is the same, in nanoseconds.
const SAME_NS: i64 = 50_000;
/// So is a time it was seen at that moved by no more than this, in seconds (it is worked
/// out anew each time, from whole seconds).
const SAME_S: u64 = 5;
/// While nothing else changes, when a source was last heard is written again after this
/// long, in seconds.
const HEARD_S: u64 = 600;

/// Whether `now` says something that `written`, the file as it is, does not. (That a
/// source goes on being heard is no news for a while: nothing is written for it alone.)
pub fn changed(written: &[KeptDelay], now: &[KeptDelay]) -> bool {
    written.len() != now.len()
        || written.iter().zip(now).any(|(a, b)| {
            a.source != b.source
                || (a.late_ns - b.late_ns).abs() > SAME_NS
                || a.seen_s.abs_diff(b.seen_s) > SAME_S
                || a.heard_s.abs_diff(b.heard_s) > HEARD_S
        })
}

/// What a receiver keeps of its sources, in a file of its own in the state folder
/// (`audio/delays/NAME.json`). Reads and writes it: not for a sound thread.
#[derive(Debug)]
pub struct KeptFile {
    /// `None`: nothing is kept (a name that makes no file name, or a file that is there
    /// and can't be read: it isn't written over).
    path: Option<PathBuf>,
    settings: KeepSettings,
    list: Vec<KeptDelay>,
    /// As the file has it.
    written: Vec<KeptDelay>,
}

impl KeptFile {
    /// What the receiver `name` has kept, at `now_s` (seconds since 1970).
    pub fn open(name: &str, settings: KeepSettings, now_s: u64) -> Self {
        let path = fsutil::to_safe_name(name, 120).map(|name| {
            idn_common::paths::program_dir("audio")
                .join("delays")
                .join(format!("{name}.json"))
        });
        Self::at(path, settings, now_s)
    }

    fn at(path: Option<PathBuf>, settings: KeepSettings, now_s: u64) -> Self {
        let say = |why: &str| {
            idn_open_protocol::log::log(&format!("audio: what sources' delays were: {why}"));
        };
        let read = match &path {
            Some(path) => fsutil::read_or_busy(path, say, parse),
            None => Ok(None),
        };
        let (path, written) = match read {
            Ok(list) => (path, list.unwrap_or_default()),
            Err(_) => (None, Vec::new()),
        };
        Self {
            path,
            settings,
            list: merged(written.clone(), Vec::new(), &settings, now_s),
            written,
        }
    }

    /// What is remembered now.
    pub fn list(&self) -> &[KeptDelay] {
        &self.list
    }

    /// Takes in what was `learned` by `now_s` (seconds since 1970), and writes the file
    /// when that changes it; when `at_end`, for the least change.
    pub fn note(
        &mut self,
        learned: Vec<KeptDelay>,
        now_s: u64,
        at_end: bool,
    ) -> std::io::Result<()> {
        let old = std::mem::take(&mut self.list);
        self.list = merged(old, learned, &self.settings, now_s);
        let Some(path) = &self.path else {
            return Ok(());
        };
        if !changed(&self.written, &self.list) && !(at_end && self.written != self.list) {
            return Ok(());
        }
        fsutil::write(path, to_bytes(&self.list))?;
        self.written = self.list.clone();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;
    const NOW: u64 = 20_000 * DAY;

    fn kept(source: &str, late_ms: i64, heard_s: u64) -> KeptDelay {
        KeptDelay {
            source: source.into(),
            late_ns: late_ms * 1_000_000,
            seen_s: heard_s - 60,
            heard_s,
        }
    }

    /// What was learned comes back out of the file as it went in, as old as it was when
    /// the source was last heard, however long ago that is.
    #[test]
    fn what_was_learned_comes_back_from_the_file() {
        let learned = Remembered {
            late_ns: 34_000_000,
            age_ns: 200 * SECOND,
        };
        let one = KeptDelay::new("HOST (mic \"1\")", learned, 7 * SECOND, NOW);
        assert_eq!((one.heard_s, one.seen_s), (NOW - 7, NOW - 207));
        let list = vec![one, kept("STAGE (Box)", 2, NOW)];
        let back = parse(&to_bytes(&list)).expect("its own file");
        assert_eq!(back, list);
        assert_eq!(back[0].start(), learned);
        assert_eq!(parse(&to_bytes(&[])), Some(Vec::new()));
    }

    /// A damaged file, or one of another version, is none; an entry that makes no sense
    /// is left out and the others stay.
    #[test]
    fn a_damaged_file_is_none_and_a_bad_entry_is_left_out() {
        let good = to_bytes(&[kept("A", 5, NOW)]);
        assert_eq!(parse(b""), None);
        assert_eq!(parse(&good[..good.len() / 2]), None);
        assert_eq!(parse(b"[1, 2]"), None);
        assert_eq!(parse(br#"{"version": 2, "sources": []}"#), None);
        assert_eq!(parse(br#"{"version": 1, "sources": 3}"#), None);
        let odd = br#"{"version": 1, "sources": [
            {"source": "A", "late_ns": -1, "seen": 1, "heard": 2},
            {"source": "B", "late_ns": 9223372036854775807, "seen": 1, "heard": 2},
            {"source": "", "late_ns": 1, "seen": 1, "heard": 2},
            {"source": "C", "late_ns": 1.5, "seen": 1, "heard": 2},
            {"source": "D", "late_ns": 1},
            7,
            {"source": "E", "late_ns": 9, "seen": 5, "heard": 2}
        ]}"#;
        let list = parse(odd).expect("its form is right");
        assert_eq!(list.len(), 1);
        // (Seen after it was heard: not older than new.)
        assert_eq!((list[0].source.as_str(), list[0].start().age_ns), ("E", 0));
    }

    /// The newer word on a source counts; one not heard for too long goes, and of too
    /// many those not heard for the longest.
    #[test]
    fn sources_not_heard_for_long_and_too_many_go() {
        let settings = KeepSettings::default();
        let old = vec![
            kept("A", 5, NOW - 30 * DAY),
            kept("B", 5, NOW - 30 * DAY - 1),
            kept("C", 5, NOW - DAY),
        ];
        let list = merged(old.clone(), vec![kept("C", 9, NOW)], &settings, NOW);
        assert_eq!(list, [kept("A", 5, NOW - 30 * DAY), kept("C", 9, NOW)]);
        let none = KeepSettings {
            days: 0,
            ..settings
        };
        assert!(merged(old, vec![kept("C", 9, NOW)], &none, NOW).is_empty());
        // (Written by a clock that was ahead: kept.)
        let ahead = vec![kept("A", 5, NOW + DAY)];
        assert_eq!(merged(ahead.clone(), Vec::new(), &settings, NOW), ahead);
        let many = (0..300)
            .map(|i| kept(&format!("S{i:03}"), 5, NOW - i))
            .collect();
        let list = merged(many, Vec::new(), &settings, NOW);
        assert_eq!(list.len(), 256);
        assert!(list.iter().all(|k| k.heard_s > NOW - 256));
        assert!(list.is_sorted_by(|a, b| a.source < b.source));
    }

    /// A source that goes on as it was is not written again each time; one that needs
    /// another delay, comes or goes is.
    #[test]
    fn only_what_is_news_is_written() {
        let written = [kept("A", 5, NOW)];
        let mut now = written.clone();
        now[0].heard_s += 60;
        now[0].seen_s += 1;
        assert!(!changed(&written, &now));
        now[0].heard_s = NOW + 601;
        assert!(changed(&written, &now), "heard for long since");
        assert!(changed(&written, &[kept("A", 6, NOW)]));
        assert!(changed(&written, &[kept("B", 5, NOW)]));
        assert!(changed(&written, &[]));
    }

    /// One run's delays are there for the next; a file that can't be read is neither
    /// taken nor written over.
    #[test]
    fn a_receivers_file_is_there_for_the_next_run() {
        let dir = idn_common::testing::TempDir::new("kept-delays");
        let path = dir.join("delays/Speakers.json");
        let open = || KeptFile::at(Some(path.clone()), KeepSettings::default(), NOW);
        let mut first = open();
        assert!(first.list().is_empty());
        first.note(Vec::new(), NOW, true).unwrap();
        assert!(!path.exists(), "nothing to say yet");
        first.note(vec![kept("A", 5, NOW)], NOW, false).unwrap();
        first
            .note(vec![kept("A", 5, NOW + 3)], NOW + 3, false)
            .unwrap();
        assert_eq!(open().list(), [kept("A", 5, NOW)], "no news");
        first.note(Vec::new(), NOW + 3, true).unwrap();
        assert_eq!(open().list(), [kept("A", 5, NOW + 3)], "all at the end");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        let mut unread = open();
        unread.note(vec![kept("B", 5, NOW)], NOW, true).unwrap();
        assert_eq!(unread.list(), [kept("B", 5, NOW)], "for this run");
        assert!(path.is_dir());
    }
}
