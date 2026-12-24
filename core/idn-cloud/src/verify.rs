//! A restore rehearsal ([`verify`]): the nightly copies in a remote read back without
//! restoring them, to show they are whole and readable.
//!
//! Each copy is a folder `FOLDER/JOB/MACHINE/current` ([`crate::backup`]); every one under
//! the plan's folder is checked (`FOLDER/sync`, which older versions wrote, left out), or
//! only those of one job or one machine ([`Only`]):
//!
//! - its files are listed;
//! - a copy carrying a library's index ([`READABLE_INDEX`], written just before each
//!   library copy) has the index fetched into a temporary file and read: every item it
//!   lists that the copy holds (not one of another indexed folder, `@NAME/…`, nor one an
//!   older version's index marks as not on that machine) must be there, of its size, and
//!   of its SHA-256 where the index knows it. An index that can't be fetched or read fails
//!   the copy;
//! - of two items whose names differ only in their letters' case, in a place that takes the
//!   two for one, the copy holds one: the other is told as not copied, not as missing, and
//!   doesn't fail the copy (its run warned of it);
//! - every file is read back whole (its hash worked out from its bytes): one that can't
//!   be read is `unreadable`. Without an index, the hash read is the one the remote keeps
//!   for its files where it keeps one cheaply ([`Place::kept_sums`]), and compared with it.
//!
//! Every kind of location is read the same way, as a [`Place`]: a folder and an S3 store
//! with no rclone, the other kinds through the location's rclone, which reads the files back
//! itself ([`Place::read_sums`]).
//!
//! Nothing is written in the remote: the calls made only list and read. A stop is seen
//! within a tenth of a second.

use crate::backup::READABLE_INDEX;
use crate::own::{Limiter, case};
use crate::restore::with_place;
use crate::{Location, Storage};
use idn_rclone::path::join;
use idn_rclone::place::{Place, Sums, on_its_way, stopped, wait_unless_stopped};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// At most this many paths are named in each of a copy's lists (all are counted).
pub const NAMED_MOST: usize = 50;
/// The folder beside the copies that older versions kept other files in: never a copy.
const OLD_SYNC_FOLDER: &str = "sync";

/// Which copies are checked: those of one job's folder, of one machine's folder ("": any).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Only {
    pub job: String,
    pub machine: String,
}

/// One copy, as found in the remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    /// Its job's folder's name (`library`, `site`, `recordings-voice`).
    pub job: String,
    /// Its machine's folder's name (`Stage PC (3fa9c1)`).
    pub machine: String,
    /// Its folder from the remote's top: `FOLDER/JOB/MACHINE`.
    pub folder: String,
}

/// How one copy did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyCheck {
    pub job: String,
    pub machine: String,
    /// Its folder from the remote's top (`FOLDER/JOB/MACHINE`; the files in its `current`).
    pub folder: String,
    /// It carries a library's index, checked against.
    pub index: bool,
    /// Files in the copy.
    pub files: u64,
    /// Files the index lists that the copy should hold.
    pub listed: u64,
    /// Files read back whole, and their bytes.
    pub checked: u64,
    pub bytes: u64,
    /// Files the index lists that aren't there.
    pub missing: Vec<String>,
    /// Files there of another size or hash than the index (or the remote) says.
    pub mismatched: Vec<String>,
    /// Files there that couldn't be read back.
    pub unreadable: Vec<String>,
    /// Files the index lists that aren't copied, as their name differs only in its letters'
    /// case from another's the place takes for the same: each with that other (a folder's
    /// ends in `/`). Not counted in `listed`.
    pub not_copied: Vec<(String, String)>,
    /// Why the copy couldn't be checked whole ("" it could): its listing refused, its
    /// index unreadable, the read-back failing.
    pub error: String,
}

impl CopyCheck {
    /// Whether the copy is whole and readable.
    pub fn ok(&self) -> bool {
        self.error.is_empty()
            && self.missing.is_empty()
            && self.mismatched.is_empty()
            && self.unreadable.is_empty()
    }

    /// `{"job", "machine", "folder", "ok", "index", "files", "listed", "checked", "bytes",
    /// "missing", "mismatched", "unreadable", "missing_paths", "mismatched_paths",
    /// "unreadable_paths", "not_copied", "not_copied_files": [{"path", "reason"}], "error"}`:
    /// the counts whole, at most [`NAMED_MOST`] paths each.
    pub fn to_json(&self) -> Value {
        let not_copied = self
            .not_copied
            .iter()
            .take(NAMED_MOST)
            .map(|(path, other)| {
                json!({"path": path, "reason":
                format!("not copied: its name differs only in case from {other}")})
            });
        let named = |l: &[String]| l.iter().take(NAMED_MOST).cloned().collect::<Vec<_>>();
        json!({"job": self.job, "machine": self.machine, "folder": self.folder,
            "ok": self.ok(), "index": self.index, "files": self.files, "listed": self.listed,
            "checked": self.checked, "bytes": self.bytes,
            "missing": self.missing.len(), "mismatched": self.mismatched.len(),
            "unreadable": self.unreadable.len(),
            "missing_paths": named(&self.missing),
            "mismatched_paths": named(&self.mismatched),
            "unreadable_paths": named(&self.unreadable),
            "not_copied": self.not_copied.len(),
            "not_copied_files": not_copied.collect::<Vec<_>>(),
            "error": self.error})
    }
}

/// A whole check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub copies: Vec<CopyCheck>,
    /// When it began (Unix seconds), and how long it took (ms).
    pub started: u64,
    pub took_ms: u64,
    /// It was stopped before the end (what was checked till then is in `copies`).
    pub stopped: bool,
    /// Why it couldn't be done ("" it could): rclone not starting, the location refusing,
    /// no copy found.
    pub error: String,
}

impl Report {
    /// Whether every copy found was checked and is whole and readable.
    pub fn ok(&self) -> bool {
        !self.stopped
            && self.error.is_empty()
            && !self.copies.is_empty()
            && self.copies.iter().all(CopyCheck::ok)
    }

    /// `{"ok", "started", "took_ms", "stopped", "error", "copies", "failed", "files",
    /// "checked", "bytes", "missing", "mismatched", "unreadable", "not_copied", "results":
    /// [each copy's CopyCheck::to_json]}`.
    pub fn to_json(&self) -> Value {
        let sum = |f: &dyn Fn(&CopyCheck) -> u64| self.copies.iter().map(f).sum::<u64>();
        json!({"ok": self.ok(), "started": self.started, "took_ms": self.took_ms,
            "stopped": self.stopped, "error": self.error,
            "copies": self.copies.len(),
            "failed": self.copies.iter().filter(|c| !c.ok()).count(),
            "files": sum(&|c| c.files), "checked": sum(&|c| c.checked),
            "bytes": sum(&|c| c.bytes),
            "missing": sum(&|c| c.missing.len() as u64),
            "mismatched": sum(&|c| c.mismatched.len() as u64),
            "unreadable": sum(&|c| c.unreadable.len() as u64),
            "not_copied": sum(&|c| c.not_copied.len() as u64),
            "results": self.copies.iter().map(CopyCheck::to_json).collect::<Vec<_>>()})
    }
}

/// The check was stopped.
#[derive(Debug, PartialEq, Eq)]
struct Halted;

/// [`Halted`] once `stop` is set.
fn go_on(stop: &AtomicBool) -> Result<(), Halted> {
    if stop.load(Ordering::Relaxed) {
        Err(Halted)
    } else {
        Ok(())
    }
}

/// The copies under `folder` of `location` (the plan's; as [`Only`] narrows them) read back,
/// at the location's speed, which it shares with what this machine sends meanwhile;
/// `progress` told (copies done, copies found, the copy now) before each. Ends promptly once
/// `stop` is set.
pub fn verify(
    storage: &Arc<Storage>,
    location: &Location,
    folder: &str,
    only: &Only,
    stop: &Arc<AtomicBool>,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Report {
    let began = Instant::now();
    let started = idn_common::epoch::secs();
    let mut report = with_place(storage, location, stop, |place, limit| {
        verify_place(place, limit, folder, only, stop, progress)
    })
    .unwrap_or_else(|e| Report {
        error: location.remote.hide(&format!("the location: {e}")),
        ..Default::default()
    });
    report.started = started;
    report.took_ms = began.elapsed().as_millis() as u64;
    report
}

/// [`verify`] of the copies in `place`, read at `limit`. The error: the place can't be listed.
fn verify_place(
    place: &dyn Place,
    limit: &Limiter,
    folder: &str,
    only: &Only,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> io::Result<Report> {
    let mut report = Report::default();
    let folder = folder.trim_matches('/');
    let found = find_copies(place, folder, only, stop);
    if go_on(stop).is_err() {
        report.stopped = true;
        return Ok(report);
    }
    let copies = found?;
    if copies.is_empty() {
        report.error = format!(
            "no copy found under {}",
            if folder.is_empty() {
                "the location's top"
            } else {
                folder
            }
        );
    }
    for (n, c) in copies.iter().enumerate() {
        progress(n, copies.len(), &c.folder);
        match check_copy(place, limit, c, stop) {
            Ok(cc) => report.copies.push(cc),
            Err(Halted) => {
                report.stopped = true;
                break;
            }
        }
    }
    Ok(report)
}

/// The copies under `folder` (`JOB/MACHINE` folders holding a `current`), as `only`
/// narrows them; [`OLD_SYNC_FOLDER`] left out.
pub(crate) fn find_copies(
    place: &dyn Place,
    folder: &str,
    only: &Only,
    stop: &AtomicBool,
) -> io::Result<Vec<Found>> {
    let dirs = |path: &str| {
        go_on(stop).map_err(|_| stopped())?;
        place.folders(path)
    };
    let mut out = Vec::new();
    for job in dirs(folder)? {
        if job == OLD_SYNC_FOLDER || (!only.job.is_empty() && job != only.job) {
            continue;
        }
        let in_job = join(folder, &job);
        for machine in dirs(&in_job)? {
            if !only.machine.is_empty() && machine != only.machine {
                continue;
            }
            let path = join(&in_job, &machine);
            if dirs(&path)?.iter().any(|d| d == "current") {
                out.push(Found {
                    job: job.clone(),
                    machine,
                    folder: path,
                });
            }
        }
    }
    Ok(out)
}

/// One copy checked ([`verify`]): every file read back whole, at `limit` where it is read
/// here; `Err` only when stopped.
fn check_copy(
    place: &dyn Place,
    limit: &Limiter,
    copy: &Found,
    stop: &AtomicBool,
) -> Result<CopyCheck, Halted> {
    go_on(stop)?;
    let mut cc = CopyCheck {
        job: copy.job.clone(),
        machine: copy.machine.clone(),
        folder: copy.folder.clone(),
        ..Default::default()
    };
    let current = join(&copy.folder, "current");
    // Each file's size.
    let mut listed: BTreeMap<String, u64> = BTreeMap::new();
    let all = place.files(&current, &mut |e| {
        go_on(stop).map_err(|_| stopped())?;
        // (A file half written by a copy that was cut short is no file of the copy.)
        if !on_its_way(&e.path) {
            listed.insert(e.path, e.size);
        }
        Ok(())
    });
    go_on(stop)?;
    if let Err(e) = all {
        cc.error = format!("its files can't be listed: {e}");
        return Ok(cc);
    }
    cc.files = listed.len() as u64;
    // Read at the limit, a stop seen within a tenth of a second.
    let paced = |n: usize| {
        if wait_unless_stopped(limit.owe(n as u64), stop) {
            Ok(())
        } else {
            Err(stopped())
        }
    };
    let mut errors = Vec::new();
    let mut index = None;
    // The hash the remote keeps for each file, and its kind: looked at when there is no
    // index to go by.
    let mut kept: Option<(String, Sums)> = None;
    if listed.contains_key(READABLE_INDEX) {
        cc.index = true;
        let mut bytes = Vec::new();
        let got = place
            .read(&join(&current, READABLE_INDEX), &mut |b| {
                bytes.extend_from_slice(b);
                paced(b.len())
            })
            .and_then(|n| match n {
                Some(_) => index_items(&bytes),
                None => Err(io::Error::new(io::ErrorKind::NotFound, "not there")),
            });
        match got {
            Ok(items) => index = Some(items),
            Err(e) => errors.push(format!("its index ({READABLE_INDEX}) can't be read: {e}")),
        }
    } else {
        match place.kept_sums(&current) {
            Ok(k) => kept = k,
            Err(e) => errors.push(format!("its files' hashes can't be listed: {e}")),
        }
    }
    go_on(stop)?;
    let kind = kept.as_ref().map_or("sha256", |(k, _)| k.as_str());
    let (sums, same_kind) = match place.read_sums(&current, kind) {
        Ok(Some(s)) => (s, true),
        Ok(None) => (
            read_back(place, &current, &listed, &paced, stop)?,
            kind == "sha256",
        ),
        Err(e) => {
            errors.push(format!("its files can't be read back: {e}"));
            (Sums::new(), false)
        }
    };
    go_on(stop)?;
    if let Some(items) = &mut index
        && items.iter().any(|i| !listed.contains_key(&i.path))
        && place.ignores_case()
    {
        cc.not_copied = as_named_there(items, &listed);
    }
    let kept = kept.filter(|_| same_kind).map(|(_, s)| s);
    compare(&mut cc, &listed, index.as_deref(), &sums, kept.as_ref());
    cc.error = errors.join("; ");
    Ok(cc)
}

/// Each file of `listed` (path, size) in the folder `current` read whole, `paced` told each
/// piece: the SHA-256 of those that could be read.
fn read_back(
    place: &dyn Place,
    current: &str,
    listed: &BTreeMap<String, u64>,
    paced: &dyn Fn(usize) -> io::Result<()>,
    stop: &AtomicBool,
) -> Result<Sums, Halted> {
    let mut sums = Sums::new();
    for (path, size) in listed {
        let mut sha = ring::digest::Context::new(&ring::digest::SHA256);
        let read = place.read(&join(current, path), &mut |b| {
            sha.update(b);
            paced(b.len())
        });
        go_on(stop)?;
        // (Not there any more, cut short or refused: not read back.)
        if read.is_ok_and(|n| n == Some(*size)) {
            sums.insert(path.clone(), idn_common::hex::hex(sha.finish().as_ref()));
        }
    }
    Ok(sums)
}

/// A file a library's index says its copy should hold.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Indexed {
    path: String,
    /// Its size, where the index is sure of it (a recording's files may have grown since).
    size: Option<u64>,
    sha256: Option<String>,
}

/// The files a library's readable index (`{"items": [{"path", "size", "sha256"}, …], …}`)
/// says its copy holds: not those of another indexed folder (`@NAME/…`), nor those an
/// older version's index marks as not held on its machine (`"away": true`), nor those
/// `archived`, whose files are in the library's bucket (each was called missing, and the
/// copy not whole). An item that is a recording is a folder: each of its `files`
/// (`{"file", …}`) is looked for in it, not the folder as a file (which called every
/// recording kept in a library missing).
fn index_items(bytes: &[u8]) -> io::Result<Vec<Indexed>> {
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| idn_common::err::invalid_data(format!("not JSON: {e}")))?;
    let items = v["items"]
        .as_array()
        .ok_or_else(|| idn_common::err::invalid_data("no list of items in it"))?;
    let mut out = Vec::new();
    let held = |x: &&Value| x["away"] != true && x["archived"].is_null();
    for x in items.iter().filter(held) {
        let Some(path) = x["path"].as_str() else {
            continue;
        };
        if path.is_empty() || path.starts_with('@') {
            continue;
        }
        if x["kind"] == "recording" {
            let files = x["files"].as_array().into_iter().flatten();
            out.extend(files.filter_map(|f| f["file"].as_str()).map(|f| Indexed {
                path: join(path, f),
                size: None,
                sha256: None,
            }));
            continue;
        }
        out.push(Indexed {
            path: path.to_owned(),
            size: Some(x["size"].as_u64().unwrap_or(0)),
            // (One just moved: its SHA-256 was still to be checked, so says nothing.)
            sha256: x["sha256"]
                .as_str()
                .filter(|s| !s.is_empty() && x["unsettled"] != true)
                .map(str::to_ascii_lowercase),
        });
    }
    Ok(out)
}

/// Each of `items` that `listed` has only in a folder named in another case taken for that
/// one, in a place that takes both names for one: a folder there may keep the name it was
/// made with. The file's own name has to be the same. The items the copy leaves out for
/// another's sake ([`case::clashes`]) are taken from `items` and returned, each with that
/// other.
fn as_named_there(
    items: &mut Vec<Indexed>,
    listed: &BTreeMap<String, u64>,
) -> Vec<(String, String)> {
    let name = |p: &str| p.rsplit('/').next().map(str::to_owned);
    let folded: BTreeMap<String, &String> = listed.keys().map(|p| (p.to_lowercase(), p)).collect();
    let paths: BTreeSet<String> = items.iter().map(|i| i.path.clone()).collect();
    let clashes = case::clashes(paths.iter().map(String::as_str));
    // The files there that are an item's, by their paths: that item's.
    let exact = paths.iter().filter(|p| listed.contains_key(*p));
    let mut held: BTreeMap<&str, &str> = exact.map(|p| (p.as_str(), p.as_str())).collect();
    // What each item is there, or the one it gives way to (in byte order, as a copy does).
    let mut there: BTreeMap<&str, &String> = BTreeMap::new();
    let mut left_out: BTreeMap<&str, String> = BTreeMap::new();
    for path in paths.iter().filter(|p| !listed.contains_key(*p)) {
        let at = folded.get(&path.to_lowercase()).copied();
        if let Some(at) = at.filter(|a| held.contains_key(a.as_str())) {
            left_out.insert(path, held[at.as_str()].to_owned());
        } else if let Some(at) = at.filter(|a| name(a) == name(path)) {
            held.insert(at, path);
            there.insert(path, at);
        } else if let Some((part, other)) = clashes.get(path.as_str()) {
            let end = if part.len() < path.len() { "/" } else { "" };
            left_out.insert(path, format!("{other}{end}"));
        }
    }
    items.retain(|i| !left_out.contains_key(i.path.as_str()));
    for it in items {
        if let Some(at) = there.get(it.path.as_str()) {
            it.path = (*at).clone();
        }
    }
    let out = left_out.into_iter();
    out.map(|(path, other)| (path.to_owned(), other)).collect()
}

/// A copy's files (`listed`, each with its size) against what was read back (`sums`) and its
/// index, if it has one: counted and named into `cc`. `kept`: the hashes the remote keeps
/// for them, of the kind read, compared with those.
fn compare(
    cc: &mut CopyCheck,
    listed: &BTreeMap<String, u64>,
    index: Option<&[Indexed]>,
    sums: &Sums,
    kept: Option<&Sums>,
) {
    let mut mismatched = BTreeSet::new();
    let mut unreadable = BTreeSet::new();
    let mut missing = BTreeSet::new();
    for (p, size) in listed {
        match sums.get(p) {
            Some(h) => {
                cc.checked += 1;
                cc.bytes += size;
                if kept
                    .and_then(|k| k.get(p))
                    .is_some_and(|k| !k.eq_ignore_ascii_case(h))
                {
                    mismatched.insert(p.clone());
                }
            }
            None => {
                unreadable.insert(p.clone());
            }
        }
    }
    for it in index.into_iter().flatten() {
        cc.listed += 1;
        let Some(size) = listed.get(&it.path) else {
            missing.insert(it.path.clone());
            continue;
        };
        let other_hash = it
            .sha256
            .as_deref()
            .zip(sums.get(&it.path))
            .is_some_and(|(want, got)| !want.eq_ignore_ascii_case(got));
        if it.size.is_some_and(|s| s != *size) || other_hash {
            mismatched.insert(it.path.clone());
        }
    }
    cc.missing = missing.into_iter().collect();
    cc.mismatched = mismatched.into_iter().collect();
    cc.unreadable = unreadable.into_iter().collect();
}

#[cfg(test)]
mod tests;
