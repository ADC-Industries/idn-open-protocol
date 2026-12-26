//! The listened-to log (off by default; [`LibraryServer::set_listened`](crate::server::LibraryServer::set_listened)):
//! each play link made and each fetch begun of an item, by whom (the caller the library
//! knows: the machine it came from and its token's user), when, which item and how, one
//! JSON line each in the library's [`META_DIR`] ([`FILE`]), kept for its days. Read per
//! item and per time range, a page at a time ([`Log::read`]): a small index in memory
//! (where every [`MARK_EVERY`]th line starts) lets a read begin near the first entry it
//! wants rather than at the top of a file that grows by a line per play. An entry's fields,
//! a read and its answer are [`idn_common::listened`]'s, IDN Voice's too.

use crate::META_DIR;
use crate::server::Caller;
pub use idn_common::listened::{Listened, ListenedPage, ListenedPick};
use idn_common::sync::LockOk as _;
use serde_json::json;
use std::io::{BufRead as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The log's file in the library's [`META_DIR`].
pub const FILE: &str = "listened.jsonl";
/// Days an entry is kept unless the library says otherwise.
pub const KEEP_DAYS: u32 = 365;
/// How often entries past their days are let go of, at most.
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Entries between two marks of the index in memory: a read starts at most this many
/// lines before the first it wants.
pub const MARK_EVERY: u64 = 512;

/// Where entries start in the log's file: built by one read of it, then kept as lines are
/// written; built again when the file isn't as long as it says (written again by a prune,
/// changed by something else).
#[derive(Default)]
struct Seek {
    built: bool,
    /// Every [`MARK_EVERY`]th entry: where its line starts, its number and its time.
    marks: Vec<(u64, u64, u64)>,
    /// The entries indexed, the file's length then, the last entry's time.
    entries: u64,
    len: u64,
    last_at: u64,
    /// Every entry's time at or after the one before (the clock never set back): a read
    /// may then skip by time too, and stop past its range.
    at_sorted: bool,
}

impl Seek {
    /// Entry `seq` at `at`, its line starting at `offset` and `n` bytes long, indexed.
    fn add(&mut self, offset: u64, n: u64, seq: u64, at: u64) {
        if self.entries.is_multiple_of(MARK_EVERY) {
            self.marks.push((offset, seq, at));
        }
        if self.entries > 0 && at < self.last_at {
            self.at_sorted = false;
        }
        self.entries += 1;
        self.last_at = at;
        self.len = offset + n;
    }

    /// Built from the file at `path` (none: empty).
    fn build(path: &Path) -> Seek {
        let mut s = Seek {
            built: true,
            at_sorted: true,
            ..Seek::default()
        };
        let Ok(f) = std::fs::File::open(path) else {
            return s;
        };
        let mut r = std::io::BufReader::new(f);
        let (mut offset, mut line) = (0u64, Vec::new());
        loop {
            line.clear();
            let n = match r.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(n) => n as u64,
            };
            match entry(&line) {
                Some(e) => s.add(offset, n, e.seq, e.at),
                None => s.len = offset + n,
            }
            offset += n;
        }
        s.len = offset;
        s
    }

    /// The last entry's number (0: none).
    fn last_seq(&self, path: &Path) -> u64 {
        // (After the last mark: read from there.)
        let Some(&(from, seq, _)) = self.marks.last() else {
            return 0;
        };
        lines_from(path, from)
            .map_while(Result::ok)
            .map(|e| e.seq)
            .fold(seq, u64::max)
    }

    /// Where a read of the entries after `after` from time `from` may start: the last
    /// mark before which none is wanted.
    fn start(&self, after: u64, from: u64) -> u64 {
        let i = self.marks.partition_point(|&(_, seq, at)| {
            seq <= after.saturating_add(1) || (self.at_sorted && at < from)
        });
        i.checked_sub(1).map_or(0, |i| self.marks[i].0)
    }
}

/// Line `l` as an entry, when it is one.
fn entry(l: &[u8]) -> Option<Listened> {
    serde_json::from_slice(l.trim_ascii_end()).ok()
}

/// The log's state: on or off, its days, the last entry's number.
pub(crate) struct Log {
    on: AtomicBool,
    keep_days: AtomicU32,
    /// Held while the file is written or read.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The last entry's number (`None`: not read from the file yet).
    last: Option<u64>,
    /// When entries were last let go of.
    pruned: Option<Instant>,
    seek: Seek,
    /// Why entries can't be written now (`None`: they can), said once.
    failing: Option<String>,
}

impl State {
    /// The index, built again when the file at `path` isn't as it says.
    fn seek(&mut self, path: &Path) -> &Seek {
        let len = std::fs::metadata(path).map_or(0, |m| m.len());
        if !self.seek.built || self.seek.len != len {
            self.seek = Seek::build(path);
        }
        &self.seek
    }
}

impl Default for Log {
    fn default() -> Log {
        Log {
            on: AtomicBool::new(false),
            keep_days: AtomicU32::new(KEEP_DAYS),
            state: Mutex::new(State::default()),
        }
    }
}

fn file(dir: &Path) -> PathBuf {
    dir.join(META_DIR).join(FILE)
}

/// The entries of the log's file from byte `offset` (a line's start), as they are (lines
/// that aren't one left out, whatever bytes they hold), read as they are asked for; an error
/// once the file can't be read on. (One damaged byte hid every entry after it, and the next
/// prune removed them.)
fn lines_from(path: &Path, offset: u64) -> impl Iterator<Item = std::io::Result<Listened>> + use<> {
    let r = std::fs::File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(offset))?;
        Ok(std::io::BufReader::new(f))
    });
    let (lines, failed) = match r {
        Ok(r) => (Some(r.split(b'\n')), None),
        Err(e) => (None, Some(Err(e))),
    };
    lines
        .into_iter()
        .flatten()
        .filter_map(|l| l.map(|l| entry(&l)).transpose())
        .chain(failed)
}

/// All the entries of the log's file; an error when it can't be read to its end.
fn entries(dir: &Path) -> std::io::Result<Vec<Listened>> {
    lines_from(&file(dir), 0).collect()
}

impl Log {
    pub(crate) fn on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    pub(crate) fn set(&self, on: bool, keep_days: u32) {
        self.on.store(on, Ordering::Relaxed);
        self.keep_days.store(keep_days, Ordering::Relaxed);
    }

    /// `who` played or fetched item `id` (`how`) now: a line written, while the log is on.
    pub(crate) fn record(&self, dir: &Path, who: &Caller, id: &str, how: &str) {
        if !self.on() {
            return;
        }
        let path = file(dir);
        let mut st = self.state.lock_ok();
        let offset = st.seek(&path).len;
        let last = match st.last {
            Some(n) => n,
            None => st.seek.last_seq(&path),
        };
        let seq = last + 1;
        let at = idn_common::epoch::secs();
        let line = json!(Listened {
            seq,
            at,
            id: id.to_owned(),
            user: who.user.clone(),
            machine: who.machine.clone(),
            how: how.to_owned(),
            ms: None,
        })
        .to_string();
        let wrote = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| writeln!(f, "{line}"));
        match wrote {
            Ok(()) => {
                st.last = Some(seq);
                st.seek.add(offset, line.len() as u64 + 1, seq, at);
                st.failing = None;
            }
            // (Its entry is lost. Said once while it stays so: with the library's disk away,
            // each play said it again.)
            Err(e) => {
                // (A number read from a file that isn't there is not kept: the numbers
                // would begin again once it is back.)
                // (Part of a line may be there: the index built again at its next use.)
                st.seek.built = false;
                let why = e.to_string();
                if st.failing.as_ref() != Some(&why) {
                    idn_open_protocol::log::log(&format!("library: the listened-to log: {why}"));
                    st.failing = Some(why);
                }
            }
        }
        drop(st);
        // (At most once a day: with no archive worker to do it, entries past their days
        // go here.)
        self.prune(dir);
    }

    /// The page of entries `pick` asks for (its `id` an item's own).
    pub(crate) fn read(&self, dir: &Path, pick: &ListenedPick) -> ListenedPage {
        let path = file(dir);
        // (Read under the hold: never half a line being written.)
        let mut st = self.state.lock_ok();
        let seek = st.seek(&path);
        let (start, sorted) = (seek.start(pick.after, pick.from), seek.at_sorted);
        let mut page = ListenedPage::new(self.on());
        for e in lines_from(&path, start).map_while(Result::ok) {
            // (Times in order: none after one past the range is in it.)
            if (sorted && e.at > pick.to) || !page.take(pick, e) {
                break;
            }
        }
        page
    }

    /// Entries past their days let go of (the file written again), at most once a day.
    pub(crate) fn prune(&self, dir: &Path) {
        let mut st = self.state.lock_ok();
        if st.pruned.is_some_and(|t| t.elapsed() < PRUNE_EVERY) {
            return;
        }
        st.pruned = Some(Instant::now());
        let path = file(dir);
        if !path.is_file() {
            return;
        }
        let keep = u64::from(self.keep_days.load(Ordering::Relaxed)) * 86_400;
        let old = idn_common::epoch::secs().saturating_sub(keep);
        let all = match entries(dir) {
            Ok(all) => all,
            // (Not written again from the part that could be read.)
            Err(e) => {
                idn_open_protocol::log::log(&format!("library: the listened-to log: {e}"));
                return;
            }
        };
        if all.iter().all(|e| e.at >= old) {
            return;
        }
        if st.last.is_none() {
            st.last = Some(all.iter().map(|e| e.seq).max().unwrap_or(0));
        }
        let mut text = String::new();
        for e in all.iter().filter(|e| e.at >= old) {
            text.push_str(&json!(e).to_string());
            text.push('\n');
        }
        if let Err(e) = idn_common::fsutil::write_atomic(&path, text.as_bytes()) {
            idn_open_protocol::log::log(&format!("library: the listened-to log: {e}"));
        }
        st.seek = Seek::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the library's disk away its entries are lost, said once; back, the numbers go
    /// on, also in a run that began while it was away.
    #[test]
    fn a_disk_away_is_said_once_and_the_numbers_go_on() {
        let base = idn_common::testing::TempDir::new("lib-listened-away");
        let (dir, away) = (base.join("library"), base.join("away"));
        std::fs::create_dir_all(dir.join(META_DIR)).unwrap();
        let who = Caller::default();
        let (log, later) = (Log::default(), Log::default());
        for l in [&log, &later] {
            l.set(true, KEEP_DAYS);
        }
        log.record(&dir, &who, "a", "link");
        std::fs::rename(&dir, &away).unwrap();
        std::fs::create_dir(&dir).unwrap();
        for l in [&log, &later] {
            l.record(&dir, &who, "b", "link");
            let said = l.state.lock_ok().failing.clone();
            assert!(said.is_some());
            l.record(&dir, &who, "c", "link");
            assert_eq!(l.state.lock_ok().failing, said, "the same: not news");
        }
        std::fs::remove_dir(&dir).unwrap();
        std::fs::rename(&away, &dir).unwrap();
        log.record(&dir, &who, "d", "link");
        later.record(&dir, &who, "e", "link");
        let kept: Vec<(u64, String)> = entries(&dir)
            .unwrap()
            .into_iter()
            .map(|e| (e.seq, e.id))
            .collect();
        assert_eq!(kept, [(1, "a".into()), (2, "d".into()), (3, "e".into())]);
        assert!(log.state.lock_ok().failing.is_none());
    }

    /// A damaged byte in the log hides its own line only, and a prune keeps what comes after
    /// it.
    #[test]
    fn a_damaged_line_hides_no_other() {
        let base = idn_common::testing::TempDir::new("lib-listened-damaged");
        std::fs::create_dir_all(base.join(META_DIR)).unwrap();
        let log = Log::default();
        log.set(true, 1);
        let now = idn_common::epoch::secs();
        let line = |seq: u64, at: u64| {
            let e = Listened {
                seq,
                at,
                id: "a".into(),
                user: String::new(),
                machine: String::new(),
                how: "link".into(),
                ms: None,
            };
            format!("{}\n", json!(e)).into_bytes()
        };
        let mut b = line(1, now - 3 * 86_400);
        b.extend_from_slice(b"\xff\xfe damaged\n");
        b.extend(line(3, now));
        std::fs::write(file(&base), b).unwrap();
        let seqs = || -> Vec<u64> { entries(&base).unwrap().iter().map(|e| e.seq).collect() };
        assert_eq!(seqs(), [1, 3]);
        log.prune(&base);
        assert_eq!(seqs(), [3]);
        log.record(&base, &Caller::default(), "b", "link");
        assert_eq!(seqs(), [3, 4]);
    }

    /// Reads through the index give what a read of the whole file gives: pages after any
    /// entry, one item's; a file written again under it is indexed again.
    #[test]
    fn reads_through_the_index_match_the_whole_file() {
        let base = idn_common::testing::TempDir::new("lib-listened-index");
        let dir = base.join("library");
        std::fs::create_dir_all(dir.join(META_DIR)).unwrap();
        let log = Log::default();
        log.set(true, KEEP_DAYS);
        let who = Caller {
            machine: "BOOTH".into(),
            fingerprint: String::new(),
            user: String::new(),
            role: "operator".into(),
        };
        let n = MARK_EVERY * 3 + 7;
        for i in 0..n {
            log.record(&dir, &who, if i % 3 == 0 { "a" } else { "b" }, "link");
        }
        let all = entries(&dir).unwrap();
        assert_eq!(all.len() as u64, n);
        let read = |id: Option<&str>, from: u64, after: u64, limit: usize| {
            log.read(
                &dir,
                &ListenedPick {
                    id: id.map(str::to_owned),
                    from,
                    after,
                    limit,
                    ..ListenedPick::default()
                },
            )
        };
        for after in [
            0,
            1,
            MARK_EVERY - 1,
            MARK_EVERY,
            MARK_EVERY + 1,
            2 * MARK_EVERY + 5,
            n - 1,
            n,
        ] {
            let v = read(None, 0, after, 100);
            let want: Vec<u64> = all
                .iter()
                .map(|e| e.seq)
                .filter(|s| *s > after)
                .take(100)
                .collect();
            let got: Vec<u64> = v.entries.iter().map(|e| e.seq).collect();
            assert_eq!(got, want, "after {after}");
        }
        let a = read(Some("a"), 0, MARK_EVERY, 1000).entries;
        assert_eq!(a.len() as u64, (n - MARK_EVERY).div_ceil(3));
        assert!(a.iter().all(|e| e.id == "a"));
        let now = idn_common::epoch::secs();
        assert!(read(None, now + 3600, 0, 10).is_empty());

        // Written again from outside: indexed again.
        let text: String = all
            .iter()
            .skip(10)
            .map(|e| json!(e).to_string() + "\n")
            .collect();
        std::fs::write(file(&dir), text).unwrap();
        assert_eq!(read(None, 0, 0, 5).entries[0].seq, 11);
        log.record(&dir, &who, "a", "fetch");
        assert_eq!(entries(&dir).unwrap().last().unwrap().seq, n + 1);
        assert_eq!(read(None, 0, n, 5).entries[0].how, "fetch");
    }
}
