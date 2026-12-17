//! A shared place in a remote ([`Place`]): a folder of a remote (the same kinds as backup,
//! [`Remote`]) that machines of several sites read and write: for sync between sites and
//! items kept in the cloud. Everything goes through a running rclone ([`Rclone`], its
//! remote-control API):
//!
//! - small files put and got whole ([`Place::put`], [`Place::get`]: an index's journal, a
//!   few KB), one call each, up to [`GET_MOST`]; a put is whole when seen (rclone writes
//!   a share's file under a temporary name and renames it; a cloud store's appears whole);
//! - large files uploaded and downloaded ([`Place::upload`], [`Place::download`]) with
//!   their progress, then checked: the same size there as here, and the same hash where
//!   the remote keeps one it gives cheaply. A file already there the same (its size and
//!   time) isn't sent again, so a batch cut off goes on where it was; a file cut off
//!   mid-way is sent again whole (a download lands under a temporary name first, never
//!   half a file under its own);
//! - listings ([`Place::list`]: a folder that isn't there is empty), [`Place::stat`],
//!   [`Place::delete`], [`Place::mkdir`].
//!
//! The speed cap is rclone's own, given as it starts ([`Rclone::start_with`]): it holds for
//! uploads and downloads alike. A place's rclone has a working folder of its own (two
//! rclones never share one).
//!
//! Paths in a place are `/`-separated and relative to its folder, with no empty, `.` or
//! `..` parts and no `\` ([`clean_path`]).

use crate::{Rclone, Remote};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most [`Place::get`] takes: rclone's own limit for a file answered whole (2 MiB).
pub const GET_MOST: u64 = 2 << 20;

/// The hashes a check uses, the quickest to make here first.
const HASHES: [&str; 3] = ["md5", "sha1", "sha256"];

/// A file or folder in a place.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    /// Its name.
    pub name: String,
    /// Its path in the place.
    pub path: String,
    /// Bytes (0 for a folder, or not known).
    pub size: u64,
    /// When it last changed, as the remote says (Unix seconds; 0 not known).
    pub mtime: u64,
    pub is_dir: bool,
    /// The hashes the remote gave for it, by rclone's names (`md5`, `sha1`, `sha256`):
    /// only when asked for ([`Place::stat`] of a file to check).
    pub hashes: BTreeMap<String, String>,
}

/// A folder of a remote, shared.
pub struct Place {
    rc: Arc<Rclone>,
    remote: Remote,
    folder: String,
    /// The hash checks use in this remote, once known (`None` inside: none it gives
    /// cheaply).
    hash: Mutex<Option<Option<String>>>,
    /// Names for the files a put sends from.
    seq: AtomicU64,
}

impl Place {
    /// The folder `folder` ("" the top) of `remote`, reached through the running `rc`.
    pub fn new(rc: Arc<Rclone>, remote: Remote, folder: &str) -> Place {
        Place {
            rc,
            remote,
            folder: folder.trim_matches('/').to_owned(),
            hash: Mutex::new(None),
            seq: AtomicU64::new(0),
        }
    }

    /// The place's folder as rclone takes it (with the sign-in: never shown).
    fn root(&self) -> String {
        self.remote.fs(&self.folder)
    }

    /// `e` as said: rclone's "is a file not a directory" asked again with the place as a
    /// folder (its path ending in `/`), so a sign-in the remote refuses is said as that.
    fn plainly(&self, e: io::Error) -> io::Error {
        if !e.to_string().contains("is a file not a directory") {
            return e;
        }
        let again = self.rc.call(
            "operations/list",
            &json!({"fs": format!("{}/", self.root()), "remote": "",
                "opt": {"dirsOnly": true, "noMimeType": true, "noModTime": true}}),
        );
        match again {
            Err(f) if crate::rc::refused(&f.to_string()) => f,
            _ => e,
        }
    }

    /// Writes `data` to the file at `path` (made, or replaced: even by bytes of the same
    /// length).
    pub fn put(&self, path: &str, data: &[u8]) -> io::Result<()> {
        let path = clean_path(path, false)?;
        let dir = self.rc.work().join("place");
        std::fs::create_dir_all(&dir)?;
        let name = format!(
            "put-{}-{}",
            std::process::id(),
            self.seq.fetch_add(1, Ordering::Relaxed)
        );
        let from = dir.join(&name);
        std::fs::write(&from, data)?;
        let mut p = copy_params(&dir.to_string_lossy(), &name, &self.root(), &path);
        // (Sent whatever the remote has: the same length and a time it rounds can still
        // be other bytes.)
        p["_config"] = json!({"IgnoreTimes": true});
        let r = self.rc.call("operations/copyfile", &p);
        let _ = std::fs::remove_file(&from);
        r.map(|_| ())
    }

    /// The bytes of the file at `path` (at most [`GET_MOST`]); `None` when it isn't there.
    pub fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        let path = clean_path(path, false)?;
        match self
            .rc
            .call("operations/getfile", &get_params(&self.root(), &path))
        {
            Ok(v) => got(&v).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// What is in folder `dir` ("" the top), files and folders; a folder that isn't there
    /// is empty.
    pub fn list(&self, dir: &str) -> io::Result<Vec<Entry>> {
        let dir = clean_path(dir, true)?;
        match self
            .rc
            .call("operations/list", &list_params(&self.root(), &dir))
        {
            Ok(v) => Ok(entries(&v, &dir)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(self.plainly(e)),
        }
    }

    /// The file or folder at `path`; `None` when it isn't there.
    pub fn stat(&self, path: &str) -> io::Result<Option<Entry>> {
        let path = clean_path(path, false)?;
        self.stat_with(&path, None)
    }

    fn stat_with(&self, path: &str, hash: Option<&str>) -> io::Result<Option<Entry>> {
        match self
            .rc
            .call("operations/stat", &stat_params(&self.root(), path, hash))
        {
            Ok(v) => Ok(entry(&v["item"], path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The file at `path` deleted (one that isn't there: done).
    pub fn delete(&self, path: &str) -> io::Result<()> {
        let path = clean_path(path, false)?;
        match self.rc.call(
            "operations/deletefile",
            &json!({"fs": self.root(), "remote": path}),
        ) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Folder `dir` made, with the folders above it (on a store without folders:
    /// nothing to do).
    pub fn mkdir(&self, dir: &str) -> io::Result<()> {
        let dir = clean_path(dir, true)?;
        self.rc
            .call(
                "operations/mkdir",
                &json!({"fs": self.root(), "remote": dir}),
            )
            .map(|_| ())
            .map_err(|e| self.plainly(e))
    }

    /// The file `local` (a full path) sent to `path`, `progress` told (bytes sent, bytes
    /// in all) as it goes, then checked there.
    pub fn upload(
        &self,
        local: &Path,
        path: &str,
        mut progress: impl FnMut(u64, u64),
    ) -> io::Result<()> {
        let path = clean_path(path, false)?;
        let (dir, name) = local_parts(local)?;
        let size = std::fs::metadata(local)?.len();
        self.run_job(
            "operations/copyfile",
            copy_params(&dir, &name, &self.root(), &path),
            &mut progress,
        )?;
        self.check(&dir, &name, &path, size)
    }

    /// The file at `path` fetched to `local` (a full path; its folder made if missing),
    /// `progress` told (bytes fetched, bytes in all) as it goes, then checked.
    pub fn download(
        &self,
        path: &str,
        local: &Path,
        mut progress: impl FnMut(u64, u64),
    ) -> io::Result<()> {
        let path = clean_path(path, false)?;
        let (dir, name) = local_parts(local)?;
        if let Some(p) = local.parent() {
            std::fs::create_dir_all(p)?;
        }
        self.run_job(
            "operations/copyfile",
            copy_params(&self.root(), &path, &dir, &name),
            &mut progress,
        )?;
        let size = std::fs::metadata(local)?.len();
        self.check(&dir, &name, &path, size)
    }

    /// The copy of local file `name` in folder `dir` at `path` checked: the same size,
    /// and the same hash where the remote gives one cheaply (rclone checks the hash of
    /// each copy too, where both sides have one).
    fn check(&self, dir: &str, name: &str, path: &str, size: u64) -> io::Result<()> {
        let hash = self.hash_kind();
        let there = self
            .stat_with(path, hash.as_deref())?
            .ok_or_else(|| io::Error::other(format!("{path}: not in the place after the copy")))?;
        if there.size != size {
            return Err(idn_common::err::invalid_data(format!(
                "{path}: {} bytes in the place, {size} here",
                there.size
            )));
        }
        if let Some(kind) = &hash
            && let Some(theirs) = there.hashes.get(kind)
        {
            let v = self.run_job(
                "operations/hashsumfile",
                json!({"fs": dir, "remote": name, "hashType": kind}),
                &mut |_, _| {},
            )?;
            let mine = v["hash"].as_str().unwrap_or("");
            if !mine.eq_ignore_ascii_case(theirs) {
                return Err(idn_common::err::invalid_data(format!(
                    "{path}: its {kind} in the place isn't the one here"
                )));
            }
        }
        Ok(())
    }

    /// The hash checks use in this remote ([`pick_hash`]), asked of rclone once.
    fn hash_kind(&self) -> Option<String> {
        if let Some(h) = self.hash.lock_ok().clone() {
            return h;
        }
        // (Not kept when rclone couldn't say: asked again next time.)
        let info = self
            .rc
            .call("operations/fsinfo", &json!({"fs": self.root()}))
            .ok()?;
        let h = pick_hash(&info);
        *self.hash.lock_ok() = Some(h.clone());
        h
    }

    /// `method` run as rclone's job (long ones don't hold one call open), `progress` told
    /// its bytes as it goes: its output.
    fn run_job(
        &self,
        method: &str,
        mut params: Value,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<Value> {
        params["_async"] = json!(true);
        let started = self.rc.call(method, &params)?;
        let id = started["jobid"]
            .as_u64()
            .ok_or_else(|| io::Error::other(format!("rclone {method}: no job: {started}")))?;
        let group = format!("job/{id}");
        let mut wait = Duration::from_millis(50);
        loop {
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(1));
            let s = self.rc.call("job/status", &json!({ "jobid": id }))?;
            if let Ok(st) = self
                .rc
                .call("core/stats", &json!({"group": group, "short": true}))
            {
                progress(
                    st["bytes"].as_u64().unwrap_or(0),
                    st["totalBytes"].as_u64().unwrap_or(0),
                );
            }
            if s["finished"] == true {
                let _ = self
                    .rc
                    .call("core/stats-delete", &json!({ "group": group }));
                return job_result(method, &s);
            }
        }
    }
}

/// A path in a place, as rclone takes it: `/` between its parts, none empty, `.` or `..`,
/// no `\` or control characters; "" (the top) only where `top_ok`.
pub fn clean_path(path: &str, top_ok: bool) -> io::Result<String> {
    let p = path.trim_matches('/');
    if p.is_empty() {
        return if top_ok {
            Ok(String::new())
        } else {
            Err(idn_common::err::invalid_input("a path in the place: empty"))
        };
    }
    if p.contains('\\')
        || p.chars().any(char::is_control)
        || p.split('/').any(|x| x.is_empty() || x == "." || x == "..")
    {
        return Err(idn_common::err::invalid_input(format!(
            "{path:?}: a path in the place (`/` between folders, no `.` or `..`)"
        )));
    }
    Ok(p.to_owned())
}

/// A local file's folder and name, as rclone takes them; it must be a full path.
fn local_parts(local: &Path) -> io::Result<(String, String)> {
    let bad = || idn_common::err::invalid_input(format!("{}: a file's full path", local.display()));
    if !local.is_absolute() {
        return Err(bad());
    }
    let name = local.file_name().ok_or_else(bad)?.to_string_lossy();
    let dir = local.parent().ok_or_else(bad)?.to_string_lossy();
    Ok((dir.into_owned(), name.into_owned()))
}

/// rclone's `operations/copyfile` from one place to another.
fn copy_params(src_fs: &str, src: &str, dst_fs: &str, dst: &str) -> Value {
    json!({"srcFs": src_fs, "srcRemote": src, "dstFs": dst_fs, "dstRemote": dst})
}

/// rclone's `operations/getfile` of `path`, its bytes as base64 (any bytes come whole).
fn get_params(root: &str, path: &str) -> Value {
    json!({"fs": root, "remote": path, "base64": true})
}

/// rclone's `operations/list` of folder `dir`.
fn list_params(root: &str, dir: &str) -> Value {
    json!({"fs": root, "remote": dir, "opt": {"noMimeType": true}})
}

/// rclone's `operations/stat` of `path`, with its hash `hash` when given.
fn stat_params(root: &str, path: &str, hash: Option<&str>) -> Value {
    let mut opt = json!({"noMimeType": true});
    if let Some(h) = hash {
        opt["showHash"] = json!(true);
        opt["hashTypes"] = json!([h]);
    }
    json!({"fs": root, "remote": path, "opt": opt})
}

/// The bytes in rclone's `operations/getfile` answer (`result`, base64).
fn got(v: &Value) -> io::Result<Vec<u8>> {
    let s = v["result"]
        .as_str()
        .ok_or_else(|| idn_common::err::invalid_data("rclone's getfile: no result"))?;
    // (Either base64 alphabet; padding added where left off.)
    let mut s: String = s
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    while !s.len().is_multiple_of(4) {
        s.push('=');
    }
    idn_common::text::unbase64(&s)
        .ok_or_else(|| idn_common::err::invalid_data("rclone's getfile: not base64"))
}

/// The entries in rclone's `operations/list` answer for folder `dir`.
fn entries(v: &Value, dir: &str) -> Vec<Entry> {
    v["list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| {
            let name = x["Name"].as_str()?;
            let path = if dir.is_empty() {
                name.to_owned()
            } else {
                format!("{dir}/{name}")
            };
            entry(x, &path)
        })
        .collect()
}

/// An entry from one of rclone's items (lsjson's form) at `path`; `None` for `null`.
fn entry(x: &Value, path: &str) -> Option<Entry> {
    if !x.is_object() {
        return None;
    }
    let name = x["Name"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path).to_owned());
    let hashes = x["Hashes"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, h)| Some((hash_name(k), h.as_str()?.to_owned())))
                .filter(|(_, h)| !h.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Some(Entry {
        name,
        path: path.to_owned(),
        size: x["Size"].as_i64().filter(|s| *s > 0).unwrap_or(0) as u64,
        mtime: x["ModTime"].as_str().and_then(unix_secs).unwrap_or(0),
        is_dir: x["IsDir"] == true,
        hashes,
    })
}

/// A hash's name as rclone's calls take it (`SHA-1` → `sha1`).
fn hash_name(k: &str) -> String {
    k.chars()
        .filter(|c| *c != '-')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The hash to check copies with in a remote, from rclone's `operations/fsinfo` answer:
/// the first of [`HASHES`] it has, unless its hashes are slow to make (a share's or a
/// folder's: read whole each time; rclone's own check of each copy covers those).
pub(crate) fn pick_hash(info: &Value) -> Option<String> {
    if info["Features"]["SlowHash"] == true {
        return None;
    }
    let have: Vec<String> = info["Hashes"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(hash_name)
        .collect();
    HASHES
        .into_iter()
        .find(|k| have.iter().any(|h| h.as_str() == *k))
        .map(str::to_owned)
}

/// A finished job's end, from rclone's `job/status` answer: its output, or its error (of
/// kind [`io::ErrorKind::NotFound`] when what it was given isn't there).
pub(crate) fn job_result(method: &str, s: &Value) -> io::Result<Value> {
    if s["success"] == true {
        return Ok(s["output"].clone());
    }
    let why = &crate::rc::hidden(s["error"].as_str().unwrap_or("failed"));
    let kind = if !crate::rc::refused(why)
        && (why.contains("object not found") || why.contains("directory not found"))
    {
        io::ErrorKind::NotFound
    } else {
        io::ErrorKind::Other
    };
    Err(io::Error::new(kind, format!("rclone {method}: {why}")))
}

/// An RFC 3339 time (`2017-05-31T16:15:57.034468261+01:00`, `…Z`) as Unix seconds.
fn unix_secs(t: &str) -> Option<u64> {
    let b = t.as_bytes();
    if b.len() < 20 || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let s = t.get(r)?;
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())
            .flatten()
    };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    // (Fractions of a second left out.)
    let mut rest = &t[19..];
    if let Some(f) = rest.strip_prefix('.') {
        let n = f.bytes().take_while(u8::is_ascii_digit).count();
        rest = &f[n..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ if rest.len() == 6 && rest.as_bytes()[3] == b':' => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            sign * (oh * 3600 + om * 60)
        }
        _ => return None,
    };
    let days = crate::backup::days_from_civil(y, mo, d);
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + s - offset).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_a_place() {
        assert_eq!(
            clean_path("/journal/a.json", false).unwrap(),
            "journal/a.json"
        );
        assert_eq!(clean_path("sets/", true).unwrap(), "sets");
        assert_eq!(clean_path("", true).unwrap(), "");
        assert!(clean_path("", false).is_err());
        assert!(clean_path("/", false).is_err());
        assert!(clean_path("a/../b", false).is_err());
        assert!(clean_path("./a", false).is_err());
        assert!(clean_path("a//b", false).is_err());
        assert!(clean_path("a\\b", false).is_err());
        assert!(clean_path("a\nb", false).is_err());
        // Names as they are otherwise (spaces, colons, other scripts).
        assert_eq!(
            clean_path("Easter 2027/Ünïcode: take 2.mp4", false).unwrap(),
            "Easter 2027/Ünïcode: take 2.mp4"
        );
    }

    #[test]
    fn local_files_by_their_full_path() {
        assert!(local_parts(Path::new("relative/file")).is_err());
        if cfg!(unix) {
            let (d, n) = local_parts(Path::new("/srv/media/a.mp4")).unwrap();
            assert_eq!((d.as_str(), n.as_str()), ("/srv/media", "a.mp4"));
            assert!(local_parts(Path::new("/")).is_err());
        }
    }

    #[test]
    fn calls_as_rclone_takes_them() {
        let root = "/mnt/share/IDN/sync";
        assert_eq!(
            copy_params("/tmp/w", "put-1-0", root, "journal/7.json"),
            json!({"srcFs": "/tmp/w", "srcRemote": "put-1-0", "dstFs": root,
                "dstRemote": "journal/7.json"})
        );
        assert_eq!(
            get_params(root, "index.json"),
            json!({"fs": root, "remote": "index.json", "base64": true})
        );
        assert_eq!(
            list_params(root, ""),
            json!({"fs": root, "remote": "", "opt": {"noMimeType": true}})
        );
        assert_eq!(
            stat_params(root, "a.mp4", Some("md5")),
            json!({"fs": root, "remote": "a.mp4",
                "opt": {"noMimeType": true, "showHash": true, "hashTypes": ["md5"]}})
        );
        assert_eq!(
            stat_params(root, "a.mp4", None),
            json!({"fs": root, "remote": "a.mp4", "opt": {"noMimeType": true}})
        );
    }

    #[test]
    fn bytes_got_whole() {
        // "hi\n\xff" as rclone's getfile answers it with base64.
        assert_eq!(got(&json!({"result": "aGkK/w=="})).unwrap(), b"hi\n\xff");
        // The URL-safe alphabet, padding left off.
        assert_eq!(got(&json!({"result": "aGkK_w"})).unwrap(), b"hi\n\xff");
        assert_eq!(got(&json!({"result": ""})).unwrap(), b"");
        assert!(got(&json!({})).is_err());
        assert!(got(&json!({"result": "@@@@"})).is_err());
    }

    #[test]
    fn listings_read() {
        // As the manual gives operations/list's answer (lsjson's items).
        let v = json!({"list": [
            {"Path": "journal/1.json", "Name": "1.json", "Size": 812, "MimeType": "",
                "ModTime": "2026-12-14T03:15:00Z", "IsDir": false},
            {"Path": "journal/old", "Name": "old", "Size": -1,
                "ModTime": "2026-12-14T03:15:00.5+01:00", "IsDir": true},
            {"Path": "journal/x", "Size": 1}
        ]});
        let l = entries(&v, "journal");
        assert_eq!(l.len(), 2);
        assert_eq!(
            l[0],
            Entry {
                name: "1.json".into(),
                path: "journal/1.json".into(),
                size: 812,
                mtime: 1_797_218_100,
                is_dir: false,
                hashes: BTreeMap::new(),
            }
        );
        assert!(l[1].is_dir);
        assert_eq!(l[1].size, 0);
        assert_eq!(l[1].mtime, 1_797_218_100 - 3600);
        assert!(entries(&json!({}), "").is_empty());
    }

    #[test]
    fn a_file_looked_at() {
        let v = json!({"item": {"Path": "media/a.mp4", "Name": "a.mp4", "Size": 6,
            "ModTime": "2017-05-31T16:15:57.034468261+01:00", "IsDir": false,
            "Hashes": {"MD5": "b1946ac92492d2347c6235b4d2611184", "SHA-1": "",
                "sha256": "abc"}}});
        let e = entry(&v["item"], "media/a.mp4").unwrap();
        assert_eq!(e.mtime, 1_496_243_757);
        assert_eq!(e.hashes["md5"], "b1946ac92492d2347c6235b4d2611184");
        // A hash the remote has no value for isn't one.
        assert!(!e.hashes.contains_key("sha1"));
        assert_eq!(e.hashes["sha256"], "abc");
        assert_eq!(entry(&json!({"item": null})["item"], "x"), None);
    }

    #[test]
    fn the_hash_copies_are_checked_with() {
        let s3 = json!({"Name": "s3", "Hashes": ["md5"], "Features": {"SlowHash": false}});
        assert_eq!(pick_hash(&s3).as_deref(), Some("md5"));
        let drive = json!({"Hashes": ["sha256", "sha1", "md5"], "Features": {}});
        assert_eq!(pick_hash(&drive).as_deref(), Some("md5"));
        let local = json!({"Hashes": ["md5", "sha1"], "Features": {"SlowHash": true}});
        assert_eq!(pick_hash(&local), None);
        assert_eq!(pick_hash(&json!({"Hashes": ["quickxor"]})), None);
        assert_eq!(pick_hash(&json!({})), None);
    }

    #[test]
    fn jobs_ended() {
        let ok = json!({"finished": true, "success": true, "error": "",
            "output": {"hash": "abc", "hashType": "md5"}});
        assert_eq!(
            job_result("operations/hashsumfile", &ok).unwrap()["hash"],
            "abc"
        );
        let gone = json!({"finished": true, "success": false, "error": "object not found"});
        assert_eq!(
            job_result("operations/copyfile", &gone).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let failed = json!({"finished": true, "success": false, "error": "quota exceeded"});
        assert_eq!(
            job_result("operations/copyfile", &failed)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
    }

    #[test]
    fn times_read() {
        assert_eq!(unix_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_secs("2026-12-14T03:15:00Z"), Some(1_797_218_100));
        assert_eq!(
            unix_secs("2017-05-31T16:15:57.034468261+01:00"),
            Some(1_496_243_757)
        );
        assert_eq!(unix_secs("2026-12-14T03:15:00-02:30"), Some(1_797_227_100));
        assert_eq!(unix_secs("2026-12-14"), None);
        assert_eq!(unix_secs("2026-12-14T03:15:00"), None);
        assert_eq!(unix_secs("2026-13-14T03:15:00Z"), None);
    }
}
