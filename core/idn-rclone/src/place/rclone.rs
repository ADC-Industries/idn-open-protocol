//! A destination reached through a running rclone, as a place ([`RclonePlace`]): the kinds
//! IDN doesn't reach by its own code (an SMB share, Google Drive, any other rclone remote).
//!
//! Its files are listed, read, checked and its folders removed by rclone's remote-control
//! API; no file is put or moved through here (a copy to these destinations is made by
//! rclone's own sync), so those calls are refused. Each call that reaches the remote runs
//! as rclone's job, looked at every few hundred milliseconds: a stop is seen within a tenth
//! of a second, and the job told to stop.

use super::{Entry, PassedOver, Place, PutAs, Sums, Trouble, reworded, stopped, told, top_kept};
use crate::path::{is_path, split};
use crate::{Rclone, Remote, rc};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The first wait before a job is looked at; each wait after is twice the one before.
const LOOK_FIRST: Duration = Duration::from_millis(20);
/// The longest wait between looks at a job running.
const LOOK_MOST: Duration = Duration::from_millis(500);
/// The longest wait before a stop is seen.
const STOP_STEP: Duration = Duration::from_millis(100);
/// The longest [`Place::reach`] waits for the remote's answer to one look.
const REACH_WAIT: Duration = Duration::from_secs(120);
/// The bytes given to a read's sink at a time.
const CHUNK: usize = 256 * 1024;
/// What a file fetched into the temporary folder is named, before its number.
const FETCHED: &str = "reading";

/// What a place calls rclone with (its remote-control API): [`Rclone`], or a stand-in.
pub trait Calls: Sync {
    /// `method` with `params`: its answer, or its error (of kind
    /// [`io::ErrorKind::NotFound`] when what was named isn't there).
    fn call(&self, method: &str, params: &Value) -> io::Result<Value>;
}

impl Calls for Rclone {
    fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        Rclone::call(self, method, params)
    }
}

/// A remote reached through rclone ([`Calls`]), each of its jobs ended when `stop` is set.
pub struct RclonePlace<'a> {
    r: &'a dyn Calls,
    remote: Remote,
    /// Where a file is fetched to before it is read (made when missing; the caller
    /// removes it when done).
    temp: PathBuf,
    stop: &'a AtomicBool,
    /// The number the next file fetched is named with: two reads at once never share
    /// a file.
    next: AtomicU64,
    /// The kind of hash the remote keeps for its files, when it keeps one cheaply: asked
    /// for once.
    kept: OnceLock<Option<String>>,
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
        RclonePlace {
            r,
            remote: remote.clone(),
            temp: temp.to_owned(),
            stop,
            next: AtomicU64::new(0),
            kept: OnceLock::new(),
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
        mut params: Value,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Value> {
        if self.stop.load(Ordering::Relaxed) {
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
        let group = format!("job/{id}");
        let forget = || {
            let _ = self
                .r
                .call("core/stats-delete", &json!({ "group": group.as_str() }));
        };
        let mut wait = LOOK_FIRST;
        loop {
            let looked = if wait_unless_stopped(wait, self.stop) {
                look(&group)
            } else {
                Err(stopped())
            };
            if let Err(e) = looked {
                let _ = self.r.call("job/stop", &json!({ "jobid": id }));
                return Err(e);
            }
            wait = (wait * 2).min(LOOK_MOST);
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

    /// The kind of hash the remote keeps for its files under `dir`, if it keeps one
    /// cheaply.
    fn kept_kind(&self, dir: &str) -> Option<&str> {
        self.kept
            .get_or_init(|| {
                self.r
                    .call("operations/fsinfo", &json!({ "fs": self.remote.fs(dir) }))
                    .ok()
                    .and_then(|i| rc::pick_hash(&i))
            })
            .as_deref()
    }
}

/// What a write is refused with.
fn read_only() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "only read through here (a copy to this destination is made by rclone's own sync)",
    )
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

/// Days from 1970-01-01 to `y-m-d` (proleptic Gregorian; negative before).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The number `s` holds when it is exactly `len` ASCII digits.
fn digits(s: &str, len: usize) -> Option<i64> {
    if s.len() == len && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

/// An RFC 3339 time as rclone gives a file's (`2026-12-21T10:00:00.123456789+01:00`; `Z`
/// or an offset `+hh:mm`, `-hh:mm`, a fraction of a second or none) in seconds since
/// 1970, the fraction dropped; `None` when not understood or before 1970.
fn rfc3339(s: &str) -> Option<u64> {
    let (date, rest) = s.trim().split_once(['T', 't', ' '])?;
    let mut d = date.split('-');
    let y = digits(d.next()?, 4)?;
    let mo = digits(d.next()?, 2)?;
    let day = digits(d.next()?, 2)?;
    if d.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&day) {
        return None;
    }
    let (clock, offset) = match rest.strip_suffix(['Z', 'z']) {
        Some(c) => (c, 0),
        None => {
            let at = rest.rfind(['+', '-'])?;
            let (c, zone) = rest.split_at(at);
            let (zh, zm) = zone[1..].split_once(':')?;
            let (zh, zm) = (digits(zh, 2)?, digits(zm, 2)?);
            if zh > 23 || zm > 59 {
                return None;
            }
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            (c, sign * (zh * 3600 + zm * 60))
        }
    };
    let whole = match clock.split_once('.') {
        Some((w, frac)) if !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) => w,
        Some(_) => return None,
        None => clock,
    };
    let mut c = whole.split(':');
    let h = digits(c.next()?, 2)?;
    let mi = digits(c.next()?, 2)?;
    // (60: a leap second.)
    let sec = digits(c.next()?, 2)?;
    if c.next().is_some() || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(y, mo, day);
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec - offset).ok()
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
        let (dir, name) = split(file(path)?);
        match self.job(
            "operations/stat",
            json!({"fs": self.remote.fs(dir), "remote": name,
                "opt": {"noMimeType": true, "noModTime": true}}),
        ) {
            Ok(v) if v["item"].is_object() && v["item"]["IsDir"] != true => {
                let size = v["item"]["Size"].as_i64().filter(|s| *s > 0).unwrap_or(0);
                Ok(Some(size as u64))
            }
            Ok(_) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn put(
        &self,
        _path: &str,
        _from: &Path,
        _with: PutAs<'_>,
        _moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        Err(read_only())
    }

    fn rename(&self, _from: &str, _to: &str) -> io::Result<()> {
        Err(read_only())
    }

    fn remove(&self, _path: &str) -> io::Result<()> {
        Err(read_only())
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        let dir = folder(dir)?;
        if dir.is_empty() {
            return Err(top_kept());
        }
        match self.job(
            "operations/purge",
            json!({"fs": self.remote.fs(dir), "remote": ""}),
        ) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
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

    /// (rclone gives a file's own time for a share and for Drive.)
    fn keeps_times(&self) -> bool {
        true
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
            let mut out = File::create(to)?;
            return self.read(path, &mut |b| {
                io::Write::write_all(&mut out, b)?;
                got(b.len())
            });
        };
        // (A name of its own: the file's may hold what rclone writes otherwise.)
        let name = format!("idn-{}.part", idn_open_protocol::random::token_hex(8));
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
        let Some(kind) = self.kept_kind(dir) else {
            return Ok(None);
        };
        let opt = json!({"recurse": true, "filesOnly": true, "noMimeType": true,
            "noModTime": true, "showHash": true, "hashTypes": [kind]});
        let list = self.list(dir, opt)?.unwrap_or_default();
        Ok(Some((kind.to_owned(), listed_sums(&list, kind))))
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
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;

    fn put(root: &Path, path: &str, data: &[u8], modified: u64) {
        let p = root.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data).unwrap();
        let f = File::options().write(true).open(&p).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(modified))
            .unwrap();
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

    #[test]
    fn times_as_rclone_writes_them() {
        assert_eq!(rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339("2030-01-02T00:00:00Z"), Some(JAN2));
        assert_eq!(rfc3339("2030-01-02T01:00:00.123456789+01:00"), Some(JAN2));
        assert_eq!(rfc3339("2030-01-01T19:30:00-04:30"), Some(JAN2));
        assert_eq!(rfc3339("2030-01-02t00:00:05.5z"), Some(JAN2 + 5));
        assert_eq!(rfc3339(&rfc3339_east(JAN2 + 7)), Some(JAN2 + 7));
        // Not understood, or before 1970.
        for bad in [
            "",
            "2030-01-02",
            "2030-01-02T00:00:00",
            "2030-13-02T00:00:00Z",
            "2030-01-02T24:00:00Z",
            "2030-01-02T00:00:00.Z",
            "2030-01-02T00:00:00+0100",
            "+030-01-02T00:00:00Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(rfc3339(bad), None, "{bad}");
        }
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

    #[test]
    fn files_arent_written_and_folders_are_removed() {
        let d = TempDir::new("place-rclone-write");
        let root = d.join("remote");
        a_copy(&root);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        let from = root.join("IDN/media/box/current/intro.mp4");
        let unsupported = |e: io::Result<()>| e.unwrap_err().kind() == io::ErrorKind::Unsupported;
        assert!(unsupported(p.put(
            "x/intro.mp4",
            &from,
            PutAs::default(),
            &mut |_, _| true
        )));
        assert!(unsupported(
            p.rename("IDN/media/box/current/intro.mp4", "IDN/x.mp4")
        ));
        assert!(unsupported(p.remove("IDN/media/box/current/intro.mp4")));
        // Never the top, nor what isn't a path.
        for bad in ["", "/", "IDN/../.."] {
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
