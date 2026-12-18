//! A restore rehearsal ([`verify`]): the nightly copies in a remote read back without
//! restoring them, to show they are whole and readable.
//!
//! Each copy is a folder `FOLDER/JOB/MACHINE/current` ([`crate::backup`]); every one under
//! the plan's folder is checked (the library sync's `FOLDER/sync` left out), or only those
//! of one job or one machine ([`Only`]):
//!
//! - its files are listed;
//! - a copy carrying a library's index ([`READABLE_INDEX`], written just before each
//!   library copy) has the index fetched into a temporary file and read: every item it
//!   lists that the copy holds (not one of another indexed folder, `@NAME/…`, nor one whose
//!   file isn't on that machine, `away`) must be there, of its size, and of its SHA-256
//!   where the index knows it. An index that can't be fetched or read fails the copy;
//! - every file is read back whole by rclone (its hash worked out from its bytes): one
//!   that can't be read is `unreadable`. Without an index, the hash read is the one the
//!   remote keeps for its files where it keeps one cheaply, and compared with it.
//!
//! Nothing is written in the remote: the calls made only list, read and fetch the index
//! into the working folder here, which is removed at the end. Each long call runs as
//! rclone's job, looked at every few hundred milliseconds: a stop is seen within a tenth
//! of a second, and the job running is told to stop.

use crate::backup::{READABLE_INDEX, wait_unless_stopped};
use crate::sync_place::SYNC_FOLDER;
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
/// back, through an rclone of its own working in `work` (at most `limit` a second, as
/// rclone writes it; empty: no limit; its part of it while this machine's other transfers
/// run, [`crate::Speed`]), `work` removed at the end; `progress` told (copies
/// done, copies found, the copy now) before each. Ends promptly once `stop` is set.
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
    let mut report = match Rclone::start_with(&work.join("rclone"), limit) {
        Ok(r) => {
            // (Reading the copies back is a transfer as any other: it takes its part of
            // the limit beside what this machine sends meanwhile.)
            let r = std::sync::Arc::new(r);
            let member = crate::Speed::new(limit).join(&r);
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
    let began = Instant::now();
    let mut report = Report {
        started: idn_common::epoch::secs(),
        ..Default::default()
    };
    let folder = folder.trim_matches('/');
    match find_copies(r, remote, folder, only, stop) {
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
            // (The hash the remote keeps for its files, when it keeps one cheaply.)
            let stored = r
                .call("operations/fsinfo", &json!({ "fs": remote.fs(folder) }))
                .ok()
                .and_then(|i| crate::place::pick_hash(&i));
            for (n, c) in copies.iter().enumerate() {
                if stop.load(Ordering::Relaxed) {
                    report.stopped = true;
                    break;
                }
                progress(n, copies.len(), &c.folder);
                match check_copy(r, remote, c, stored.as_deref(), temp, stop) {
                    Ok(cc) => report.copies.push(cc),
                    Err(_) => {
                        report.stopped = true;
                        break;
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(temp);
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
            return crate::place::job_result(method, &s).map_err(Halt::Failed);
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
/// narrows them; the library sync's folder left out.
fn find_copies(
    r: &dyn Calls,
    remote: &Remote,
    folder: &str,
    only: &Only,
    stop: &AtomicBool,
) -> Result<Vec<Found>, Halt> {
    let mut out = Vec::new();
    for job in dirs(r, remote, folder, stop)? {
        if job == SYNC_FOLDER || (!only.job.is_empty() && job != only.job) {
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

/// The items a library's readable index (`{"items": [{"path", "size", "sha256", "away"?},
/// …], …}`) says its copy holds: not those of another indexed folder (`@NAME/…`), nor
/// those whose file isn't on the machine (`away`).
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
mod tests {
    use super::*;
    use idn_common::sync::LockOk as _;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    /// A remote that is a folder here, answering rclone's calls as rclone would: jobs
    /// end at once (or never, `hang`), files named in `unreadable` can't be read back.
    /// Every call is kept.
    #[derive(Default)]
    struct FakeRemote {
        root: PathBuf,
        hang: bool,
        unreadable: BTreeSet<String>,
        jobs: Mutex<BTreeMap<u64, Value>>,
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl FakeRemote {
        fn new(root: &Path) -> FakeRemote {
            FakeRemote {
                root: root.to_owned(),
                ..Default::default()
            }
        }

        fn methods(&self) -> Vec<String> {
            self.calls
                .lock_ok()
                .iter()
                .map(|(m, _)| m.clone())
                .collect()
        }

        /// The files (or folders) under `dir`, as paths from it.
        fn walk(dir: &Path, prefix: &str, recurse: bool, out: &mut Vec<(String, PathBuf)>) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                out.push((path.clone(), e.path()));
                if recurse && e.path().is_dir() {
                    FakeRemote::walk(&e.path(), &path, true, out);
                }
            }
        }

        fn run(&self, method: &str, p: &Value) -> Result<Value, String> {
            match method {
                "operations/list" => {
                    let dir = PathBuf::from(p["fs"].as_str().unwrap_or(""));
                    if !dir.is_dir() {
                        return Err("directory not found".into());
                    }
                    let mut all = Vec::new();
                    FakeRemote::walk(&dir, "", p["opt"]["recurse"] == true, &mut all);
                    let list: Vec<Value> = all
                        .into_iter()
                        .filter(|(_, f)| {
                            !(p["opt"]["dirsOnly"] == true && !f.is_dir())
                                && !(p["opt"]["filesOnly"] == true && f.is_dir())
                        })
                        .map(|(path, f)| {
                            let size = if f.is_dir() {
                                -1
                            } else {
                                std::fs::metadata(&f).unwrap().len() as i64
                            };
                            let name = f.file_name().unwrap().to_string_lossy().into_owned();
                            json!({"Path": path, "Name": name, "Size": size,
                                "IsDir": f.is_dir()})
                        })
                        .collect();
                    Ok(json!({ "list": list }))
                }
                "operations/hashsum" => {
                    assert_eq!(p["download"], true);
                    let dir = PathBuf::from(p["fs"].as_str().unwrap_or(""));
                    let mut all = Vec::new();
                    FakeRemote::walk(&dir, "", true, &mut all);
                    let lines: Vec<String> = all
                        .into_iter()
                        .filter(|(_, f)| f.is_file())
                        .map(|(path, f)| {
                            if self.unreadable.contains(&path) {
                                format!("{:>64}  {path}", "ERROR")
                            } else {
                                format!("{}  {path}", crate::sha256_file(&f).unwrap())
                            }
                        })
                        .collect();
                    Ok(json!({"hashType": p["hashType"], "hashsum": lines}))
                }
                "operations/copyfile" => {
                    let from = Path::new(p["srcFs"].as_str().unwrap())
                        .join(p["srcRemote"].as_str().unwrap());
                    let to = Path::new(p["dstFs"].as_str().unwrap())
                        .join(p["dstRemote"].as_str().unwrap());
                    std::fs::copy(&from, &to)
                        .map(|_| json!({}))
                        .map_err(|_| "object not found".into())
                }
                other => Err(format!("not a call the check makes: {other}")),
            }
        }
    }

    impl Calls for FakeRemote {
        fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
            self.calls
                .lock_ok()
                .push((method.to_owned(), params.clone()));
            match method {
                "operations/fsinfo" => Ok(json!({"Hashes": ["md5", "sha1", "sha256"],
                    "Features": {"SlowHash": true}})),
                "job/status" => {
                    let id = params["jobid"].as_u64().unwrap();
                    Ok(self
                        .jobs
                        .lock_ok()
                        .get(&id)
                        .cloned()
                        .unwrap_or(json!({"finished": false})))
                }
                "job/stop" | "core/stats-delete" => Ok(json!({})),
                _ if params["_async"] == true => {
                    let mut jobs = self.jobs.lock_ok();
                    let id = jobs.len() as u64 + 1;
                    let status = if self.hang {
                        json!({"finished": false})
                    } else {
                        match self.run(method, params) {
                            Ok(out) => json!({"finished": true, "success": true, "output": out}),
                            Err(e) => json!({"finished": true, "success": false, "error": e}),
                        }
                    };
                    jobs.insert(id, status);
                    Ok(json!({ "jobid": id }))
                }
                _ => Err(io::Error::other(format!("{method} called without _async"))),
            }
        }
    }

    fn put(root: &Path, path: &str, data: &[u8]) {
        let p = root.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    fn sha(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        idn_common::hex::hex(&Sha256::digest(data))
    }

    /// A library's copy (with its index) and the site's (without one) under `IDN`, and
    /// the library sync's folder beside them.
    fn two_copies(root: &Path) -> String {
        let lib = "IDN/library/Stage PC (3fa9c1)/current";
        put(root, &format!("{lib}/intro.mp4"), b"video bytes");
        put(root, &format!("{lib}/songs/a.wav"), b"sound");
        let index = json!({"items": [
            {"id": "0000000000000001", "path": "intro.mp4", "size": 11,
                "sha256": sha(b"video bytes")},
            {"id": "0000000000000002", "path": "songs/a.wav", "size": 5, "sha256": null},
            // Of another indexed folder, and one not on this machine: not in the copy.
            {"id": "0000000000000003", "path": "@share/b.mp4", "size": 3, "sha256": null},
            {"id": "0000000000000004", "path": "far.mp4", "size": 3, "away": true}
        ]});
        put(
            root,
            &format!("{lib}/{READABLE_INDEX}"),
            index.to_string().as_bytes(),
        );
        put(
            root,
            "IDN/site/Site Manager (aaaaaa)/current/site-backup-x.idnsite",
            b"IDNBACKUP/1\n...",
        );
        put(root, "IDN/sync/set/about", b"{}");
        put(root, "IDN/library/Old PC (bbbbbb)/removed/x", b"x");
        lib.to_owned()
    }

    fn remote(root: &Path) -> Remote {
        Remote::Folder {
            path: root.to_string_lossy().into_owned(),
        }
    }

    fn run(fake: &FakeRemote, temp: &Path, only: &Only) -> Report {
        let stop = AtomicBool::new(false);
        verify_with(
            fake,
            &remote(&fake.root),
            "IDN",
            only,
            temp,
            &stop,
            &mut |_, _, _| {},
        )
    }

    #[test]
    fn a_whole_copy_passes_against_its_index() {
        let d = idn_common::testing::TempDir::new("idn-cloud-verify-whole");
        let root = d.join("remote");
        two_copies(&root);
        let fake = FakeRemote::new(&root);
        let temp = d.join("tmp");
        let mut seen = Vec::new();
        let stop = AtomicBool::new(false);
        let rep = verify_with(
            &fake,
            &remote(&root),
            "IDN",
            &Only::default(),
            &temp,
            &stop,
            &mut |n, of, f| seen.push((n, of, f.to_owned())),
        );
        assert!(rep.ok(), "{}", rep.to_json());
        // The library's and the site's; not the sync's, nor a folder with no `current`.
        assert_eq!(rep.copies.len(), 2);
        assert_eq!(seen.len(), 2);
        let lib = rep.copies.iter().find(|c| c.job == "library").unwrap();
        assert!(lib.index);
        assert_eq!(lib.machine, "Stage PC (3fa9c1)");
        assert_eq!(lib.folder, "IDN/library/Stage PC (3fa9c1)");
        assert_eq!((lib.files, lib.listed, lib.checked), (3, 2, 3));
        let site = rep.copies.iter().find(|c| c.job == "site").unwrap();
        assert!(!site.index);
        assert_eq!((site.files, site.checked), (1, 1));
        let j = rep.to_json();
        assert_eq!(j["ok"], true);
        assert_eq!(j["copies"], 2);
        assert_eq!(j["files"], 4);
        // Nothing written in the remote: only listed, read, and the index fetched here.
        for (m, p) in fake.calls.lock_ok().iter() {
            assert!(
                matches!(
                    m.as_str(),
                    "operations/list"
                        | "operations/hashsum"
                        | "operations/fsinfo"
                        | "operations/copyfile"
                        | "job/status"
                        | "core/stats-delete"
                ),
                "{m}"
            );
            if m == "operations/copyfile" {
                assert_eq!(p["dstFs"], temp.to_string_lossy().as_ref());
                assert!(
                    p["srcFs"]
                        .as_str()
                        .unwrap()
                        .starts_with(root.to_str().unwrap())
                );
            }
        }
        // The temporary folder gone.
        assert!(!temp.exists());
    }

    #[test]
    fn missing_changed_and_unreadable_files_named() {
        let d = idn_common::testing::TempDir::new("idn-cloud-verify-bad");
        let root = d.join("remote");
        let lib = two_copies(&root);
        // One the index lists gone, one of another size, one of other bytes.
        std::fs::remove_file(root.join(&lib).join("songs/a.wav")).unwrap();
        put(&root, &format!("{lib}/intro.mp4"), b"other bytes");
        put(&root, &format!("{lib}/notes.txt"), b"n");
        let index = json!({"items": [
            {"id": "0000000000000001", "path": "intro.mp4", "size": 11,
                "sha256": sha(b"video bytes")},
            {"id": "0000000000000002", "path": "songs/a.wav", "size": 5, "sha256": null},
            {"id": "0000000000000005", "path": "notes.txt", "size": 2, "sha256": null}
        ]});
        put(
            &root,
            &format!("{lib}/{READABLE_INDEX}"),
            index.to_string().as_bytes(),
        );
        let mut fake = FakeRemote::new(&root);
        fake.unreadable.insert("site-backup-x.idnsite".to_owned());
        let rep = run(&fake, &d.join("tmp"), &Only::default());
        assert!(!rep.ok());
        let lib = rep.copies.iter().find(|c| c.job == "library").unwrap();
        assert_eq!(lib.missing, ["songs/a.wav"]);
        assert_eq!(lib.mismatched, ["intro.mp4", "notes.txt"]);
        assert!(lib.unreadable.is_empty());
        let site = rep.copies.iter().find(|c| c.job == "site").unwrap();
        assert_eq!(site.unreadable, ["site-backup-x.idnsite"]);
        assert_eq!(site.checked, 0);
        let j = rep.to_json();
        assert_eq!(
            (&j["missing"], &j["mismatched"], &j["unreadable"]),
            (&json!(1), &json!(2), &json!(1))
        );
        assert_eq!(j["failed"], 2);
        assert_eq!(j["results"][0]["missing_paths"], json!(["songs/a.wav"]));
    }

    #[test]
    fn an_index_that_cant_be_read_fails_its_copy() {
        let d = idn_common::testing::TempDir::new("idn-cloud-verify-index");
        let root = d.join("remote");
        let lib = two_copies(&root);
        put(&root, &format!("{lib}/{READABLE_INDEX}"), b"{not json");
        let fake = FakeRemote::new(&root);
        let rep = run(
            &fake,
            &d.join("tmp"),
            &Only {
                job: "library".into(),
                ..Default::default()
            },
        );
        assert_eq!(rep.copies.len(), 1);
        let c = &rep.copies[0];
        assert!(c.index && !c.ok());
        assert!(c.error.contains("index"), "{}", c.error);
        // Its files are still read back.
        assert_eq!(c.checked, 3);
        assert!(!rep.ok());
    }

    #[test]
    fn only_the_copies_asked_for() {
        let d = idn_common::testing::TempDir::new("idn-cloud-verify-only");
        let root = d.join("remote");
        two_copies(&root);
        put(&root, "IDN/library/Lobby (cc11dd)/current/a.mp4", b"a");
        let fake = FakeRemote::new(&root);
        let rep = run(
            &fake,
            &d.join("tmp"),
            &Only {
                machine: "Lobby (cc11dd)".into(),
                ..Default::default()
            },
        );
        assert_eq!(rep.copies.len(), 1);
        assert_eq!(rep.copies[0].folder, "IDN/library/Lobby (cc11dd)");
        // None there: said, and a failure.
        let rep = run(
            &fake,
            &d.join("tmp"),
            &Only {
                job: "recordings".into(),
                ..Default::default()
            },
        );
        assert!(rep.copies.is_empty() && !rep.ok());
        assert!(
            rep.error.contains("no copy found under IDN"),
            "{}",
            rep.error
        );
    }

    #[test]
    fn a_check_ends_promptly_at_a_stop() {
        let d = idn_common::testing::TempDir::new("idn-cloud-verify-stop");
        let root = d.join("remote");
        two_copies(&root);
        let mut fake = FakeRemote::new(&root);
        // rclone's jobs never end.
        fake.hang = true;
        let fake = Arc::new(fake);
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            s.store(true, Ordering::Relaxed);
        });
        let began = Instant::now();
        let temp = d.join("tmp");
        let rep = verify_with(
            fake.as_ref(),
            &remote(&root),
            "IDN",
            &Only::default(),
            &temp,
            &stop,
            &mut |_, _, _| {},
        );
        assert!(began.elapsed() < Duration::from_secs(2));
        assert!(rep.stopped && !rep.ok());
        // The job under way told to stop.
        assert!(fake.methods().iter().any(|m| m == "job/stop"));
        t.join().unwrap();
        assert!(!temp.exists());
    }

    #[test]
    fn rclones_answers_read() {
        let v = json!({"hashType": "sha256", "hashsum": [
            "ab12  a.mp4",
            "                                                           ERROR  b.mp4",
            "UNSUPPORTED  c.mp4",
            "cd34  songs/two  spaces.wav"
        ]});
        let h = hashsums(&v);
        assert_eq!(h.len(), 2);
        assert_eq!(h["a.mp4"], "ab12");
        assert_eq!(h["songs/two  spaces.wav"], "cd34");
        let l = json!({"list": [
            {"Path": "a.mp4", "Name": "a.mp4", "Size": 10, "IsDir": false,
                "Hashes": {"MD5": "aa"}},
            {"Path": "d", "Name": "d", "Size": -1, "IsDir": true}
        ]});
        let got = listing(&l, Some("md5"));
        assert_eq!(got.len(), 1);
        assert_eq!(
            got["a.mp4"],
            Listed {
                size: 10,
                hash: Some("aa".into())
            }
        );
        assert!(index_items(b"[]").is_err());
        assert!(index_items(b"nope").is_err());
        // A file whose kept hash isn't what was read: mismatched.
        let mut cc = CopyCheck::default();
        let sums: BTreeMap<String, String> = [("a.mp4".to_owned(), "bb".to_owned())].into();
        compare(&mut cc, &got, None, &sums, true);
        assert_eq!(cc.mismatched, ["a.mp4"]);
        let mut cc = CopyCheck::default();
        compare(&mut cc, &got, None, &sums, false);
        assert!(cc.ok());
    }
}
