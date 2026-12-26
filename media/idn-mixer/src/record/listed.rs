//! The recordings of a folder as they are listed. A finished recording's entry is kept and
//! made again only when a file of its folder changed (each listing opened every track of
//! every recording: seconds, with many of them on a network folder).

use super::{Session, has_peaks, markers, moves};
use idn_common::sync::LockOk as _;
use idn_library::recording::{NamedFiles, RecordingFolder};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// An entry isn't kept while a file of its folder changed this lately: a further change
/// within the same tick of the file system's clock (two seconds on some) wouldn't show.
const SETTLED: Duration = Duration::from_secs(3);

/// A folder's file as a change shows in it: its name, bytes and time.
type Seen = (OsString, u64, SystemTime);

/// The entries kept, by recording folder, with its files as they were.
static KEPT: Mutex<BTreeMap<PathBuf, (Vec<Seen>, Value)>> = Mutex::new(BTreeMap::new());

/// The files directly in `dir` (`None`: not known, so nothing is kept).
fn files_of(dir: &Path) -> Option<Vec<Seen>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).ok()? {
        let e = e.ok()?;
        let m = e.metadata().ok()?;
        out.push((e.file_name(), m.len(), m.modified().ok()?));
    }
    out.sort();
    Some(out)
}

/// Whether nothing in `files` changed lately, by this machine's clock.
fn settled(files: &[Seen]) -> bool {
    files
        .iter()
        .all(|(_, _, at)| at.elapsed().is_ok_and(|d| d >= SETTLED))
}

/// The recordings under `root`, newest first, each with its folder's time (to be listed
/// with another place's).
pub fn recordings_by_time(root: &Path) -> Vec<(SystemTime, Value)> {
    let mut there = BTreeSet::new();
    let mut list: Vec<(SystemTime, Value)> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| {
            let dir = e.path();
            there.insert(dir.clone());
            let modified = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, entry(&dir)?))
        })
        .collect();
    // (Those gone are not kept.)
    KEPT.lock_ok()
        .retain(|d, _| d.parent() != Some(root) || there.contains(d));
    list.sort_by_key(|x| std::cmp::Reverse(x.0));
    list
}

/// The recording in `dir` as it is listed, the entry kept while its files are the same;
/// `None`: not a recording.
fn entry(dir: &Path) -> Option<Value> {
    // (One being made, or left unfinished, changes with time alone.)
    let files = RecordingFolder::new(dir)
        .finished()
        .then(|| files_of(dir))
        .flatten();
    if let Some(files) = &files
        && let Some((_, v)) = KEPT.lock_ok().get(dir).filter(|(f, _)| f == files)
    {
        return Some(v.clone());
    }
    let v = look(dir)?;
    // (Its files looked at before it was: a change meanwhile shows at the next listing.)
    if let Some(files) = files.filter(|f| settled(f)) {
        KEPT.lock_ok().insert(dir.to_owned(), (files, v.clone()));
    }
    Some(v)
}

/// [`entry`], read from the folder.
fn look(dir: &Path) -> Option<Value> {
    let facts = idn_library::recording::facts(dir);
    let growing = facts["growing"] == true;
    let (tracks, seconds) = match Session::open(dir) {
        Ok(s) => (s.labels(), s.frames as f64 / s.rate.max(1) as f64),
        // One being made, its files not yet read as a finished one's are: listed by its
        // manifest, as long as its files say so far.
        Err(_) if growing => (
            facts["tracks"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|t| t["name"].as_str().unwrap_or("").to_owned())
                .collect(),
            facts["seconds"].as_f64().unwrap_or(0.0),
        ),
        Err(_) => return None,
    };
    Some(json!({
        "name": dir.file_name().unwrap_or_default().to_string_lossy(),
        "seconds": seconds,
        "tracks": tracks,
        "channels": facts["tracks"],
        "growing": growing,
        "bytes": facts["bytes"],
        "format": facts["format"],
        "start": facts["start"],
        // The site time of its first sample, when the desk had the site clock.
        "start_site_ns": facts["start_site_ns"],
        "markers": markers::listing(dir),
        "peaks": has_peaks(dir),
        "moves": dir.join(moves::FILE).is_file(),
        "mixes": NamedFiles::Mix.listing(dir, None),
        "edits": NamedFiles::Edit.listing(dir, None),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Format, wav_out};
    use std::fs::File;

    /// Every file of `dir` changed `ago` before now.
    fn aged(dir: &Path, ago: Duration) {
        for e in std::fs::read_dir(dir).unwrap() {
            let f = File::options().write(true).open(e.unwrap().path()).unwrap();
            f.set_modified(SystemTime::now() - ago).unwrap();
        }
    }

    /// An entry is kept while its folder's files are the same, and made again when one
    /// changed, came or went; one changed just now isn't kept; a recording gone is
    /// forgotten.
    #[test]
    fn an_entry_is_kept_until_its_files_change() {
        let root = idn_common::testing::TempDir::new("mixer-listed");
        let dir = root.join("Take");
        std::fs::create_dir_all(&dir).unwrap();
        let mut w = wav_out(&dir.join("a.wav"), 48_000, Format::Float32).unwrap();
        w.write(&[0.0; 4800]).unwrap();
        w.sync().unwrap();
        drop(w);
        let kept = || KEPT.lock_ok().contains_key(&dir);
        let one = || {
            let l = recordings_by_time(&root);
            assert_eq!(l.len(), 1);
            l[0].1.clone()
        };
        let first = one();
        assert_eq!(first["seconds"], 0.1);
        assert!(!kept(), "changed just now");
        aged(&dir, Duration::from_secs(60));
        assert_eq!(one(), first);
        assert!(kept());
        // (What is kept is what is given.)
        KEPT.lock_ok().get_mut(&dir).unwrap().1["seen"] = json!(true);
        assert_eq!(one()["seen"], true);
        std::fs::write(dir.join("mix.Late.jsonl"), "{}").unwrap();
        let now = one();
        assert!(now["seen"].is_null());
        assert_eq!(now["mixes"][0]["name"], "Late");
        aged(&dir, Duration::from_secs(30));
        one();
        assert!(kept());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(recordings_by_time(&root).is_empty());
        assert!(!kept());
    }
}
