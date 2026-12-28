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

mod answers;
mod fetch;
mod jobs;
mod send;
#[cfg(test)]
mod tests;

pub use fetch::clear_parts;
pub use jobs::wait_unless_stopped;

use super::{
    Entry, Found, PARTIAL, PassedOver, Place, PutAs, REPLACING, SHA256, Sent, Space, Sums, Trouble,
    reworded, stopped, swap, temp_path, told, top_kept,
};
use crate::path::{is_path, join, split};
use crate::{Rclone, Remote, rc};
use answers::{as_a_rule, folders_only, hashsums, listed_sums, path_of, stat_size};
use fetch::{PART_END, PART_PREFIX};
use idn_common::epoch::rfc3339;
use jobs::remove_left;
use serde_json::{Value, json};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The longest wait before a stop is seen.
const STOP_STEP: Duration = Duration::from_millis(100);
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

/// What a place calls rclone with (its remote-control API): [`Rclone`], or a stand-in.
pub trait Calls: Send + Sync {
    /// `method` with `params`: its answer, or its error (of kind
    /// [`io::ErrorKind::NotFound`] when what was named isn't there).
    fn call(&self, method: &str, params: &Value) -> io::Result<Value>;

    /// [`Calls::call`], waited for `most` at the most where it can be told so (an error of kind
    /// [`io::ErrorKind::TimedOut`] or [`io::ErrorKind::WouldBlock`] then).
    fn call_within(&self, method: &str, params: &Value, most: Duration) -> io::Result<Value> {
        let _ = most;
        self.call(method, params)
    }
}

impl Calls for Rclone {
    fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        Rclone::call(self, method, params)
    }

    fn call_within(&self, method: &str, params: &Value, most: Duration) -> io::Result<Value> {
        Rclone::call_within(self, method, params, most)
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
    /// How long [`Place::reach`] may take ([`RclonePlace::reach_within`]).
    reach_most: Duration,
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
            reach_most: super::reach_set(),
        }
    }

    /// [`Place::reach`] takes `most` at the most, in place of `IDN_CLOUD_REACH_S`.
    pub fn reach_within(mut self, most: Duration) -> RclonePlace<'a> {
        self.reach_most = most;
        self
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

/// The folder `dir` of this machine as rclone is given it: `None` when rclone would take
/// it for another one (a name with a character that stands, for rclone, for one a system
/// can't hold: full-width forms, pictures of control characters), or it isn't text.
fn as_rclone_takes(dir: &Path) -> Option<&str> {
    let stands_for =
        |c: char| matches!(c, '\u{ff00}'..='\u{ffef}' | '\u{2400}'..='\u{243f}' | '\u{201b}');
    dir.to_str().filter(|d| !d.contains(stands_for))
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
        // (One end for every look: each had two minutes of its own.)
        let until = Instant::now() + self.reach_most;
        let Err(e) = self.answers(&self.remote.fs(""), until) else {
            return Ok(());
        };
        if super::trouble(&e) == Trouble::Refused && !under.trim_matches('/').is_empty() {
            return match self.answers(&self.remote.fs(folder(under)?), until) {
                Ok(()) => Ok(()),
                Err(f) if super::trouble(&f) == Trouble::Stopped => Err(f),
                Err(_) => Err(e),
            };
        }
        if e.to_string().contains("is a file not a directory") {
            // (Asked again as a folder, its path ending in `/`: a sign-in the remote
            // refuses is said as that, not taken for a file.)
            return match self.answers(&format!("{}/", self.remote.fs("")), until) {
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

    /// (A share is read back whole by rclone, which keeps to the speed limit; another remote
    /// is asked for the hash it keeps, worked out of the file here too. One that keeps none
    /// IDN works out tells only the size.)
    fn check_kept(
        &self,
        path: &str,
        sent: &Sent<'_>,
        read: &mut dyn FnMut(u64) -> bool,
    ) -> io::Result<Found> {
        let path = file(path)?;
        let (dir, name) = split(path);
        if matches!(&self.remote, Remote::Smb { .. }) {
            match self.size(path)? {
                None => return Ok(Found::NotThere),
                Some(n) if n != sent.size => return Ok(Found::Differs),
                Some(_) => {}
            }
            let v = self.job_watched(
                "operations/hashsum",
                json!({"fs": self.remote.fs(dir), "hashType": SHA256, "download": true,
                    "_filter": {"IncludeRule": [format!("/{}", as_a_rule(name))]}}),
                &mut |group| {
                    let stats = self.r.call("core/stats", &json!({ "group": group }));
                    let done = stats.ok().and_then(|s| s["bytes"].as_u64()).unwrap_or(0);
                    if read(done) { Ok(()) } else { Err(stopped()) }
                },
            )?;
            // (None for one that couldn't be read whole.)
            return Ok(match hashsums(&v).get(name) {
                Some(h) if h.eq_ignore_ascii_case(sent.sha256) => Found::Same(SHA256.to_owned()),
                Some(_) => Found::Differs,
                None => Found::SameSize,
            });
        }
        let kind = rc::pick_hash(self.info(dir));
        let mut ask = self.stat_of(path);
        if let Some(kind) = &kind {
            ask["opt"]["showHash"] = json!(true);
            ask["opt"]["hashTypes"] = json!([kind]);
        }
        let mut item = Value::Null;
        let size = stat_size(
            self.job("operations/stat", ask)
                .inspect(|v| item = v["item"].clone()),
        )?;
        match size {
            None => return Ok(Found::NotThere),
            Some(n) if n != sent.size => return Ok(Found::Differs),
            Some(_) => {}
        }
        let theirs = kind.and_then(|kind| {
            let sums = listed_sums(std::slice::from_ref(&item), &kind);
            Some((kind, sums.into_values().next()?))
        });
        let Some((kind, theirs)) = theirs else {
            return Ok(Found::SameSize);
        };
        let ours = if kind == SHA256 {
            Some(sent.sha256.to_owned())
        } else {
            super::hash_here(&kind, sent.from, &mut || read(0))?
        };
        Ok(match ours {
            Some(h) if h.eq_ignore_ascii_case(&theirs) => Found::Same(kind),
            Some(_) => Found::Differs,
            None => Found::SameSize,
        })
    }

    fn read_sums(&self, dir: &str, kind: &str) -> io::Result<Option<Sums>> {
        let v = self.job(
            "operations/hashsum",
            json!({"fs": self.remote.fs(folder(dir)?), "hashType": kind, "download": true}),
        )?;
        Ok(Some(hashsums(&v)))
    }
}
