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
//! - every file is read back whole (its hash worked out from its bytes): one that can't
//!   be read is `unreadable`. Without an index, the hash read through rclone is the one
//!   the remote keeps for its files where it keeps one cheaply, and compared with it.
//!
//! A folder and an S3 store are read by this crate's own code ([`crate::own`]), with no
//! rclone; the other kinds through an rclone started for the check.
//!
//! Nothing is written in the remote: the calls made only list, read and fetch the index
//! (through rclone: into the working folder here, which is removed at the end). Each
//! long call to rclone runs as its job, looked at every few hundred milliseconds: a stop
//! is seen within a tenth of a second, and the job running is told to stop.

use crate::backup::{READABLE_INDEX, wait_unless_stopped};
use crate::own::{self, Limiter, Place};
use crate::{Rclone, Remote};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The longest wait between looks at a job running.
const LOOK_MOST: Duration = Duration::from_millis(500);
/// At most this many paths are named in each of a copy's lists (all are counted).
pub const NAMED_MOST: usize = 50;
/// The name the index is fetched under in the temporary folder.
const INDEX_HERE: &str = "index-readable.json";
/// The folder beside the copies that older versions kept other files in: never a copy.
const OLD_SYNC_FOLDER: &str = "sync";

/// What the check calls rclone with (its remote-control API): [`Rclone`], or a stand-in.
pub trait Calls {
    /// `method` with `params`: its answer, or its error (of kind
    /// [`io::ErrorKind::NotFound`] when what was named isn't there).
    fn call(&self, method: &str, params: &Value) -> io::Result<Value>;
}

impl Calls for Rclone {
    fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        Rclone::call(self, method, params)
    }
}

/// Which copies are checked: those of one job's folder, of one machine's folder ("": any).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Only {
    pub job: String,
    pub machine: String,
}

/// One copy, as found in the remote.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    /// Its job's folder's name (`library`, `site`, `recordings-voice`).
    job: String,
    /// Its machine's folder's name (`Stage PC (3fa9c1)`).
    machine: String,
    /// Its folder from the remote's top: `FOLDER/JOB/MACHINE`.
    folder: String,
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
    /// "unreadable_paths", "error"}`: the counts whole, at most [`NAMED_MOST`] paths each.
    pub fn to_json(&self) -> Value {
        let named = |l: &[String]| l.iter().take(NAMED_MOST).cloned().collect::<Vec<_>>();
        json!({"job": self.job, "machine": self.machine, "folder": self.folder,
            "ok": self.ok(), "index": self.index, "files": self.files, "listed": self.listed,
            "checked": self.checked, "bytes": self.bytes,
            "missing": self.missing.len(), "mismatched": self.mismatched.len(),
            "unreadable": self.unreadable.len(),
            "missing_paths": named(&self.missing),
            "mismatched_paths": named(&self.mismatched),
            "unreadable_paths": named(&self.unreadable),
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
    /// Why it couldn't be done ("" it could): rclone not starting, the remote refusing,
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
    /// "checked", "bytes", "missing", "mismatched", "unreadable", "results": [each copy's
    /// CopyCheck::to_json]}`.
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
            "results": self.copies.iter().map(CopyCheck::to_json).collect::<Vec<_>>()})
    }
}

/// Why a step ended early.
#[derive(Debug)]
enum Halt {
    Stopped,
    Failed(io::Error),
}

/// The copies under `folder` of `remote` (the plan's; as [`Only`] narrows them) read
/// back: by this crate's own code when it is a folder or an S3 store, else through an
/// rclone of its own working in `work` (at most `limit` a second, as rclone writes it;
/// empty: no limit; its part of it while this machine's other transfers run,
/// [`crate::Speed`]), `work` removed at the end; `progress` told (copies done, copies
/// found, the copy now) before each. Ends promptly once `stop` is set.
pub fn verify(
    work: &Path,
    remote: &Remote,
    folder: &str,
    limit: &str,
    only: &Only,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Report {
    let began = Instant::now();
    let started = idn_common::epoch::secs();
    let _ = std::fs::remove_dir_all(work);
    // (Reading the copies back is a transfer as any other: it takes its part of the
    // limit beside what this machine sends meanwhile.)
    let speed = crate::Speed::new(limit);
    let mut report = match own::place(remote) {
        Ok(Some(place)) => {
            let limiter = std::sync::Arc::new(Limiter::new(limit));
            let member = speed.join(&limiter);
            let _busy = member.busy();
            verify_own(
                place.as_ref(),
                &limiter,
                remote,
                folder,
                only,
                stop,
                progress,
            )
        }
        Err(e) => Report {
            error: format!("the remote: {e}"),
            ..Default::default()
        },
        Ok(None) => match Rclone::start_with(&work.join("rclone"), limit) {
            Ok(r) => {
                let r = std::sync::Arc::new(r);
                let member = speed.join(&r);
                let busy = member.busy();
                let rep = verify_with(&*r, remote, folder, only, &work.join("tmp"), stop, progress);
                drop(busy);
                drop(member);
                r.halt();
                rep
            }
            Err(e) => Report {
                error: format!("the backup program: {e}"),
                ..Default::default()
            },
        },
    };
    let _ = std::fs::remove_dir_all(work);
    report.started = started;
    report.took_ms = began.elapsed().as_millis() as u64;
    report
}

/// [`verify`] through `r`, the index fetched into `temp` (made if missing, removed at
/// the end; a full path).
pub fn verify_with(
    r: &dyn Calls,
    remote: &Remote,
    folder: &str,
    only: &Only,
    temp: &Path,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Report {
    // (The hash the remote keeps for its files, when it keeps one cheaply: asked for
    // once, when the first copy is checked.)
    let mut stored: Option<Option<String>> = None;
    let report = rehearse(
        remote,
        folder,
        stop,
        progress,
        &mut |folder| find_copies(r, remote, folder, only, stop),
        &mut |c| {
            let stored = stored.get_or_insert_with(|| {
                r.call("operations/fsinfo", &json!({ "fs": remote.fs(folder) }))
                    .ok()
                    .and_then(|i| crate::rc::pick_hash(&i))
            });
            check_copy(r, remote, c, stored.as_deref(), temp, stop)
        },
    );
    let _ = std::fs::remove_dir_all(temp);
    report
}

/// [`verify`] of a folder or an S3 store, read through `place` at `limit`.
fn verify_own(
    place: &dyn Place,
    limit: &Limiter,
    remote: &Remote,
    folder: &str,
    only: &Only,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Report {
    rehearse(
        remote,
        folder,
        stop,
        progress,
        &mut |folder| find_copies_own(place, folder, only, stop),
        &mut |c| check_copy_own(place, limit, c, stop),
    )
}

/// The copies `find` gives under `folder` of `remote`, each looked at by `check`.
fn rehearse(
    remote: &Remote,
    folder: &str,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize, &str),
    find: &mut dyn FnMut(&str) -> Result<Vec<Found>, Halt>,
    check: &mut dyn FnMut(&Found) -> Result<CopyCheck, Halt>,
) -> Report {
    let began = Instant::now();
    let mut report = Report {
        started: idn_common::epoch::secs(),
        ..Default::default()
    };
    let folder = folder.trim_matches('/');
    // (A folder on a share that dropped: what is under it isn't the copies.)
    let found = match remote.mounted() {
        Err(e) => Err(Halt::Failed(e)),
        Ok(()) => find(folder),
    };
    match found {
        Err(Halt::Stopped) => report.stopped = true,
        Err(Halt::Failed(e)) => report.error = format!("the remote: {e}"),
        Ok(copies) if copies.is_empty() => {
            report.error = format!(
                "no copy found under {}",
                if folder.is_empty() {
                    "the remote's top"
                } else {
                    folder
                }
            );
        }
        Ok(copies) => {
            for (n, c) in copies.iter().enumerate() {
                if stop.load(Ordering::Relaxed) {
                    report.stopped = true;
                    break;
                }
                progress(n, copies.len(), &c.folder);
                match check(c) {
                    Ok(cc) => report.copies.push(cc),
                    Err(_) => {
                        report.stopped = true;
                        break;
                    }
                }
            }
        }
    }
    report.took_ms = began.elapsed().as_millis() as u64;
    report
}

/// `method` run as rclone's job, looked at until it ends (its output, or its error) or
/// `stop` is set (the job told to stop).
fn run_job(
    r: &dyn Calls,
    method: &str,
    mut params: Value,
    stop: &AtomicBool,
) -> Result<Value, Halt> {
    if stop.load(Ordering::Relaxed) {
        return Err(Halt::Stopped);
    }
    params["_async"] = json!(true);
    let started = r.call(method, &params).map_err(Halt::Failed)?;
    let id = started["jobid"].as_u64().ok_or_else(|| {
        Halt::Failed(io::Error::other(format!(
            "rclone {method}: no job: {started}"
        )))
    })?;
    let mut wait = Duration::from_millis(20);
    loop {
        if !wait_unless_stopped(wait, stop) {
            let _ = r.call("job/stop", &json!({ "jobid": id }));
            return Err(Halt::Stopped);
        }
        wait = (wait * 2).min(LOOK_MOST);
        let s = r
            .call("job/status", &json!({ "jobid": id }))
            .map_err(Halt::Failed)?;
        if s["finished"] == true {
            let _ = r.call(
                "core/stats-delete",
                &json!({ "group": format!("job/{id}") }),
            );
            return crate::rc::job_result(method, &s).map_err(Halt::Failed);
        }
    }
}

/// `parts` joined with `/`, the empty ones left out.
fn join(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|p| p.trim_matches('/'))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// The folders in folder `path` of the remote (none when it isn't there).
fn dirs(
    r: &dyn Calls,
    remote: &Remote,
    path: &str,
    stop: &AtomicBool,
) -> Result<Vec<String>, Halt> {
    let params = json!({"fs": remote.fs(path), "remote": "",
        "opt": {"dirsOnly": true, "noMimeType": true, "noModTime": true}});
    match run_job(r, "operations/list", params, stop) {
        Ok(v) => {
            let mut names: Vec<String> = v["list"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|x| x["IsDir"] == true)
                .filter_map(|x| x["Name"].as_str().map(str::to_owned))
                .collect();
            names.sort();
            Ok(names)
        }
        Err(Halt::Failed(e)) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(h) => Err(h),
    }
}

/// The copies under `folder` (`JOB/MACHINE` folders holding a `current`), as `only`
/// narrows them; [`OLD_SYNC_FOLDER`] left out.
fn find_copies(
    r: &dyn Calls,
    remote: &Remote,
    folder: &str,
    only: &Only,
    stop: &AtomicBool,
) -> Result<Vec<Found>, Halt> {
    let mut out = Vec::new();
    for job in dirs(r, remote, folder, stop)? {
        if job == OLD_SYNC_FOLDER || (!only.job.is_empty() && job != only.job) {
            continue;
        }
        for machine in dirs(r, remote, &join(&[folder, job.as_str()]), stop)? {
            if !only.machine.is_empty() && machine != only.machine {
                continue;
            }
            let path = join(&[folder, job.as_str(), machine.as_str()]);
            if dirs(r, remote, &path, stop)?.iter().any(|d| d == "current") {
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

/// [`find_copies`] through `place`.
fn find_copies_own(
    place: &dyn Place,
    folder: &str,
    only: &Only,
    stop: &AtomicBool,
) -> Result<Vec<Found>, Halt> {
    let dirs = |path: &str| {
        if stop.load(Ordering::Relaxed) {
            return Err(Halt::Stopped);
        }
        place.folders(path).map_err(Halt::Failed)
    };
    let mut out = Vec::new();
    for job in dirs(folder)? {
        if job == OLD_SYNC_FOLDER || (!only.job.is_empty() && job != only.job) {
            continue;
        }
        for machine in dirs(&join(&[folder, job.as_str()]))? {
            if !only.machine.is_empty() && machine != only.machine {
                continue;
            }
            let path = join(&[folder, job.as_str(), machine.as_str()]);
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

/// The error a read ends with when the check is stopped.
fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "stopped")
}

/// [`check_copy`] through `place`: every file read back whole at `limit`, its SHA-256
/// worked out here.
fn check_copy_own(
    place: &dyn Place,
    limit: &Limiter,
    copy: &Found,
    stop: &AtomicBool,
) -> Result<CopyCheck, Halt> {
    let mut cc = CopyCheck {
        job: copy.job.clone(),
        machine: copy.machine.clone(),
        folder: copy.folder.clone(),
        ..Default::default()
    };
    let current = join(&[copy.folder.as_str(), "current"]);
    let mut listed = BTreeMap::new();
    let all = place.files(&current, &mut |e| {
        if stop.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        // (A file half written by a copy that was cut short is no file of the copy.)
        if !e.path.ends_with(own::PARTIAL) {
            listed.insert(
                e.path,
                Listed {
                    size: e.size,
                    hash: None,
                },
            );
        }
        Ok(())
    });
    if stop.load(Ordering::Relaxed) {
        return Err(Halt::Stopped);
    }
    if let Err(e) = all {
        cc.error = format!("its files can't be listed: {e}");
        return Ok(cc);
    }
    cc.files = listed.len() as u64;
    // Read at the limit, a stop seen within a tenth of a second.
    let paced = |n: usize| match wait_unless_stopped(limit.owe(n as u64), stop) {
        true => Ok(()),
        false => Err(stopped()),
    };
    let mut errors = Vec::new();
    let index = if listed.contains_key(READABLE_INDEX) {
        cc.index = true;
        let mut bytes = Vec::new();
        let got = place
            .read(&join(&[current.as_str(), READABLE_INDEX]), &mut |b| {
                bytes.extend_from_slice(b);
                paced(b.len())
            })
            .and_then(|n| match n {
                Some(_) => index_items(&bytes),
                None => Err(io::Error::new(io::ErrorKind::NotFound, "not there")),
            });
        if stop.load(Ordering::Relaxed) {
            return Err(Halt::Stopped);
        }
        match got {
            Ok(items) => Some(items),
            Err(e) => {
                errors.push(format!("its index ({READABLE_INDEX}) can't be read: {e}"));
                None
            }
        }
    } else {
        None
    };
    let mut sums = BTreeMap::new();
    for (path, l) in &listed {
        let mut sha = ring::digest::Context::new(&ring::digest::SHA256);
        let read = place.read(&join(&[current.as_str(), path.as_str()]), &mut |b| {
            sha.update(b);
            paced(b.len())
        });
        if stop.load(Ordering::Relaxed) {
            return Err(Halt::Stopped);
        }
        // (Not there any more, cut short or refused: not read back.)
        if read.is_ok_and(|n| n == Some(l.size)) {
            sums.insert(path.clone(), idn_common::hex::hex(sha.finish().as_ref()));
        }
    }
    compare(&mut cc, &listed, index.as_deref(), &sums, false);
    cc.error = errors.join("; ");
    Ok(cc)
}

/// A file in a copy: its size, and the hash the remote keeps for it (of the kind asked
/// for), if it gave one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Listed {
    size: u64,
    hash: Option<String>,
}

/// An item of a library's index that its copy should hold.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Indexed {
    path: String,
    size: u64,
    sha256: Option<String>,
}

/// One copy checked ([`verify`]); `Err` only when stopped.
fn check_copy(
    r: &dyn Calls,
    remote: &Remote,
    copy: &Found,
    stored: Option<&str>,
    temp: &Path,
    stop: &AtomicBool,
) -> Result<CopyCheck, Halt> {
    let mut cc = CopyCheck {
        job: copy.job.clone(),
        machine: copy.machine.clone(),
        folder: copy.folder.clone(),
        ..Default::default()
    };
    let fs = remote.fs(&join(&[copy.folder.as_str(), "current"]));
    let mut opt = json!({"recurse": true, "filesOnly": true, "noMimeType": true,
        "noModTime": true});
    if let Some(k) = stored {
        opt["showHash"] = json!(true);
        opt["hashTypes"] = json!([k]);
    }
    let listed = match run_job(
        r,
        "operations/list",
        json!({"fs": fs, "remote": "", "opt": opt}),
        stop,
    ) {
        Ok(v) => listing(&v, stored),
        Err(Halt::Failed(e)) => {
            cc.error = format!("its files can't be listed: {e}");
            return Ok(cc);
        }
        Err(Halt::Stopped) => return Err(Halt::Stopped),
    };
    cc.files = listed.len() as u64;
    let mut errors = Vec::new();
    let index = if listed.contains_key(READABLE_INDEX) {
        cc.index = true;
        match read_index(r, &fs, temp, stop) {
            Ok(items) => Some(items),
            Err(Halt::Failed(e)) => {
                errors.push(format!("its index ({READABLE_INDEX}) can't be read: {e}"));
                None
            }
            Err(Halt::Stopped) => return Err(Halt::Stopped),
        }
    } else {
        None
    };
    // (Against the index: its SHA-256. Else the remote's own hash where it keeps one.)
    let kind = if cc.index {
        "sha256"
    } else {
        stored.unwrap_or("sha256")
    };
    let sums = match run_job(
        r,
        "operations/hashsum",
        json!({"fs": fs, "hashType": kind, "download": true}),
        stop,
    ) {
        Ok(v) => hashsums(&v),
        Err(Halt::Failed(e)) => {
            errors.push(format!("its files can't be read back: {e}"));
            BTreeMap::new()
        }
        Err(Halt::Stopped) => return Err(Halt::Stopped),
    };
    compare(
        &mut cc,
        &listed,
        index.as_deref(),
        &sums,
        stored == Some(kind),
    );
    cc.error = errors.join("; ");
    Ok(cc)
}

/// The files in rclone's `operations/list` answer (recursive), by path, with the hash of
/// kind `kind` the remote gave.
fn listing(v: &Value, kind: Option<&str>) -> BTreeMap<String, Listed> {
    v["list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| x["IsDir"] != true)
        .filter_map(|x| {
            let path = x["Path"].as_str().or(x["Name"].as_str())?.to_owned();
            let hash = kind.and_then(|k| {
                x["Hashes"]
                    .as_object()?
                    .iter()
                    .find(|(n, _)| {
                        let n: String = n.chars().filter(|c| *c != '-').collect();
                        n.eq_ignore_ascii_case(k)
                    })
                    .and_then(|(_, h)| h.as_str())
                    .filter(|h| !h.is_empty())
                    .map(str::to_owned)
            });
            Some((
                path,
                Listed {
                    size: x["Size"].as_i64().filter(|s| *s > 0).unwrap_or(0) as u64,
                    hash,
                },
            ))
        })
        .collect()
}

/// The hashes in rclone's `operations/hashsum` answer (`hashsum: ["HASH  PATH", …]`), by
/// path: only those read (hex; not `ERROR` or `UNSUPPORTED`).
fn hashsums(v: &Value) -> BTreeMap<String, String> {
    v["hashsum"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|line| {
            let (h, p) = line.trim_start().split_once("  ")?;
            let ok = !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit());
            (ok && !p.is_empty()).then(|| (p.to_owned(), h.to_ascii_lowercase()))
        })
        .collect()
}

/// The index at [`READABLE_INDEX`] of the copy at `fs` fetched into `temp` and read; the
/// file removed after.
fn read_index(
    r: &dyn Calls,
    fs: &str,
    temp: &Path,
    stop: &AtomicBool,
) -> Result<Vec<Indexed>, Halt> {
    std::fs::create_dir_all(temp).map_err(Halt::Failed)?;
    let here = temp.join(INDEX_HERE);
    let got = run_job(
        r,
        "operations/copyfile",
        json!({"srcFs": fs, "srcRemote": READABLE_INDEX,
            "dstFs": temp.to_string_lossy(), "dstRemote": INDEX_HERE}),
        stop,
    )
    .and_then(|_| std::fs::read(&here).map_err(Halt::Failed));
    let _ = std::fs::remove_file(&here);
    index_items(&got?).map_err(Halt::Failed)
}

/// The items a library's readable index (`{"items": [{"path", "size", "sha256"}, …], …}`)
/// says its copy holds: not those of another indexed folder (`@NAME/…`), nor those an
/// older version's index marks as not held on its machine (`"away": true`).
fn index_items(bytes: &[u8]) -> io::Result<Vec<Indexed>> {
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| idn_common::err::invalid_data(format!("not JSON: {e}")))?;
    let items = v["items"]
        .as_array()
        .ok_or_else(|| idn_common::err::invalid_data("no list of items in it"))?;
    Ok(items
        .iter()
        .filter(|x| x["away"] != true)
        .filter_map(|x| {
            let path = x["path"].as_str()?;
            (!path.is_empty() && !path.starts_with('@')).then(|| Indexed {
                path: path.to_owned(),
                size: x["size"].as_u64().unwrap_or(0),
                sha256: x["sha256"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase),
            })
        })
        .collect())
}

/// A copy's files (`listed`) against what was read back (`sums`) and its index, if it
/// has one: counted and named into `cc`. `same_kind`: the hashes read are of the kind the
/// remote keeps (`listed`'s), compared with them.
fn compare(
    cc: &mut CopyCheck,
    listed: &BTreeMap<String, Listed>,
    index: Option<&[Indexed]>,
    sums: &BTreeMap<String, String>,
    same_kind: bool,
) {
    let mut mismatched = BTreeSet::new();
    let mut unreadable = BTreeSet::new();
    let mut missing = BTreeSet::new();
    for (p, l) in listed {
        match sums.get(p) {
            Some(h) => {
                cc.checked += 1;
                cc.bytes += l.size;
                if same_kind
                    && let Some(kept) = &l.hash
                    && !kept.eq_ignore_ascii_case(h)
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
        let Some(l) = listed.get(&it.path) else {
            missing.insert(it.path.clone());
            continue;
        };
        let other_hash = it
            .sha256
            .as_deref()
            .zip(sums.get(&it.path))
            .is_some_and(|(want, got)| !want.eq_ignore_ascii_case(got));
        if l.size != it.size || other_hash {
            mismatched.insert(it.path.clone());
        }
    }
    cc.missing = missing.into_iter().collect();
    cc.mismatched = mismatched.into_iter().collect();
    cc.unreadable = unreadable.into_iter().collect();
}

#[cfg(test)]
mod tests;
