//! A destination reached through rclone, read as a [`Place`] ([`RcPlace`]): what a
//! restore asks of a copy (its files, its folders, a file's bytes) answered by a running
//! rclone's remote-control API, for the kinds this crate doesn't reach itself (an SMB
//! share, Google Drive, any other rclone remote).
//!
//! Only read through here: a copy to these destinations is made by rclone's own sync, so
//! every write is refused. Each call runs as rclone's job, looked at every few hundred
//! milliseconds: a stop is seen within a tenth of a second, and the job told to stop. A
//! file is fetched into a temporary folder here and read from there, then removed.

use super::{Entry, Place, path_ok};
use crate::Remote;
use crate::backup::wait_unless_stopped;
use crate::verify::Calls;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// The first wait before a job is looked at; each wait after is twice the one before.
const LOOK_FIRST: Duration = Duration::from_millis(20);
/// The longest wait between looks at a job running.
const LOOK_MOST: Duration = Duration::from_millis(500);
/// The bytes given to a read's sink at a time.
const CHUNK: usize = 256 * 1024;
/// What a file fetched into the temporary folder is named, before its number.
const FETCHED: &str = "reading";

/// A remote read through rclone ([`Calls`]): its files listed and fetched by jobs of
/// rclone's, each ended when `stop` is set.
pub(crate) struct RcPlace<'a> {
    r: &'a (dyn Calls + Sync),
    remote: Remote,
    /// Where a file is fetched to before it is read (made when missing; the caller
    /// removes it when done).
    temp: PathBuf,
    stop: &'a AtomicBool,
    /// The number the next file fetched is named with: two reads at once never share
    /// a file.
    next: AtomicU64,
}

impl<'a> RcPlace<'a> {
    /// `remote` read through `r`, files fetched into `temp` (a full path); every call
    /// ends promptly once `stop` is set (an error of kind `Interrupted`).
    pub(crate) fn new(
        r: &'a (dyn Calls + Sync),
        remote: &Remote,
        temp: &Path,
        stop: &'a AtomicBool,
    ) -> RcPlace<'a> {
        RcPlace {
            r,
            remote: remote.clone(),
            temp: temp.to_owned(),
            stop,
            next: AtomicU64::new(0),
        }
    }

    /// `e` with no secret of the remote's in what it says.
    fn hide(&self, e: io::Error) -> io::Error {
        if e.kind() == io::ErrorKind::Interrupted {
            return e;
        }
        io::Error::new(e.kind(), self.remote.hide(&e.to_string()))
    }

    /// `method` run as rclone's job, looked at until it ends (its output, or its error)
    /// or `stop` is set (the job told to stop).
    fn job(&self, method: &str, mut params: Value) -> io::Result<Value> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        params["_async"] = json!(true);
        let started = self.r.call(method, &params).map_err(|e| self.hide(e))?;
        let id = started["jobid"].as_u64().ok_or_else(|| {
            io::Error::other(
                self.remote
                    .hide(&format!("rclone {method}: no job: {started}")),
            )
        })?;
        let mut wait = LOOK_FIRST;
        loop {
            if !wait_unless_stopped(wait, self.stop) {
                let _ = self.r.call("job/stop", &json!({ "jobid": id }));
                return Err(stopped());
            }
            wait = (wait * 2).min(LOOK_MOST);
            let s = self
                .r
                .call("job/status", &json!({ "jobid": id }))
                .map_err(|e| self.hide(e))?;
            if s["finished"] == true {
                let _ = self.r.call(
                    "core/stats-delete",
                    &json!({ "group": format!("job/{id}") }),
                );
                return crate::rc::job_result(method, &s).map_err(|e| self.hide(e));
            }
        }
    }

    /// rclone's listing of the folder `dir` with the options `opt`: its entries.
    fn list(&self, dir: &str, opt: Value) -> io::Result<Vec<Value>> {
        let dir = folder(dir)?;
        let v = self.job(
            "operations/list",
            json!({"fs": self.remote.fs(dir), "remote": "", "opt": opt}),
        )?;
        Ok(v["list"].as_array().cloned().unwrap_or_default())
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
}

/// The error a call ends with when it is stopped.
fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "stopped")
}

/// What every write is refused with.
fn read_only() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "only read through here (a copy to this destination is made by rclone's own sync)",
    )
}

/// `dir` as a folder of the remote ("" its top), no `/` at either end.
fn folder(dir: &str) -> io::Result<&str> {
    let dir = dir.trim_matches('/');
    if dir.is_empty() || path_ok(dir) {
        Ok(dir)
    } else {
        Err(idn_common::err::invalid_input(format!(
            "{dir}: not a path in the destination"
        )))
    }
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
pub(crate) fn rfc3339(s: &str) -> Option<u64> {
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
    let days = crate::backup::days_from_civil(y, mo, day);
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec - offset).ok()
}

impl Place for RcPlace<'_> {
    /// (The top listed, as the copy's own check does: one that isn't there yet is no
    /// error. A sign-in refused at the top is asked of `folder` too, as a key allowed
    /// only under a prefix may be.)
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.remote.mounted()?;
        let opt = || json!({"dirsOnly": true, "noMimeType": true, "noModTime": true});
        match self.list("", opt()) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e)
                if crate::rc::refused(&e.to_string()) && !folder.trim_matches('/').is_empty() =>
            {
                match self.list(folder, opt()) {
                    Ok(_) => Ok(()),
                    Err(f) if f.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(_) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let opt = json!({"recurse": true, "filesOnly": true, "noMimeType": true});
        let list = match self.list(dir, opt) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for x in list.iter().filter(|x| x["IsDir"] != true) {
            let Some(path) = x["Path"].as_str().or(x["Name"].as_str()) else {
                continue;
            };
            if path.is_empty() {
                continue;
            }
            each(Entry {
                path: path.to_owned(),
                size: x["Size"].as_i64().filter(|s| *s > 0).unwrap_or(0) as u64,
                modified: x["ModTime"].as_str().and_then(rfc3339).unwrap_or(0),
            })?;
        }
        Ok(())
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let opt = json!({"dirsOnly": true, "noMimeType": true, "noModTime": true});
        let list = match self.list(dir, opt) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut names: Vec<String> = list
            .iter()
            .filter(|x| x["IsDir"] == true)
            .filter_map(|x| x["Name"].as_str().map(str::to_owned))
            .collect();
        names.sort();
        Ok(names)
    }

    fn put(
        &self,
        _path: &str,
        _from: &Path,
        _modified: u64,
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

    fn remove_all(&self, _dir: &str) -> io::Result<()> {
        Err(read_only())
    }

    /// (Fetched whole into the temporary folder by rclone, then read from there: the
    /// file there is removed in every case.)
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let path = path.trim_matches('/');
        if !path_ok(path) {
            return Err(idn_common::err::invalid_input(format!(
                "{path}: not a path in the destination"
            )));
        }
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        std::fs::create_dir_all(&self.temp)?;
        let local = format!("{FETCHED}-{}", self.next.fetch_add(1, Ordering::Relaxed));
        let here = self.temp.join(&local);
        let got = self.job(
            "operations/copyfile",
            json!({"srcFs": self.remote.fs(dir), "srcRemote": name,
                "dstFs": self.temp.to_string_lossy(), "dstRemote": local}),
        );
        let out = match got {
            Ok(_) => self.stream(&here, sink).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        let _ = std::fs::remove_file(&here);
        out
    }

    /// (rclone gives a file's own time for a share and for Drive.)
    fn keeps_times(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::own::Filter;
    use crate::restore::{Mode, Plain, look_through, restore};
    use idn_common::sync::LockOk as _;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::{Instant, UNIX_EPOCH};

    /// A remote that is a folder here, answering rclone's calls as rclone would: jobs end
    /// at once (or never, `hang`); with `refuse`, every listing fails with that error.
    /// Every call is kept.
    #[derive(Default)]
    struct Stand {
        hang: bool,
        refuse: Option<String>,
        jobs: Mutex<BTreeMap<u64, Value>>,
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl Stand {
        fn methods(&self) -> Vec<String> {
            self.calls
                .lock_ok()
                .iter()
                .map(|(m, _)| m.clone())
                .collect()
        }

        /// The files and folders under `dir`, as paths from it.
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
                    Stand::walk(&e.path(), &path, true, out);
                }
            }
        }

        fn run(&self, method: &str, p: &Value) -> Result<Value, String> {
            match method {
                "operations/list" => {
                    if let Some(e) = &self.refuse {
                        return Err(e.clone());
                    }
                    let dir = PathBuf::from(p["fs"].as_str().unwrap_or(""));
                    if !dir.is_dir() {
                        return Err("directory not found".into());
                    }
                    let mut all = Vec::new();
                    Stand::walk(&dir, "", p["opt"]["recurse"] == true, &mut all);
                    let list: Vec<Value> = all
                        .into_iter()
                        .filter(|(_, f)| {
                            !(p["opt"]["dirsOnly"] == true && !f.is_dir())
                                && !(p["opt"]["filesOnly"] == true && f.is_dir())
                        })
                        .map(|(path, f)| {
                            let m = std::fs::metadata(&f).unwrap();
                            let size = if f.is_dir() { -1 } else { m.len() as i64 };
                            let name = f.file_name().unwrap().to_string_lossy().into_owned();
                            let mut x = json!({"Path": path, "Name": name, "Size": size,
                                "IsDir": f.is_dir()});
                            if p["opt"]["noModTime"] != true {
                                let t = m.modified().unwrap().duration_since(UNIX_EPOCH);
                                x["ModTime"] = json!(rfc3339_east(t.unwrap().as_secs()));
                            }
                            x
                        })
                        .collect();
                    Ok(json!({ "list": list }))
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
                other => Err(format!("not a call a read makes: {other}")),
            }
        }
    }

    impl Calls for Stand {
        fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
            self.calls
                .lock_ok()
                .push((method.to_owned(), params.clone()));
            match method {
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

    /// `t` as rclone may write it: an hour east of UTC, with a fraction of a second.
    fn rfc3339_east(t: u64) -> String {
        let l = t as i64 + 3600;
        let (y, m, d) = idn_common::epoch::civil_from_days(l.div_euclid(86_400));
        let s = l.rem_euclid(86_400);
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.250000000+01:00",
            s / 3600,
            s / 60 % 60,
            s % 60
        )
    }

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
        put(
            root,
            "IDN/media/box/current/intro.mp4",
            b"video bytes",
            JAN2,
        );
        put(
            root,
            "IDN/media/box/current/songs/a.wav",
            b"sound",
            JAN2 + 60,
        );
        put(
            root,
            "IDN/media/box/removed/2030-01-03/030405/songs/a.wav",
            b"old",
            JAN2 - 60,
        );
    }

    fn all_files(p: &RcPlace, dir: &str) -> io::Result<Vec<Entry>> {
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

    /// Before rclone's own sync: a folder whose disk isn't there, or that lost most of
    /// its files, is refused; one put in another order isn't.
    #[test]
    fn a_folder_without_its_files_is_held_back_here_too() {
        let d = idn_common::testing::TempDir::new("idn-cloud-rc-hold-back");
        let (root, src) = (d.join("remote"), d.join("media"));
        let base = "IDN/media/box";
        for n in 0..12u64 {
            let body = format!("song {n}");
            let at = format!("{base}/current/songs/{n}.wav");
            put(&root, &at, body.as_bytes(), JAN2 + n);
            put(&src, &format!("songs/{n}.wav"), body.as_bytes(), JAN2 + n);
        }
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let p = RcPlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        let ask = |src: &Path, base: &str| {
            crate::own::hold_back(&p, src, &Filter::default(), base, 50).map_err(|e| e.to_string())
        };
        assert_eq!(ask(&src, base), Ok(()));
        std::fs::rename(src.join("songs"), src.join("sunday")).unwrap();
        assert_eq!(ask(&src, base), Ok(()));
        for n in 0..7 {
            std::fs::remove_file(src.join(format!("sunday/{n}.wav"))).unwrap();
        }
        assert!(ask(&src, base).unwrap_err().contains("7 of the 12 files"));
        let empty = d.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(ask(&empty, base).unwrap_err().contains("has no files"));
        // No copy yet: nothing to lose.
        assert_eq!(ask(&empty, "IDN/media/new"), Ok(()));
    }

    #[test]
    fn files_and_folders_with_sizes_and_times() {
        let d = idn_common::testing::TempDir::new("idn-cloud-rc-list");
        let root = d.join("remote");
        a_copy(&root);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let p = RcPlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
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
        // Each a job, looked at and its stats dropped.
        let calls = r.calls.lock_ok();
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
        let d = idn_common::testing::TempDir::new("idn-cloud-rc-read");
        let root = d.join("remote");
        a_copy(&root);
        let big: Vec<u8> = (0..CHUNK * 2 + 17).map(|i| (i % 251) as u8).collect();
        put(&root, "IDN/media/box/current/big.mov", &big, JAN2);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let temp = d.join("tmp");
        let p = RcPlace::new(&r, &remote(&root), &temp, &stop);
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
        for (m, p) in r.calls.lock_ok().iter() {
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
    fn a_stop_ends_a_job_and_a_read() {
        let d = idn_common::testing::TempDir::new("idn-cloud-rc-stop");
        let root = d.join("remote");
        a_copy(&root);
        // rclone's jobs never end.
        let r = Arc::new(Stand {
            hang: true,
            ..Default::default()
        });
        let stop = Arc::new(AtomicBool::new(false));
        let temp = d.join("tmp");
        let s = stop.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            s.store(true, Ordering::Relaxed);
        });
        let began = Instant::now();
        let p = RcPlace::new(r.as_ref(), &remote(&root), &temp, &stop);
        let e = all_files(&p, "IDN").unwrap_err();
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
        let p = RcPlace::new(&r, &remote(&root), &temp, &stop);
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
    fn writes_are_refused() {
        let d = idn_common::testing::TempDir::new("idn-cloud-rc-write");
        let root = d.join("remote");
        a_copy(&root);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let p = RcPlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        let from = root.join("IDN/media/box/current/intro.mp4");
        let unsupported = |e: io::Result<()>| e.unwrap_err().kind() == io::ErrorKind::Unsupported;
        assert!(unsupported(
            p.put("x/intro.mp4", &from, 0, &mut |_, _| true)
        ));
        assert!(unsupported(
            p.rename("IDN/media/box/current/intro.mp4", "IDN/x.mp4")
        ));
        assert!(unsupported(p.remove("IDN/media/box/current/intro.mp4")));
        assert!(unsupported(p.remove_all("IDN/media")));
        assert!(r.methods().is_empty());
        assert!(from.exists());
    }

    #[test]
    fn errors_show_no_secret() {
        let d = idn_common::testing::TempDir::new("idn-cloud-rc-secret");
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
        let p = RcPlace::new(&r, &smb, &d.join("tmp"), &stop);
        let e = p.reach("IDN").unwrap_err().to_string();
        assert!(
            e.contains("Forbidden") && !e.contains("verysecretpass"),
            "{e}"
        );
        // The top refused: the plan's folder asked too.
        let lists = r
            .methods()
            .iter()
            .filter(|m| *m == "operations/list")
            .count();
        assert_eq!(lists, 2);
        let e = p.folders("IDN").unwrap_err().to_string();
        assert!(!e.contains("verysecretpass"), "{e}");
    }

    #[test]
    fn a_copy_restored_through_rclone() {
        let d = idn_common::testing::TempDir::new("idn-cloud-rc-restore");
        let root = d.join("remote");
        a_copy(&root);
        let target = d.join("here");
        // Here already: the same intro, another a.wav, a file of its own.
        put(&target, "intro.mp4", b"video bytes", JAN2);
        put(&target, "songs/a.wav", b"mine!", JAN2 + 600);
        put(&target, "notes.txt", b"n", JAN2);
        let r = Stand::default();
        let stop = AtomicBool::new(false);
        let temp = d.join("tmp");
        let p = RcPlace::new(&r, &remote(&root), &temp, &stop);
        let filter = Filter::new(&["/.library/trash/**"]);
        let pv = look_through(&p, "IDN/media/box", &target, &filter, None, &|| false).unwrap();
        assert_eq!(
            (
                pv.copy_files,
                pv.here_files,
                pv.same,
                pv.missing,
                pv.differing,
                pv.only_here
            ),
            (2, 3, 1, 0, 1, 1)
        );
        // Merged: the copy's a.wav comes in beside the one here, with its time.
        let done = restore(
            &p,
            "IDN/media/box",
            &target,
            &filter,
            Mode::Merge,
            None,
            &Plain::new(&target),
            &mut |_, _| Ok(()),
            &|| false,
            None,
        )
        .unwrap();
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!(done.fetched, 1);
        assert_eq!(
            done.beside,
            [("songs/a.wav".to_owned(), "songs/a (2).wav".to_owned())]
        );
        let came = target.join("songs").join("a (2).wav");
        assert_eq!(std::fs::read(&came).unwrap(), b"sound");
        let m = std::fs::metadata(&came).unwrap().modified().unwrap();
        assert_eq!(m, UNIX_EPOCH + Duration::from_secs(JAN2 + 60));
        assert_eq!(std::fs::read(target.join("songs/a.wav")).unwrap(), b"mine!");
        // As of the 2nd: a.wav as the 3rd's run moved it away.
        let other = d.join("then");
        let done = restore(
            &p,
            "IDN/media/box",
            &other,
            &filter,
            Mode::Merge,
            Some("2030-01-02"),
            &Plain::new(&other),
            &mut |_, _| Ok(()),
            &|| false,
            None,
        )
        .unwrap();
        assert_eq!(done.fetched, 2, "{:?}", done.failed);
        assert_eq!(std::fs::read(other.join("songs/a.wav")).unwrap(), b"old");
        // Nothing left in the temporary folder.
        assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);
    }
}
