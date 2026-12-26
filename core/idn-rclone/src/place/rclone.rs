//! A destination reached through a running rclone, as a place ([`RclonePlace`]): the kinds
//! IDN doesn't reach by its own code (an SMB share, Google Drive, any other rclone remote).
//!
//! Everything is done by rclone's remote-control API, one file or one listing a call: its
//! speed limit holds for what is sent and read. Each call that reaches the remote runs as
//! rclone's job, looked at every few hundred milliseconds: a stop is seen within a tenth of a
//! second, and the job told to stop. A move that has begun is let end first
//! ([`MOVE_GRACE`]): whether one cut short was made couldn't be told.
//!
//! A file is sent under a name of its own ending in [`PARTIAL`] and then moved to its own,
//! whatever rclone does for the remote by itself. One left there by a stop is the next
//! copy's to remove. A remote that neither moves nor copies a file by itself is sent a new one
//! under its own name: when that fails or is stopped, what came of it is removed again
//! ([`RclonePlace::remove_short`]); only a program killed meanwhile leaves it there, until the
//! next copy.

use super::{
    Entry, PARTIAL, PassedOver, Place, PutAs, REPLACING, Space, Sums, Trouble, reworded, stopped,
    swap, temp_path, told, top_kept,
};
use crate::path::{is_path, join, split};
use crate::{Rclone, Remote, rc};
use idn_common::backoff::Backoff;
use idn_common::epoch::rfc3339;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// The first wait before a job is looked at; each wait after is twice the one before.
const LOOK_FIRST: Duration = Duration::from_millis(20);
/// The longest wait between looks at a job running.
const LOOK_MOST: Duration = Duration::from_millis(500);
/// The longest wait before a stop is seen.
const STOP_STEP: Duration = Duration::from_millis(100);
/// The longest [`Place::reach`] waits for the remote's answer to one look.
const REACH_WAIT: Duration = Duration::from_secs(120);
/// How long after a stop a move that has begun, or the removal of a file cut short, may still
/// take.
const MOVE_GRACE: Duration = Duration::from_secs(5);
/// How long what another machine left half sent is watched before it is removed: a file sent
/// whole carries its source's time, often an old one, for the moment until it gets its name.
const FINISHING: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 15_000 });
/// Files sent or moved at once: as many as rclone's own sync sends when not told.
const AT_ONCE: usize = 4;
/// The coarsest file times taken for a file's own (nanoseconds, as rclone gives a remote's
/// precision; a remote that keeps none has one of a hundred years).
const TIMES_WITHIN: i64 = 1_000_000_000;
/// What nobody stops.
static NEVER: AtomicBool = AtomicBool::new(false);
/// The bytes given to a read's sink at a time.
const CHUNK: usize = 256 * 1024;
/// What a file fetched into the temporary folder is named, before its number.
const FETCHED: &str = "reading";
/// What a file sent by way of the temporary folder is named there, before its number.
const SENDING: &str = "sending";

/// What a place calls rclone with (its remote-control API): [`Rclone`], or a stand-in.
pub trait Calls: Send + Sync {
    /// `method` with `params`: its answer, or its error (of kind
    /// [`io::ErrorKind::NotFound`] when what was named isn't there).
    fn call(&self, method: &str, params: &Value) -> io::Result<Value>;
}

impl Calls for Rclone {
    fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        Rclone::call(self, method, params)
    }
}

/// What a place calls rclone through: lent to it, or shared with it.
enum Caller<'a> {
    Lent(&'a dyn Calls),
    Shared(Arc<dyn Calls>),
}

impl<'a> std::ops::Deref for Caller<'a> {
    type Target = dyn Calls + 'a;
    fn deref(&self) -> &Self::Target {
        match self {
            Caller::Lent(r) => *r,
            Caller::Shared(r) => &**r,
        }
    }
}

/// What stops a place's calls: lent to it, or shared with it.
enum Stop<'a> {
    Lent(&'a AtomicBool),
    Shared(Arc<AtomicBool>),
}

impl std::ops::Deref for Stop<'_> {
    type Target = AtomicBool;
    fn deref(&self) -> &AtomicBool {
        match self {
            Stop::Lent(s) => s,
            Stop::Shared(s) => s,
        }
    }
}

/// A remote reached through rclone ([`Calls`]), each of its jobs ended when `stop` is set.
pub struct RclonePlace<'a> {
    r: Caller<'a>,
    remote: Remote,
    /// Where a file is fetched to before it is read, and one is sent from whose name rclone
    /// would take for another (made when missing; the caller removes it when done).
    temp: PathBuf,
    stop: Stop<'a>,
    /// The number the next file there is named with: two at once never share one.
    next: AtomicU64,
    /// What rclone says the remote is and can do: asked for until it answers, then kept.
    info: OnceLock<Value>,
    /// That it gave no answer was said in the log.
    info_missed: AtomicBool,
}

impl RclonePlace<'static> {
    /// [`RclonePlace::new`] owning its share of `r` and `stop`: it lives as long as its
    /// holder keeps it.
    pub fn shared(
        r: Arc<dyn Calls>,
        remote: &Remote,
        temp: &Path,
        stop: Arc<AtomicBool>,
    ) -> RclonePlace<'static> {
        RclonePlace::by(Caller::Shared(r), remote, temp, Stop::Shared(stop))
    }
}

impl<'a> RclonePlace<'a> {
    /// `remote` reached through `r`, files read by way of the folder `temp` (a full path);
    /// every call ends promptly once `stop` is set (an error of [`Trouble::Stopped`]).
    pub fn new(
        r: &'a dyn Calls,
        remote: &Remote,
        temp: &Path,
        stop: &'a AtomicBool,
    ) -> RclonePlace<'a> {
        RclonePlace::by(Caller::Lent(r), remote, temp, Stop::Lent(stop))
    }

    fn by(r: Caller<'a>, remote: &Remote, temp: &Path, stop: Stop<'a>) -> RclonePlace<'a> {
        RclonePlace {
            r,
            remote: remote.clone(),
            temp: temp.to_owned(),
            stop,
            next: AtomicU64::new(0),
            info: OnceLock::new(),
            info_missed: AtomicBool::new(false),
        }
    }

    /// `e` with no secret of the remote's in what it says, and its [`Trouble`] told.
    fn said(&self, e: io::Error) -> io::Error {
        if e.kind() == io::ErrorKind::Interrupted {
            return e;
        }
        let text = self.remote.hide(&e.to_string());
        if rc::refused(&text) {
            told(Trouble::Refused, text)
        } else if e.kind() == io::ErrorKind::Other && unreached(&text) {
            told(Trouble::NotReached, text)
        } else {
            reworded(e, text)
        }
    }

    /// `method` run as rclone's job, looked at until it ends (its output, or its error)
    /// or `stop` is set (the job told to stop).
    fn job(&self, method: &str, params: Value) -> io::Result<Value> {
        self.job_watched(method, params, &mut |_| Ok(()))
    }

    /// [`RclonePlace::job`], `look` called with the job's stats group at each look: an
    /// error from it stops the job and is returned.
    fn job_watched(
        &self,
        method: &str,
        params: Value,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Value> {
        self.job_until(&self.stop, method, params, look)
    }

    /// [`RclonePlace::job_watched`], stopped by `stop` instead of the place's own.
    fn job_until(
        &self,
        stop: &AtomicBool,
        method: &str,
        params: Value,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Value> {
        self.job_known(stop, method, params, &mut None, look)
    }

    /// `method` run as a job a stop doesn't end before [`MOVE_GRACE`] has passed since it was
    /// seen; `begun` as [`RclonePlace::job_known`]'s.
    fn job_through(
        &self,
        method: &str,
        params: Value,
        begun: &mut Option<u64>,
    ) -> io::Result<Value> {
        let mut since: Option<Instant> = None;
        self.job_known(&NEVER, method, params, begun, &mut |_| {
            if self.stop.load(Ordering::Relaxed)
                && since.get_or_insert_with(Instant::now).elapsed() >= MOVE_GRACE
            {
                return Err(stopped());
            }
            Ok(())
        })
    }

    /// [`RclonePlace::job_until`], `begun` given the job's number once it has one.
    fn job_known(
        &self,
        stop: &AtomicBool,
        method: &str,
        mut params: Value,
        begun: &mut Option<u64>,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Value> {
        if stop.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        params["_async"] = json!(true);
        let started = self.r.call(method, &params).map_err(|e| self.said(e))?;
        let id = started["jobid"].as_u64().ok_or_else(|| {
            io::Error::other(
                self.remote
                    .hide(&format!("rclone {method}: no job: {started}")),
            )
        })?;
        *begun = Some(id);
        let group = format!("job/{id}");
        let forget = || {
            let _ = self
                .r
                .call("core/stats-delete", &json!({ "group": group.as_str() }));
        };
        let mut waits = Backoff::new(LOOK_FIRST, LOOK_MOST);
        loop {
            let looked = if wait_unless_stopped(waits.next(), stop) {
                look(&group)
            } else {
                Err(stopped())
            };
            if let Err(e) = looked {
                let _ = self.r.call("job/stop", &json!({ "jobid": id }));
                return Err(e);
            }

            let s = self
                .r
                .call("job/status", &json!({ "jobid": id }))
                .map_err(|e| self.said(e))?;
            if s["finished"] == true {
                forget();
                return rc::job_result(method, &s).map_err(|e| self.said(e));
            }
        }
    }

    /// rclone's listing of the folder `dir` with the options `opt`: its entries; `None`
    /// when it isn't there.
    fn list(&self, dir: &str, opt: Value) -> io::Result<Option<Vec<Value>>> {
        self.list_at(&self.remote.fs(folder(dir)?), opt, &mut |_| Ok(()))
    }

    /// The folders of the folder rclone takes as `fs` listed, to see whether it answers: an
    /// error when it doesn't within [`REACH_WAIT`].
    fn answers(&self, fs: &str) -> io::Result<()> {
        let began = Instant::now();
        self.list_at(fs, folders_only(), &mut |_| {
            if began.elapsed() < REACH_WAIT {
                return Ok(());
            }
            Err(told(
                Trouble::NotReached,
                format!(
                    "rclone operations/list: no answer within {} s (the remote can't be \
                     reached: check its address and the network)",
                    REACH_WAIT.as_secs()
                ),
            ))
        })
        .map(drop)
    }

    /// [`RclonePlace::list`] of the folder rclone takes as `fs`, `look` as
    /// [`RclonePlace::job_watched`] calls it.
    fn list_at(
        &self,
        fs: &str,
        opt: Value,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Option<Vec<Value>>> {
        let params = json!({"fs": fs, "remote": "", "opt": opt});
        match self.job_watched("operations/list", params, look) {
            Ok(v) => Ok(Some(v["list"].as_array().cloned().unwrap_or_default())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The file `path` of the remote copied by rclone to the file `name` in the folder
    /// `to` of this machine; `false`: it isn't in the remote.
    fn copy_here(
        &self,
        path: &str,
        to: &str,
        name: &str,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<bool> {
        let (dir, file) = split(path);
        // (`Inplace`: written under the name given, not under one rclone makes up beside it
        // and would leave there if it ended half way.)
        match self.job_watched(
            "operations/copyfile",
            json!({"srcFs": self.remote.fs(dir), "srcRemote": file,
                "dstFs": to, "dstRemote": name, "_config": {"Inplace": true}}),
            look,
        ) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The file `here` streamed into `sink` a piece at a time: its length.
    fn stream(
        &self,
        here: &Path,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<u64> {
        let mut f = File::open(here)?;
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                return Ok(done);
            }
            sink(&buf[..n])?;
            done += n as u64;
        }
    }

    /// What rclone says of the remote (its `operations/fsinfo`), asked of the folder `dir`:
    /// null when it doesn't answer, asked twice, and then asked again the next time. (One
    /// failed call was kept as the answer: a remote that takes `A` and `a` for one name
    /// counted as telling them apart for the rest of the run.)
    fn info(&self, dir: &str) -> &Value {
        static NONE: Value = Value::Null;
        match self.info_asked(dir) {
            Ok(v) => v,
            Err(e) => {
                if !self.info_missed.swap(true, Ordering::Relaxed) {
                    idn_open_protocol::log::log(&format!(
                        "copies: what the remote can do isn't known, the usual is taken: {e}"
                    ));
                }
                &NONE
            }
        }
    }

    /// [`RclonePlace::info`], or why rclone gave none.
    fn info_asked(&self, dir: &str) -> io::Result<&Value> {
        if let Some(v) = self.info.get() {
            return Ok(v);
        }
        let ask = || {
            self.r
                .call("operations/fsinfo", &json!({ "fs": self.remote.fs(dir) }))
        };
        let v = ask().or_else(|_| ask()).map_err(|e| self.said(e))?;
        Ok(self.info.get_or_init(|| v))
    }

    /// What `operations/stat` is asked with for the file at `path`.
    fn stat_of(&self, path: &str) -> Value {
        let (dir, name) = split(path);
        json!({"fs": self.remote.fs(dir), "remote": name,
            "opt": {"noMimeType": true, "noModTime": true}})
    }

    /// Whether the remote moves a file by itself, or copies one, with no bytes passing
    /// through here (taken to when rclone doesn't say).
    fn moves(&self) -> bool {
        let can = &self.info("")["Features"];
        can["Move"] != false || can["Copy"] != false
    }

    /// Whether the folder `path` is there, under that name or one the remote takes for it;
    /// asked after a stop too.
    fn has_folder(&self, path: &str) -> io::Result<bool> {
        let (dir, name) = split(path);
        let params = json!({"fs": self.remote.fs(dir), "remote": "", "opt": folders_only()});
        let found = match self.job_through("operations/list", params, &mut None) {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let ignores_case = self.ignores_case();
        Ok(found["list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|x| x["IsDir"] == true)
            .filter_map(|x| x["Name"].as_str())
            .any(|n| n == name || (ignores_case && n.to_lowercase() == name.to_lowercase())))
    }

    /// Whether the remote moves a whole folder by itself, in one step.
    fn moves_whole_folders(&self) -> bool {
        self.info("")["Features"]["DirMove"] == true
    }

    /// What a job that failed or was stopped (`begun`, when it got that far) left of a file at
    /// `path`, where none was before it, removed: a short file under a real name would be
    /// taken for the whole one. After a stop too. One that can't be removed is logged, and is
    /// the next copy's to replace.
    fn remove_short(&self, path: &str, begun: Option<u64>) {
        // (rclone may still be ending the job: what it leaves is there only then.)
        if let Some(id) = begun {
            let ending = || {
                let status = self.r.call("job/status", &json!({ "jobid": id }));
                status.is_ok_and(|s| s["finished"] != true)
            };
            let since = Instant::now();
            while since.elapsed() < MOVE_GRACE && ending() {
                std::thread::sleep(STOP_STEP);
            }
        }
        let params = json!({"fs": self.remote.fs(""), "remote": path});
        match self.job_through("operations/deletefile", params, &mut None) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                idn_open_protocol::log::log(&format!(
                    "copies: {path}: cut short, and what came of it can't be removed: {e}"
                ));
            }
            _ => {}
        }
    }

    /// The file `from` sent to `path` as it is, not by way of another name: one cut short
    /// may leave part of itself there. `begun` as [`RclonePlace::job_known`]'s.
    fn send(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        begun: &mut Option<u64>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let size = std::fs::metadata(from)?.len();
        let plain = as_rclone_takes(from).is_some();
        let here = if plain {
            from.to_owned()
        } else {
            self.stand_in(from, with.modified)?
        };
        let (dir, name) = (here.parent(), here.file_name());
        let params = json!({
            "srcFs": dir.unwrap_or(Path::new("")).to_string_lossy(),
            "srcRemote": name.unwrap_or_default().to_string_lossy(),
            // (The remote's top and the whole path, as everywhere a file is written: rclone
            // keeps one view of the remote's folders for all of them.)
            "dstFs": self.remote.fs(""), "dstRemote": path,
            "_config": {"Inplace": true}});
        let method = "operations/copyfile";
        let sent = self.job_known(&self.stop, method, params, begun, &mut |group| {
            // (What it has so far; not known now: as none, and asked at the next look.)
            let bytes = self
                .r
                .call("core/stats", &json!({ "group": group }))
                .ok()
                .and_then(|s| s["bytes"].as_u64())
                .unwrap_or(0);
            if moved(bytes.min(size), size) {
                Ok(())
            } else {
                Err(stopped())
            }
        });
        if !plain {
            remove_left(&here);
        }
        sent?;
        if moved(size, size) {
            Ok(())
        } else {
            Err(stopped())
        }
    }

    /// The file `from`, whose path rclone would take for another, under a plain name in the
    /// temporary folder: a second name of it, or else a copy.
    fn stand_in(&self, from: &Path, modified: Option<u64>) -> io::Result<PathBuf> {
        std::fs::create_dir_all(&self.temp)?;
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let here = self.temp.join(format!("{SENDING}-{n}"));
        // (One left by a program that was killed.)
        let _ = std::fs::remove_file(&here);
        if std::fs::hard_link(from, &here).is_err() {
            std::fs::copy(from, &here)?;
            if let Some(m) = modified {
                let f = File::options().write(true).open(&here)?;
                f.set_modified(UNIX_EPOCH + Duration::from_secs(m))?;
            }
        }
        Ok(here)
    }

    /// The file `from` sent under the name `new`, which is removed again when that fails
    /// (not after a stop: it is the next copy's to remove).
    fn send_as(
        &self,
        new: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let sent = self.send(new, from, with, &mut None, moved);
        sent.inspect_err(|e| {
            if super::trouble(e) != Trouble::Stopped {
                let _ = self.remove(new);
            }
        })
    }
}

/// The size of the file rclone's `operations/stat` was asked for; `None`: there is none.
fn stat_size(answer: io::Result<Value>) -> io::Result<Option<u64>> {
    match answer {
        Ok(v) if v["item"].is_object() && v["item"]["IsDir"] != true => {
            let size = v["item"]["Size"].as_i64().filter(|s| *s > 0).unwrap_or(0);
            Ok(Some(size as u64))
        }
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The refusal of `path`, which is none.
fn bad_path(path: &str) -> io::Error {
    told(
        Trouble::BadPath,
        format!("{path}: not a path in the destination"),
    )
}

/// `dir` as a folder of the remote ("" its top), no `/` at either end.
fn folder(dir: &str) -> io::Result<&str> {
    let dir = dir.trim_matches('/');
    if dir.is_empty() || is_path(dir) {
        Ok(dir)
    } else {
        Err(bad_path(dir))
    }
}

/// `path` as a file of the remote.
fn file(path: &str) -> io::Result<&str> {
    let path = path.trim_matches('/');
    if is_path(path) {
        Ok(path)
    } else {
        Err(bad_path(path))
    }
}

/// What a look at a remote's folders asks for: their names only.
fn folders_only() -> Value {
    json!({"dirsOnly": true, "noMimeType": true, "noModTime": true})
}

/// The folder `dir` of this machine as rclone is given it: `None` when rclone would take
/// it for another one (a name with a character that stands, for rclone, for one a system
/// can't hold: full-width forms, pictures of control characters), or it isn't text.
fn as_rclone_takes(dir: &Path) -> Option<&str> {
    let stands_for =
        |c: char| matches!(c, '\u{ff00}'..='\u{ffef}' | '\u{2400}'..='\u{243f}' | '\u{201b}');
    dir.to_str().filter(|d| !d.contains(stands_for))
}

/// The file `at` of a job that was stopped removed: tried for a second, while rclone lets
/// go of it (some systems don't remove a file that is open).
fn remove_left(at: &Path) {
    for _ in 0..10 {
        match std::fs::remove_file(at) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => std::thread::sleep(STOP_STEP),
            _ => return,
        }
    }
}

/// The name of a file rclone fetches into the folder it is for ([`Place::read_into`]):
/// `idn-<16 hex digits>.part`.
const PART_PREFIX: &str = "idn-";
const PART_END: &str = ".part";

/// How long nothing came to such a file before it counts as left behind.
const PART_LEFT: Duration = Duration::from_secs(3600);

/// The files in the folder `dir` itself that a program ended in the middle of a fetch left
/// there, removed: those named as rclone is told to fetch into it, untouched for an hour
/// (another program may be fetching into the same folder). Whatever can't be removed is left.
pub fn clear_parts(dir: &Path) {
    let before = idn_common::epoch::secs().saturating_sub(PART_LEFT.as_secs());
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let digits = name
            .to_str()
            .and_then(|n| n.strip_prefix(PART_PREFIX)?.strip_suffix(PART_END));
        let ours =
            digits.is_some_and(|d| d.len() == 16 && d.bytes().all(|b| b.is_ascii_hexdigit()));
        if ours
            && e.metadata()
                .is_ok_and(|m| m.is_file() && super::folder::last_touched(&m) < before)
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Whether rclone's error `text` says that no connection was made or that it broke off.
fn unreached(text: &str) -> bool {
    let text = text.to_lowercase();
    [
        "connection refused",
        "actively refused",
        "connection reset",
        "forcibly closed",
        "i/o timeout",
        "no route to host",
        "network is unreachable",
        "no such host",
    ]
    .iter()
    .any(|s| text.contains(s))
}

/// Waits `d`, or until `stop` is set: whether the whole wait passed without a stop.
pub fn wait_unless_stopped(d: Duration, stop: &AtomicBool) -> bool {
    let end = Instant::now() + d;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(STOP_STEP));
    }
}

/// The path of an entry of rclone's `operations/list` answer.
fn path_of(x: &Value) -> Option<&str> {
    x["Path"].as_str().or(x["Name"].as_str())
}

/// The hashes of kind `kind` in rclone's `operations/list` answer, by path: those of the
/// files it gave one for.
fn listed_sums(list: &[Value], kind: &str) -> Sums {
    list.iter()
        .filter(|x| x["IsDir"] != true)
        .filter_map(|x| {
            let (_, h) = x["Hashes"].as_object()?.iter().find(|(n, _)| {
                let n: String = n.chars().filter(|c| *c != '-').collect();
                n.eq_ignore_ascii_case(kind)
            })?;
            let h = h.as_str().filter(|h| !h.is_empty())?;
            Some((path_of(x)?.to_owned(), h.to_ascii_lowercase()))
        })
        .collect()
}

/// The hashes in rclone's `operations/hashsum` answer (`hashsum: ["HASH  PATH", …]`), by
/// path: only those read (hex; not `ERROR` or `UNSUPPORTED`).
fn hashsums(v: &Value) -> Sums {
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

impl Place for RclonePlace<'_> {
    /// The remote's top (a Drive folder, a share's folder) listed, not `under` in it: that
    /// one is often not there yet, and a remote refusing the sign-in may answer a look at a
    /// folder path with "is a file". A top that isn't there yet is fine; a refused sign-in
    /// is never taken for that.
    ///
    /// A key allowed only under a prefix may be refused at the top though it may list and
    /// write `under`: when the top is refused, `under` is listed instead, and the top's
    /// refusal said only when that fails too.
    fn reach(&self, under: &str) -> io::Result<()> {
        self.remote.mounted()?;
        let Err(e) = self.answers(&self.remote.fs("")) else {
            return Ok(());
        };
        if super::trouble(&e) == Trouble::Refused && !under.trim_matches('/').is_empty() {
            return match self.answers(&self.remote.fs(folder(under)?)) {
                Ok(()) => Ok(()),
                Err(f) if super::trouble(&f) == Trouble::Stopped => Err(f),
                Err(_) => Err(e),
            };
        }
        if e.to_string().contains("is a file not a directory") {
            // (Asked again as a folder, its path ending in `/`: a sign-in the remote
            // refuses is said as that, not taken for a file.)
            return match self.answers(&format!("{}/", self.remote.fs(""))) {
                Err(f) if matches!(super::trouble(&f), Trouble::Refused | Trouble::Stopped) => {
                    Err(f)
                }
                _ => {
                    let text = format!(
                        "{e} (the remote's folder names a file, or the remote refused the \
                         sign-in: check the keys)"
                    );
                    Err(reworded(e, text))
                }
            };
        }
        Err(e)
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let opt = json!({"recurse": true, "filesOnly": true, "noMimeType": true});
        let list = self.list(dir, opt)?.unwrap_or_default();
        let mut odd = PassedOver::default();
        for x in list.iter().filter(|x| x["IsDir"] != true) {
            let Some(path) = path_of(x) else {
                continue;
            };
            if !is_path(path) {
                odd.note(path);
                continue;
            }
            each(Entry {
                path: path.to_owned(),
                size: x["Size"].as_i64().filter(|s| *s > 0).unwrap_or(0) as u64,
                modified: x["ModTime"].as_str().and_then(rfc3339).unwrap_or(0),
            })?;
        }
        odd.say(dir);
        Ok(())
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut names: Vec<String> = self
            .list(dir, folders_only())?
            .unwrap_or_default()
            .iter()
            .filter(|x| x["IsDir"] == true)
            .filter_map(|x| x["Name"].as_str())
            .filter(|n| is_path(n))
            .map(str::to_owned)
            .collect();
        names.sort();
        Ok(names)
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        stat_size(self.job("operations/stat", self.stat_of(file(path)?)))
    }

    /// (Its time is the file's own, which rclone gives it. A remote that moves no file by
    /// itself is sent a new one under its own name at once.)
    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let path = file(path)?;
        if !self.moves() && self.size(path)?.is_none() {
            let mut begun = None;
            let sent = self.send(path, from, with, &mut begun, moved);
            return sent.inspect_err(|_| self.remove_short(path, begun));
        }
        let new = temp_path(path, PARTIAL);
        self.send_as(&new, from, with, moved)?;
        self.rename(&new, path).inspect_err(|_| {
            let _ = self.remove(&new);
        })
    }

    fn replace(
        &self,
        path: &str,
        keep: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let (path, keep) = (file(path)?, file(keep)?);
        let new = temp_path(path, REPLACING);
        self.send_as(&new, from, with, moved)?;
        swap(self, &new, path, keep)
    }

    /// (Made after a stop too, and let end for [`MOVE_GRACE`]: a file is never left between
    /// two names by it. A remote that moves no file by itself has it sent anew by rclone: one
    /// cut short where no file was is removed again, the file still being at `from`.)
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (from, to) = (file(from)?, file(to)?);
        let there = |path: &str| {
            stat_size(self.job_through("operations/stat", self.stat_of(path), &mut None))
        };
        let fresh = !self.moves() && there(to).is_ok_and(|n| n.is_none());
        let top = self.remote.fs("");
        let params = json!({"srcFs": top, "srcRemote": from, "dstFs": top, "dstRemote": to});
        let mut begun = None;
        self.job_through("operations/movefile", params, &mut begun)
            .map(drop)
            .inspect_err(|_| {
                if fresh && there(from).is_ok_and(|n| n.is_some()) {
                    self.remove_short(to, begun);
                }
            })
    }

    /// (Asked before it begins only.)
    fn rename_unless(
        &self,
        from: &str,
        to: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) || stop() {
            return Err(stopped());
        }
        self.rename(from, to)
    }

    /// (Asked before it begins, and between files. One step let end as [`Place::rename`]'s
    /// is. rclone would move the files into a folder that is at `to`, over those there: never
    /// asked then.)
    fn rename_folder(
        &self,
        from: &str,
        to: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        let (from, to) = (file(from)?, file(to)?);
        if stop() {
            return Err(stopped());
        }
        if !self.moves_whole_folders() || !self.has_folder(from)? || self.has_folder(to)? {
            return super::folder_by_files(self, from, to, stop);
        }
        let params = json!({"srcFs": self.remote.fs(from), "dstFs": self.remote.fs(to),
            "createEmptySrcDirs": true, "deleteEmptySrcDirs": true});
        self.job_through("sync/move", params, &mut None).map(drop)
    }

    fn renames_folders(&self) -> bool {
        self.moves_whole_folders() || self.moves()
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        let params = json!({"fs": self.remote.fs(""), "remote": file(path)?});
        match self.job("operations/deletefile", params) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn tidy(&self, dir: &str, stop: &mut dyn FnMut() -> bool) -> io::Result<()> {
        let params = json!({"fs": self.remote.fs(folder(dir)?), "remote": "", "leaveRoot": true});
        self.job_watched("operations/rmdirs", params, &mut |_| {
            if stop() { Err(stopped()) } else { Ok(()) }
        })
        .map(drop)
    }

    fn at_once(&self) -> usize {
        AT_ONCE
    }

    fn ignores_case(&self) -> bool {
        self.info("")["Features"]["CaseInsensitive"] == true
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        self.remove_all_unless(dir, &|| false)
    }

    /// (One job of rclone's, told to stop: it deletes file by file and ends between two, but
    /// for a remote that removes a folder in one step.)
    fn remove_all_unless(&self, dir: &str, stop: &dyn Fn() -> bool) -> io::Result<()> {
        let dir = folder(dir)?;
        if dir.is_empty() {
            return Err(top_kept());
        }
        if stop() {
            return Err(stopped());
        }
        let params = json!({"fs": self.remote.fs(dir), "remote": ""});
        match self.job_watched("operations/purge", params, &mut |_| {
            if stop() { Err(stopped()) } else { Ok(()) }
        }) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// (By the time the remote gives each, one that gives none left alone; and only what is
    /// still there, as large as it was, after [`FINISHING`].)
    fn clear_unfinished(
        &self,
        dir: &str,
        before: u64,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<usize> {
        let mut old = Vec::new();
        self.files(dir, &mut |e| {
            if stop() {
                return Err(stopped());
            }
            if (1..before).contains(&e.modified) && super::on_its_way(&e.path) {
                old.push((join(dir, &e.path), e.size));
            }
            Ok(())
        })?;
        if old.is_empty() {
            return Ok(0);
        }
        let since = Instant::now();
        while since.elapsed() < FINISHING {
            if stop() || !wait_unless_stopped(STOP_STEP, &self.stop) {
                return Err(stopped());
            }
        }
        let mut cleared = 0;
        for (path, size) in &old {
            if stop() {
                return Err(stopped());
            }
            if self.size(path)? != Some(*size) {
                continue;
            }
            // (Its place empty: whole, and maybe the only copy.)
            if let Some(file) = super::replaced_by(path)
                && self.size(file)?.is_none()
            {
                continue;
            }
            self.remove(path)?;
            cleared += 1;
        }
        Ok(cleared)
    }

    /// (Fetched whole into the temporary folder by rclone, then read from there: the
    /// file there is removed in every case.)
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let path = file(path)?;
        if self.stop.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        std::fs::create_dir_all(&self.temp)?;
        let local = format!("{FETCHED}-{}", self.next.fetch_add(1, Ordering::Relaxed));
        let here = self.temp.join(&local);
        let temp = self.temp.to_string_lossy();
        let out = match self.copy_here(path, &temp, &local, &mut |_| Ok(())) {
            Ok(true) => self.stream(&here, sink).map(Some),
            Ok(false) => Ok(None),
            Err(e) => Err(e),
        };
        remove_left(&here);
        out
    }

    /// (A share and Drive do; another remote as rclone says.)
    fn keeps_times(&self) -> bool {
        self.info("")["Precision"]
            .as_i64()
            .is_none_or(|p| p <= TIMES_WITHIN)
    }

    /// (A remote that only has no answer is used as the usual one.)
    fn known(&self) -> io::Result<()> {
        match self.info_asked("") {
            Err(e) if super::trouble(&e) == Trouble::NotReached => Err(e),
            _ => Ok(()),
        }
    }

    /// (rclone's `operations/about`: a remote that has no such question can't tell.)
    fn space(&self) -> io::Result<Option<Space>> {
        let v = match self.job("operations/about", json!({ "fs": self.remote.fs("") })) {
            Ok(v) => v,
            Err(e) if e.to_string().contains("doesn't support about") => return Ok(None),
            Err(e) => return Err(e),
        };
        let space = Space {
            used: v["used"].as_u64(),
            free: v["free"].as_u64(),
            total: v["total"].as_u64(),
        };
        Ok(Some(space).filter(|s| *s != Space::default()))
    }

    /// (Fetched by rclone into the file's own folder, so a large one takes its room once,
    /// on the disk it is for, and what came is told as it comes.)
    fn read_into(
        &self,
        path: &str,
        to: &Path,
        got: &mut dyn FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let path = file(path)?;
        let Some((dir, folder)) = to
            .parent()
            .and_then(|d| Some((d, as_rclone_takes(d).filter(|d| !d.is_empty())?)))
        else {
            let mut out = File::create_new(to)?;
            return self.read(path, &mut |b| {
                io::Write::write_all(&mut out, b)?;
                got(b.len())
            });
        };
        // (A name of its own: the file's may hold what rclone writes otherwise.)
        let name = format!(
            "{PART_PREFIX}{}{PART_END}",
            idn_open_protocol::random::token_hex(8)
        );
        let here = dir.join(&name);
        let mut told = 0u64;
        let copied = self.copy_here(path, folder, &name, &mut |group| {
            // (What it has so far; not known now: asked at the next look.)
            let bytes = self
                .r
                .call("core/stats", &json!({ "group": group }))
                .ok()
                .and_then(|s| s["bytes"].as_u64())
                .unwrap_or(0);
            let more = bytes.saturating_sub(told);
            if more > 0 {
                told = bytes;
                got(more as usize)?;
            }
            Ok(())
        });
        let out = match copied {
            Ok(true) => std::fs::metadata(&here).and_then(|m| {
                let rest = m.len().saturating_sub(told);
                if rest > 0 {
                    got(rest as usize)?;
                }
                std::fs::rename(&here, to)?;
                Ok(Some(m.len()))
            }),
            Ok(false) => Ok(None),
            Err(e) => Err(e),
        };
        remove_left(&here);
        out
    }

    fn kept_sums(&self, dir: &str) -> io::Result<Option<(String, Sums)>> {
        let dir = folder(dir)?;
        let Some(kind) = rc::pick_hash(self.info(dir)) else {
            return Ok(None);
        };
        let opt = json!({"recurse": true, "filesOnly": true, "noMimeType": true,
            "noModTime": true, "showHash": true, "hashTypes": [kind]});
        let list = self.list(dir, opt)?.unwrap_or_default();
        let sums = listed_sums(&list, &kind);
        Ok(Some((kind, sums)))
    }

    fn read_sums(&self, dir: &str, kind: &str) -> io::Result<Option<Sums>> {
        let v = self.job(
            "operations/hashsum",
            json!({"fs": self.remote.fs(folder(dir)?), "hashType": kind, "download": true}),
        )?;
        Ok(Some(hashsums(&v)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Stand, rfc3339_east};
    use idn_common::testing::TempDir;

    fn put(root: &Path, path: &str, data: &[u8], modified: u64) {
        idn_common::testing::put_file(root, path, data, Some(modified));
    }

    fn remote(root: &Path) -> Remote {
        Remote::Folder {
            path: root.to_string_lossy().into_owned(),
            mount: None,
            create: false,
        }
    }

    /// 2030-01-02 00:00:00, in seconds.
    const JAN2: u64 = 21_916 * 86_400;

    /// A copy of a machine's media under `IDN/media/box`, with a run's `removed`.
    fn a_copy(root: &Path) {
        for (path, data, modified) in [
            ("current/intro.mp4", &b"video bytes"[..], JAN2),
            ("current/songs/a.wav", b"sound", JAN2 + 60),
            ("removed/2030-01-03/030405/songs/a.wav", b"old", JAN2 - 60),
        ] {
            put(root, &format!("IDN/media/box/{path}"), data, modified);
        }
    }

    fn all_files(p: &RclonePlace, dir: &str) -> io::Result<Vec<Entry>> {
        let mut out = Vec::new();
        p.files(dir, &mut |e| {
            out.push(e);
            Ok(())
        })?;
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// The stand-in's times are read back as they were given.
    #[test]
    fn times_as_rclone_writes_them() {
        assert_eq!(rfc3339(&rfc3339_east(JAN2 + 7)), Some(JAN2 + 7));
    }

    #[test]
    fn hashes_as_rclone_writes_them() {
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
        let l = json!([
            {"Path": "a.mp4", "Name": "a.mp4", "Size": 10, "IsDir": false,
                "Hashes": {"SHA-1": "AA"}},
            {"Path": "b.mp4", "Name": "b.mp4", "Size": 10, "IsDir": false,
                "Hashes": {"SHA-1": ""}},
            {"Path": "d", "Name": "d", "Size": -1, "IsDir": true}
        ]);
        let l = listed_sums(l.as_array().unwrap(), "sha1");
        assert_eq!(l.len(), 1);
        assert_eq!(l["a.mp4"], "aa");
    }

    #[test]
    fn one_that_owns_its_rclone_and_the_room_it_tells() {
        let d = TempDir::new("place-rclone-shared");
        let root = d.join("remote");
        a_copy(&root);
        let open = |about: Option<Value>| -> Box<dyn Place> {
            let r = Arc::new(Stand {
                about,
                ..Stand::default()
            });
            let stop = Arc::new(AtomicBool::new(false));
            Box::new(RclonePlace::shared(r, &remote(&root), &d.join("tmp"), stop))
        };
        // Only what the remote says; what it leaves out isn't 0.
        let p = open(Some(json!({"total": 100, "used": 30, "trashed": 4})));
        p.reach("IDN").unwrap();
        assert_eq!(
            p.space().unwrap(),
            Some(Space {
                used: Some(30),
                free: None,
                total: Some(100),
            })
        );
        assert_eq!(open(Some(json!({}))).space().unwrap(), None);
        // (One that has no such question.)
        assert_eq!(open(None).space().unwrap(), None);
    }

    #[test]
    fn files_and_folders_with_sizes_and_times() {
        let d = TempDir::new("place-rclone-list");
        let root = d.join("remote");
        a_copy(&root);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        p.reach("IDN").unwrap();
        let files = all_files(&p, "IDN/media/box/current").unwrap();
        assert_eq!(
            files,
            [
                Entry {
                    path: "intro.mp4".into(),
                    size: 11,
                    modified: JAN2
                },
                Entry {
                    path: "songs/a.wav".into(),
                    size: 5,
                    modified: JAN2 + 60
                },
            ]
        );
        assert_eq!(
            all_files(&p, "/IDN/media/box/removed/").unwrap()[0].path,
            "2030-01-03/030405/songs/a.wav"
        );
        assert_eq!(p.folders("IDN/media/box").unwrap(), ["current", "removed"]);
        assert_eq!(p.folders("").unwrap(), ["IDN"]);
        // Not there: no files, no folders.
        assert!(all_files(&p, "IDN/media/other").unwrap().is_empty());
        assert!(p.folders("IDN/nowhere").unwrap().is_empty());
        // Not a path in the destination.
        assert!(p.folders("IDN/../x").is_err());
        assert!(p.keeps_times());
        // One file asked for.
        let at = |f: &str| p.size(&format!("IDN/media/box/current/{f}")).unwrap();
        assert_eq!(at("intro.mp4"), Some(11));
        assert_eq!((at("gone.mp4"), at("songs")), (None, None));
        // Each a job, looked at and its stats dropped.
        let calls = r.calls();
        assert!(
            calls
                .iter()
                .all(|(m, p)| m != "operations/list" || p["_async"] == true)
        );
        assert!(calls.iter().any(|(m, _)| m == "core/stats-delete"));
        let listed = calls
            .iter()
            .find(|(m, p)| m == "operations/list" && p["opt"]["recurse"] == true)
            .unwrap();
        assert_eq!(listed.1["opt"]["filesOnly"], true);
        assert!(listed.1["opt"].get("noModTime").is_none());
    }

    #[test]
    fn a_file_read_whole_or_none() {
        let d = TempDir::new("place-rclone-read");
        let root = d.join("remote");
        a_copy(&root);
        let big: Vec<u8> = (0..CHUNK * 2 + 17).map(|i| (i % 251) as u8).collect();
        put(&root, "IDN/media/box/current/big.mov", &big, JAN2);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let temp = d.join("tmp");
        let p = RclonePlace::new(&r, &remote(&root), &temp, &stop);
        let mut got = Vec::new();
        let n = p
            .read("IDN/media/box/current/songs/a.wav", &mut |b| {
                got.extend_from_slice(b);
                Ok(())
            })
            .unwrap();
        assert_eq!((n, got.as_slice()), (Some(5), b"sound".as_slice()));
        let mut got = Vec::new();
        let mut pieces = 0;
        let n = p
            .read("IDN/media/box/current/big.mov", &mut |b| {
                pieces += 1;
                got.extend_from_slice(b);
                Ok(())
            })
            .unwrap();
        assert_eq!(n, Some(big.len() as u64));
        assert!(got == big && pieces >= 3);
        // Not there.
        assert_eq!(
            p.read("IDN/media/box/current/gone.mp4", &mut |_| Ok(()))
                .unwrap(),
            None
        );
        assert!(p.read("IDN/../etc", &mut |_| Ok(())).is_err());
        // An error from the sink ends the read.
        let e = p
            .read("IDN/media/box/current/big.mov", &mut |_| {
                Err(io::Error::other("full"))
            })
            .unwrap_err();
        assert_eq!(e.to_string(), "full");
        // Nothing left in the temporary folder; nothing written in the remote.
        assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);
        for (m, p) in r.calls() {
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
    }

    #[test]
    fn a_file_brought_here_is_written_once_where_it_goes() {
        let d = TempDir::new("place-rclone-into");
        let root = d.join("remote");
        a_copy(&root);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let temp = d.join("tmp");
        let p = RclonePlace::new(&r, &remote(&root), &temp, &stop);
        // (The second folder's name holds what rclone writes otherwise: by the temporary
        // folder then.)
        for folder in ["here", "f\u{ff1a}r"] {
            let dir = d.join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            let to = dir.join("intro.mp4.part");
            let mut came = 0;
            let n = p
                .read_into("IDN/media/box/current/intro.mp4", &to, &mut |n| {
                    came += n;
                    Ok(())
                })
                .unwrap();
            assert_eq!((n, came), (Some(11), 11));
            assert_eq!(std::fs::read(&to).unwrap(), b"video bytes");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
            assert_eq!(temp.exists(), folder != "here");
        }
        // Its caller ends it: the error given back, nothing left.
        let dir = d.join("here");
        let e = p
            .read_into(
                "IDN/media/box/current/intro.mp4",
                &dir.join("b.part"),
                &mut |_| Err(io::Error::other("enough")),
            )
            .unwrap_err();
        assert_eq!(e.to_string(), "enough");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // One that isn't there; a file brought whole under its own name.
        let mut go_on = |_: u64, _: u64| true;
        assert!(!p.fetch("IDN/none", &dir.join("x"), &mut go_on).unwrap());
        assert!(
            p.fetch(
                "IDN/media/box/current/songs/a.wav",
                &dir.join("a.wav"),
                &mut go_on
            )
            .unwrap()
        );
        assert_eq!(std::fs::read(dir.join("a.wav")).unwrap(), b"sound");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn a_stop_ends_a_job_and_a_read() {
        let d = TempDir::new("place-rclone-stop");
        let root = d.join("remote");
        a_copy(&root);
        // rclone's jobs never end.
        let r = Stand {
            hang: true,
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        let temp = d.join("tmp");
        let s = stop.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            s.store(true, Ordering::Relaxed);
        });
        let began = Instant::now();
        let p = RclonePlace::new(&r, &remote(&root), &temp, &stop);
        let e = all_files(&p, "IDN").unwrap_err();
        assert_eq!(super::super::trouble(&e), Trouble::Stopped);
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(began.elapsed() < Duration::from_secs(2));
        assert!(r.methods().iter().any(|m| m == "job/stop"));
        t.join().unwrap();
        // Stopped already: nothing asked of rclone.
        let before = r.methods().len();
        let e = p
            .read("IDN/media/box/current/intro.mp4", &mut |_| Ok(()))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert_eq!(r.methods().len(), before);
        // A stop between the pieces of a file read: the rest not given, the file here
        // removed.
        let big = vec![7u8; CHUNK * 3];
        put(&root, "IDN/media/box/current/big.mov", &big, JAN2);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let p = RclonePlace::new(&r, &remote(&root), &temp, &stop);
        let mut pieces = 0;
        let e = p
            .read("IDN/media/box/current/big.mov", &mut |_| {
                pieces += 1;
                stop.store(true, Ordering::Relaxed);
                Ok(())
            })
            .unwrap_err();
        assert_eq!((e.kind(), pieces), (io::ErrorKind::Interrupted, 1));
        assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);
    }

    /// A folder's removal under way ends when told to, rclone's job with it; one told before it
    /// began asks nothing of rclone, and one never told removes the folder.
    #[test]
    fn a_folders_removal_ends_when_told() {
        let d = TempDir::new("place-rclone-remove-stop");
        let root = d.join("remote");
        a_copy(&root);
        let removed = "IDN/media/box/removed";
        let r = Stand {
            hang: true,
            ..Default::default()
        };
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &NEVER);
        let e = p.remove_all_unless(removed, &|| true).unwrap_err();
        assert_eq!(super::super::trouble(&e), Trouble::Stopped);
        assert!(r.methods().is_empty());
        // (Asked before the job, then at each look at it.)
        let asked = std::cell::Cell::new(0);
        let e = p
            .remove_all_unless(removed, &|| asked.replace(asked.get() + 1) >= 2)
            .unwrap_err();
        assert_eq!(super::super::trouble(&e), Trouble::Stopped);
        let calls = r.calls();
        assert_eq!(calls[0].0, "operations/purge");
        let (last, with) = calls.last().unwrap();
        assert_eq!((last.as_str(), &with["jobid"]), ("job/stop", &json!(1)));
        let r = Stand::default();
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &NEVER);
        p.remove_all_unless(removed, &|| false).unwrap();
        assert!(!root.join(removed).exists());
        assert!(root.join("IDN/media/box/current/intro.mp4").exists());
    }

    #[test]
    fn files_are_put_moved_and_removed_one_at_a_time() {
        let d = TempDir::new("place-rclone-write");
        let root = d.join("remote");
        a_copy(&root);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        let from = root.join("IDN/media/box/current/intro.mp4");
        let body = |path: &str| std::fs::read(root.join(path)).ok();
        // Never the top, nor what isn't a path.
        for bad in ["", "/", "IDN/../.."] {
            assert!(p.remove(bad).is_err() && p.rename("IDN", bad).is_err());
            let e = p.remove_all(bad).unwrap_err();
            assert_eq!(super::super::trouble(&e), Trouble::BadPath, "{bad:?}");
        }
        assert!(r.methods().is_empty());
        assert!(from.exists());
        // A folder whole; one already gone is no error.
        p.remove_all("IDN/media/box/removed").unwrap();
        p.remove_all("IDN/media/box/removed").unwrap();
        assert_eq!(p.folders("IDN/media/box").unwrap(), ["current"]);
        assert!(from.exists());
        // A file sent under a name of its own, then given its own; its time with it. One
        // whose name rclone would take for another goes by way of the temporary folder.
        put(&d, "src/new.txt", b"new", JAN2);
        put(&d, "src/f\u{ff0f}r.txt", b"far", JAN2);
        let mut told = (0, 0);
        for (name, text) in [("new.txt", &b"new"[..]), ("f\u{ff0f}r.txt", b"far")] {
            let to = format!("x/{name}");
            let here = d.join("src").join(name);
            p.put(&to, &here, PutAs::default(), &mut |n, of| {
                told = (n, of);
                true
            })
            .unwrap();
            assert_eq!((body(&to).as_deref(), told), (Some(text), (3, 3)));
        }
        assert!(
            all_files(&p, "x")
                .unwrap()
                .iter()
                .all(|e| e.modified == JAN2)
        );
        assert_eq!(std::fs::read_dir(d.join("tmp")).unwrap().count(), 0);
        let calls = r.calls();
        let sent: Vec<&Value> = calls
            .iter()
            .filter(|(m, _)| m == "operations/copyfile")
            .map(|(_, p)| &p["dstRemote"])
            .collect();
        assert!(sent.iter().all(|n| n.as_str().unwrap().ends_with(PARTIAL)));
        // One in the place of another, which is kept.
        put(&d, "src/new.txt", b"newer", JAN2 + 9);
        let here = d.join("src/new.txt");
        let with = PutAs::default();
        p.replace("x/new.txt", "old/1/new.txt", &here, with, &mut |_, _| true)
            .unwrap();
        assert_eq!(body("x/new.txt").as_deref(), Some(&b"newer"[..]));
        assert_eq!(body("old/1/new.txt").as_deref(), Some(&b"new"[..]));
        // Moved and removed; one already gone is no error to remove. The folder left empty
        // goes when asked for.
        p.rename("old/1/new.txt", "y/new.txt").unwrap();
        p.remove("y/new.txt").unwrap();
        p.remove("y/new.txt").unwrap();
        let e = p.rename("y/new.txt", "y/b").unwrap_err();
        assert_eq!(super::super::trouble(&e), Trouble::NotThere);
        p.tidy("old", &mut || false).unwrap();
        assert!(root.join("old").is_dir() && !root.join("old/1").exists());
        assert_eq!(all_files(&p, "x").unwrap().len(), 2);
        // A file here that is gone.
        let e = p.put("x/z", &d.join("src/none"), with, &mut |_, _| true);
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    /// What another machine left half sent goes once old enough, by the time the remote
    /// gives, but for a whole file whose place is empty.
    #[test]
    fn files_left_half_sent_go_once_old_enough() {
        let d = TempDir::new("place-rclone-unfinished");
        let root = d.join("remote");
        let old = ["in/a/x.0123abcd.partial", "in/a/y.0123abcd.new.partial"];
        let kept = [
            "in/a/y",
            "in/a/own.partial",
            "in/a/gone.0123abcd.new.partial",
            "out/x.0123abcd.partial",
        ];
        for path in old.iter().chain(&kept) {
            put(&root, path, b"ha", JAN2);
        }
        let young = "in/a/z.0123abcd.partial";
        put(&root, young, b"ha", JAN2 + 100);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        let clear = |before, end: bool| p.clear_unfinished("in", before, &|| end);
        assert_eq!(clear(JAN2, false).unwrap(), 0);
        let e = clear(JAN2 + 50, true).unwrap_err();
        assert_eq!(super::super::trouble(&e), Trouble::Stopped);
        assert!(old.iter().all(|f| root.join(f).exists()));
        assert_eq!(clear(JAN2 + 50, false).unwrap(), 2);
        assert!(old.iter().all(|f| !root.join(f).exists()));
        assert!(kept.iter().all(|f| root.join(f).exists()));
        assert!(root.join(young).exists());
        // One that got its name while it was watched is no trouble.
        let left = "in/a/late.0123abcd.partial";
        put(&root, left, b"ha", JAN2);
        std::thread::scope(|t| {
            t.spawn(|| {
                std::thread::sleep(Duration::from_millis(80));
                std::fs::rename(root.join(left), root.join("in/a/late")).unwrap();
            });
            assert_eq!(clear(JAN2 + 50, false).unwrap(), 0);
        });
        assert!(root.join("in/a/late").exists());
    }

    #[test]
    fn what_a_remote_can_do_is_as_rclone_says() {
        let d = TempDir::new("place-rclone-info");
        let root = d.join("remote");
        std::fs::create_dir_all(&root).unwrap();
        put(&d, "src/a", b"a", JAN2);
        let stop = AtomicBool::new(false);
        let r = Stand {
            info: Some(json!({"Precision": 3_153_600_000_000_000_000i64,
                "Features": {"Move": false, "Copy": false, "CaseInsensitive": true}})),
            ..Default::default()
        };
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        assert!(!p.keeps_times() && p.ignores_case());
        assert!(!p.renames_folders());
        // No moves: a new file goes to its own name at once.
        let mut go_on = |_: u64, _: u64| true;
        p.put("a", &d.join("src/a"), PutAs::default(), &mut go_on)
            .unwrap();
        assert!(!r.methods().iter().any(|m| m == "operations/movefile"));
        assert_eq!(std::fs::read(root.join("a")).unwrap(), b"a");
        let r = Stand {
            info: Some(json!({"Precision": 100, "Features": {"Move": true}})),
            ..Default::default()
        };
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        assert!(p.keeps_times() && !p.ignores_case() && p.moves());
        assert!(p.renames_folders() && !p.moves_whole_folders());
    }

    /// What the remote can do, not answered at first: asked again, and only an answer kept.
    #[test]
    fn a_failed_question_about_the_remote_is_asked_again() {
        use std::sync::atomic::AtomicUsize;
        let d = TempDir::new("place-rclone-info-again");
        let root = d.join("remote");
        std::fs::create_dir_all(&root).unwrap();
        let stop = AtomicBool::new(false);
        // The first `times` questions fail.
        let failing = |times: usize| {
            let asked = AtomicUsize::new(0);
            Stand {
                info: Some(json!({"Precision": 3_153_600_000_000_000_000i64,
                    "Features": {"CaseInsensitive": true}})),
                fails: Some(Box::new(move |method: &str, _: &Value| {
                    (method == "operations/fsinfo" && asked.fetch_add(1, Ordering::Relaxed) < times)
                        .then(|| "connection lost".into())
                })),
                ..Default::default()
            }
        };
        let asked = |r: &Stand| {
            let m = r.methods();
            m.iter().filter(|m| *m == "operations/fsinfo").count()
        };
        // Failed once: the answer is there all the same, and kept.
        let r = failing(1);
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        assert!(p.ignores_case() && !p.keeps_times());
        assert_eq!(asked(&r), 2);
        // Failed twice: the usual taken this time, the answer the next.
        let r = failing(2);
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        assert!(!p.ignores_case());
        assert!(p.ignores_case() && !p.keeps_times());
        assert_eq!(asked(&r), 3);
    }

    /// A connection that wasn't made, or broke, is told as such; a refusal is one also when
    /// its text speaks of a connection.
    #[test]
    fn a_network_failure_is_told_as_the_place_not_reached() {
        let d = TempDir::new("place-rclone-unreached");
        let stop = AtomicBool::new(false);
        let kind = |text: &str| {
            let r = Stand {
                refuse: Some(text.to_owned()),
                ..Default::default()
            };
            let p = RclonePlace::new(&r, &remote(&d), &d.join("tmp"), &stop);
            crate::place::trouble(&p.folders("").unwrap_err())
        };
        for text in [
            "couldn't connect: dial tcp 10.0.0.9:445: connect: connection refused",
            "read tcp 10.0.0.2:5000->10.0.0.9:445: read: connection reset by peer",
            "dial tcp 10.0.0.9:445: i/o timeout",
            "dial tcp 10.0.0.9:445: connect: no route to host",
            "dial tcp: lookup nas.lan: no such host",
        ] {
            assert_eq!(kind(text), Trouble::NotReached, "{text}");
        }
        assert_eq!(kind("the disk is failing"), Trouble::Other);
        // What it can do isn't known: only the connection's failure is an error.
        let known = |text: &'static str| {
            let r = Stand {
                fails: Some(Box::new(move |method: &str, _: &Value| {
                    (method == "operations/fsinfo").then(|| text.into())
                })),
                ..Default::default()
            };
            let p = RclonePlace::new(&r, &remote(&d), &d.join("tmp"), &stop);
            p.known()
        };
        assert!(known("dial tcp 10.0.0.9:445: i/o timeout").is_err());
        assert!(known("fsinfo isn't supported").is_ok());
    }

    /// What a program that was ended left half fetched goes once it is old; nothing else does.
    #[test]
    fn files_left_half_fetched_are_removed_once_old() {
        let d = TempDir::new("place-rclone-parts");
        let part = "idn-0123456789abcdef.part";
        for name in [part, "idn-notes.part", "song.part"] {
            put(&d, name, b"half", JAN2);
        }
        clear_parts(&d);
        // (Its own time is old, but it was written to just now.)
        #[cfg(unix)]
        assert!(d.join(part).exists());
        assert!(d.join("idn-notes.part").exists() && d.join("song.part").exists());
        clear_parts(&d.join("none"));
    }

    /// A remote that neither moves nor copies a file by itself: one cut short under its real
    /// name is removed again, by an error, a stop and a move alike.
    #[test]
    fn no_short_file_stays_under_a_real_name() {
        let d = TempDir::new("place-rclone-short");
        let root = d.join("remote");
        put(&root, "had", b"had it", JAN2);
        put(&d, "src/a", b"all of it", JAN2);
        let from = d.join("src/a");
        let no_moves = || Some(json!({"Precision": 1, "Features": {"Move": false, "Copy": false}}));
        let stop = AtomicBool::new(false);
        let with = PutAs::default();
        let body = |path: &str| std::fs::read(root.join(path)).ok();
        // The connection lost part-way, by a send or a move.
        let at = root.clone();
        let r = Stand {
            info: no_moves(),
            fails: Some(Box::new(move |method: &str, p: &Value| {
                if !matches!(method, "operations/copyfile" | "operations/movefile") {
                    return None;
                }
                let to = at.join(p["dstRemote"].as_str().unwrap());
                if !to.exists() {
                    std::fs::write(to, b"all").unwrap();
                }
                Some("connection lost".into())
            })),
            ..Default::default()
        };
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        let e = p.put("a", &from, with, &mut |_, _| true).unwrap_err();
        assert!(e.to_string().contains("connection lost"), "{e}");
        assert_eq!(body("a"), None);
        assert!(p.rename("had", "moved").is_err());
        assert_eq!(body("moved"), None);
        assert_eq!(body("had").as_deref(), Some(&b"had it"[..]));
        // One that was there before is never removed for it.
        put(&root, "other", b"other", JAN2);
        assert!(p.rename("had", "other").is_err());
        assert_eq!(body("other").as_deref(), Some(&b"other"[..]));
        // Stopped: removed all the same.
        let r = Stand {
            info: no_moves(),
            ..Default::default()
        };
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        let e = p.put("a", &from, with, &mut |_, _| {
            stop.store(true, Ordering::Relaxed);
            false
        });
        assert_eq!(super::super::trouble(&e.unwrap_err()), Trouble::Stopped);
        assert!(r.methods().iter().any(|m| m == "operations/deletefile"));
        assert_eq!(body("a"), None);
    }

    #[test]
    fn the_hashes_a_remote_keeps_and_those_read_back() {
        let d = TempDir::new("place-rclone-sums");
        let root = d.join("remote");
        a_copy(&root);
        let stop = AtomicBool::new(false);
        let current = "IDN/media/box/current";
        // None kept cheaply.
        let mut r = Stand::default();
        r.unreadable.insert("songs/a.wav".into());
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        assert_eq!(p.kept_sums(current).unwrap(), None);
        let sums = p.read_sums(current, "sha256").unwrap().unwrap();
        let sha = idn_open_protocol::hash::sha256_hex(b"video bytes");
        assert_eq!(sums, [("intro.mp4".to_owned(), sha)].into());
        // Kept: asked for once.
        let mut r = Stand::default();
        r.kept.insert("intro.mp4".into(), "0a0b".into());
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        for _ in 0..2 {
            let (kind, sums) = p.kept_sums(current).unwrap().unwrap();
            assert_eq!(kind, "md5");
            assert_eq!(sums, [("intro.mp4".to_owned(), "0a0b".to_owned())].into());
        }
        let asked = |m: &&String| *m == "operations/fsinfo";
        assert_eq!(r.methods().iter().filter(asked).count(), 1);
    }

    #[test]
    fn errors_show_no_secret() {
        let d = TempDir::new("place-rclone-secret");
        let r = Stand {
            refuse: Some("couldn't connect: Forbidden for guest (verysecretpass)".into()),
            ..Default::default()
        };
        let smb = Remote::Smb {
            host: "nas".into(),
            port: 0,
            user: "guest".into(),
            pass: "verysecretpass".into(),
            domain: String::new(),
            share: "copies".into(),
            path: String::new(),
        };
        let stop = AtomicBool::new(false);
        let p = RclonePlace::new(&r, &smb, &d.join("tmp"), &stop);
        let e = p.reach("IDN").unwrap_err();
        assert_eq!(super::super::trouble(&e), Trouble::Refused);
        let e = e.to_string();
        assert!(
            e.contains("Forbidden") && !e.contains("verysecretpass"),
            "{e}"
        );
        // The top refused: the plan's folder asked too.
        let lists = |r: &Stand| {
            let m = r.methods();
            m.iter().filter(|m| *m == "operations/list").count()
        };
        assert_eq!(lists(&r), 2);
        let e = p.folders("IDN").unwrap_err().to_string();
        assert!(!e.contains("verysecretpass"), "{e}");
        // A top that is said to be a file: asked again, then what it may be.
        let r = Stand {
            refuse: Some("is a file not a directory".into()),
            ..Default::default()
        };
        let p = RclonePlace::new(&r, &smb, &d.join("tmp"), &stop);
        let e = p.reach("IDN").unwrap_err().to_string();
        assert!(e.contains("check the keys"), "{e}");
        assert_eq!(lists(&r), 2);
    }
}
