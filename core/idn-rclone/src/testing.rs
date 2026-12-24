//! For tests, here and in the crates above: a stand-in for a running rclone ([`Stand`]).

use crate::place::{Calls, Sums};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

/// Asked before a call to a [`Stand`] is made: the error it fails with, if it is to.
pub type Fails = Box<dyn Fn(&str, &Value) -> Option<String> + Send + Sync>;

/// A remote that is a folder here, answering rclone's calls as rclone would: jobs end
/// at once (or never, `hang`). Every call is kept.
#[derive(Default)]
pub struct Stand {
    /// Its jobs never end.
    pub hang: bool,
    /// Calls that fail, not made (a connection lost at one of them).
    pub fails: Option<Fails>,
    /// What rclone says of the remote (`operations/fsinfo`), in place of the usual.
    pub info: Option<Value>,
    /// Every listing fails with this error.
    pub refuse: Option<String>,
    /// The files (by their paths in the folder asked for) that can't be read back.
    pub unreadable: BTreeSet<String>,
    /// The hashes the remote says it keeps for its files, by path; none: it keeps none
    /// cheaply.
    pub kept: Sums,
    /// The room the remote says it has (`operations/about`); none: it has no such question.
    pub about: Option<Value>,
    /// The jobs started, by their ids: what each ended with.
    pub jobs: Mutex<BTreeMap<u64, Value>>,
    /// The calls made ([`Stand::calls`]).
    pub made: Mutex<Vec<(String, Value)>>,
}

impl Stand {
    /// Every call made so far, with what it was given.
    pub fn calls(&self) -> Vec<(String, Value)> {
        self.made.lock_ok().clone()
    }

    /// The names of the calls made so far.
    pub fn methods(&self) -> Vec<String> {
        self.calls().into_iter().map(|(m, _)| m).collect()
    }

    /// The files and folders under `dir`, as paths from it.
    fn walk(dir: &Path, prefix: &str, recurse: bool, out: &mut Vec<(String, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = crate::path::join(prefix, &e.file_name().to_string_lossy());
            out.push((path.clone(), e.path()));
            if recurse && e.path().is_dir() {
                Stand::walk(&e.path(), &path, true, out);
            }
        }
    }

    fn entry(&self, path: &str, at: &Path, opt: &Value) -> Option<Value> {
        let m = std::fs::metadata(at).ok()?;
        let size = if m.is_dir() { -1 } else { m.len() as i64 };
        let name = at.file_name()?.to_string_lossy().into_owned();
        let mut x = json!({"Path": path, "Name": name, "Size": size, "IsDir": m.is_dir()});
        if opt["noModTime"] != true {
            let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
            x["ModTime"] = json!(rfc3339_east(t.as_secs()));
        }
        if opt["showHash"] == true
            && let Some(h) = self.kept.get(path)
        {
            x["Hashes"] = json!({ "md5": h });
        }
        Some(x)
    }

    fn run(&self, method: &str, p: &Value) -> Result<Value, String> {
        let text = |k: &str| p[k].as_str().unwrap_or("").to_owned();
        let dir = PathBuf::from(text("fs"));
        match method {
            "operations/list" => {
                if let Some(e) = &self.refuse {
                    return Err(e.clone());
                }
                if !dir.is_dir() {
                    return Err("directory not found".into());
                }
                let opt = &p["opt"];
                let mut all = Vec::new();
                Stand::walk(&dir, "", opt["recurse"] == true, &mut all);
                let list: Vec<Value> = all
                    .iter()
                    .filter(|(_, at)| {
                        !(opt["dirsOnly"] == true && !at.is_dir())
                            && !(opt["filesOnly"] == true && at.is_dir())
                    })
                    .filter_map(|(path, at)| self.entry(path, at, opt))
                    .collect();
                Ok(json!({ "list": list }))
            }
            "operations/stat" => {
                let name = text("remote");
                Ok(json!({"item": self.entry(&name, &dir.join(&name), &p["opt"])}))
            }
            "operations/hashsum" => {
                if p["download"] != true {
                    return Err("not read back: no download asked for".into());
                }
                let mut all = Vec::new();
                Stand::walk(&dir, "", true, &mut all);
                // (Whatever kind is asked for: the SHA-256.)
                let lines: Vec<String> = all
                    .into_iter()
                    .filter(|(_, at)| at.is_file())
                    .map(|(path, at)| match crate::sha256_file(&at) {
                        Ok(h) if !self.unreadable.contains(&path) => format!("{h}  {path}"),
                        _ => format!("{:>64}  {path}", "ERROR"),
                    })
                    .collect();
                Ok(json!({"hashType": p["hashType"], "hashsum": lines}))
            }
            "operations/copyfile" => {
                let from = Path::new(&text("srcFs")).join(text("srcRemote"));
                let to = Path::new(&text("dstFs")).join(text("dstRemote"));
                let modified = std::fs::metadata(&from)
                    .and_then(|m| m.modified())
                    .map_err(|_| "object not found".to_owned())?;
                make_folder_of(&to);
                std::fs::copy(from, &to)
                    .and_then(|_| {
                        let f = std::fs::File::options().write(true).open(&to)?;
                        f.set_modified(modified)
                    })
                    .map(|()| json!({}))
                    .map_err(|_| "object not found".into())
            }
            "operations/movefile" => {
                let from = Path::new(&text("srcFs")).join(text("srcRemote"));
                let to = Path::new(&text("dstFs")).join(text("dstRemote"));
                if !from.is_file() {
                    return Err("object not found".into());
                }
                make_folder_of(&to);
                std::fs::rename(from, to)
                    .map(|()| json!({}))
                    .map_err(|e| e.to_string())
            }
            // (A folder in one step; never asked for one that is there.)
            "sync/move" => {
                let (from, to) = (PathBuf::from(text("srcFs")), PathBuf::from(text("dstFs")));
                if !from.is_dir() {
                    return Err("directory not found".into());
                }
                if to.exists() {
                    return Err("directory already exists".into());
                }
                make_folder_of(&to);
                std::fs::rename(from, to)
                    .map(|()| json!({}))
                    .map_err(|e| e.to_string())
            }
            "operations/deletefile" => std::fs::remove_file(dir.join(text("remote")))
                .map(|()| json!({}))
                .map_err(|_| "object not found".into()),
            "operations/rmdirs" => {
                let mut all = Vec::new();
                Stand::walk(&dir, "", true, &mut all);
                // (The deepest first; one that holds something isn't removed.)
                for (_, at) in all.iter().rev().filter(|(_, at)| at.is_dir()) {
                    let _ = std::fs::remove_dir(at);
                }
                Ok(json!({}))
            }
            "operations/purge" => std::fs::remove_dir_all(&dir)
                .map(|()| json!({}))
                .map_err(|_| "directory not found".into()),
            "operations/about" => self
                .about
                .clone()
                .ok_or_else(|| "Stand-in root doesn't support about".to_owned()),
            other => Err(format!("not a call the stand-in answers: {other}")),
        }
    }
}

fn make_folder_of(file: &Path) {
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
}

impl Calls for Stand {
    fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        self.made
            .lock_ok()
            .push((method.to_owned(), params.clone()));
        if let Some(e) = self.fails.as_ref().and_then(|f| f(method, params)) {
            return Err(io::Error::other(e));
        }
        match method {
            "operations/fsinfo" if self.info.is_some() => Ok(self.info.clone().unwrap_or_default()),
            "operations/fsinfo" if self.kept.is_empty() => {
                Ok(json!({"Hashes": ["md5", "sha1", "sha256"], "Features": {"SlowHash": true}}))
            }
            "operations/fsinfo" => Ok(json!({"Hashes": ["md5"], "Features": {"SlowHash": false}})),
            "job/status" => Ok(params["jobid"]
                .as_u64()
                .and_then(|id| self.jobs.lock_ok().get(&id).cloned())
                .unwrap_or(json!({"finished": false}))),
            "job/stop" | "core/stats-delete" | "core/stats" => Ok(json!({})),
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

/// `t` (Unix seconds) as rclone may write it: an hour east of UTC, with a fraction of a
/// second.
pub fn rfc3339_east(t: u64) -> String {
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
