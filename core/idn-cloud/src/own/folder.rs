//! A folder as a copy's destination, written with this crate's own code
//! ([`FolderPlace`]).

use super::{Entry, Place, join, path_ok};
use crate::Remote;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// What a file's name ends in while it is being written into a destination: never a
/// file of the copy, and removed when found left over.
pub(crate) const PARTIAL: &str = ".partial";

/// The bytes read and written at a time.
const CHUNK: usize = 256 * 1024;

/// A [`Remote::Folder`]: before every call its mount (when it names one) is asked for,
/// so nothing lands on the disk under a share that dropped.
pub(crate) struct FolderPlace {
    remote: Remote,
    root: PathBuf,
    /// The folder is made when a write finds it isn't there (its `create`).
    create: bool,
}

impl FolderPlace {
    /// The folder `remote` names (a [`Remote::Folder`]; any other kind: the empty
    /// path, which every call refuses).
    pub(crate) fn new(remote: Remote) -> FolderPlace {
        let (root, create) = match &remote {
            Remote::Folder { path, create, .. } => (PathBuf::from(path), *create),
            _ => (PathBuf::new(), false),
        };
        FolderPlace {
            remote,
            root,
            create,
        }
    }

    /// `path` in the folder, once the folder may be used: its share mounted, and the
    /// folder itself there. One that isn't there is made for a `write` when the
    /// destination says so; for anything else it is then a folder with nothing in it.
    fn at(&self, path: &str, write: bool) -> io::Result<PathBuf> {
        if self.root.as_os_str().is_empty() {
            return Err(idn_common::err::invalid_input(
                "the destination names no folder",
            ));
        }
        self.remote.mounted()?;
        // (Made only when the destination says so: a folder that is gone may be a drive
        // that was taken out, and what is under it then isn't the destination. Never by
        // a read or a listing.)
        match fs::metadata(&self.root) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("{}: a file, not a folder", self.root.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.create => {
                if write {
                    fs::create_dir_all(&self.root).map_err(|e| about(&self.root, e))?;
                }
            }
            Err(e) => return Err(about(&self.root, e)),
        }
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Ok(self.root.clone());
        }
        if !path_ok(path) {
            return Err(idn_common::err::invalid_input(format!(
                "{path}: not a path in the destination"
            )));
        }
        Ok(path
            .split('/')
            .fold(self.root.clone(), |p, part| p.join(part)))
    }
}

/// `e` with the path it is about in front.
fn about(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

impl Place for FolderPlace {
    /// (Asked before a copy: the folder is made here when the destination says so.)
    fn reach(&self, _folder: &str) -> io::Result<()> {
        self.at("", true).map(|_| ())
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let top = self.at(dir, false)?;
        let mut todo: Vec<(PathBuf, String)> = vec![(top, String::new())];
        while let Some((at, rel)) = todo.pop() {
            let entries = match fs::read_dir(&at) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(about(&at, e)),
            };
            for entry in entries {
                let entry = entry.map_err(|e| about(&at, e))?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let path = join(&rel, &name);
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    todo.push((entry.path(), path));
                } else if kind.is_file() {
                    let Ok(m) = entry.metadata() else {
                        continue;
                    };
                    let modified = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs());
                    each(Entry {
                        path,
                        size: m.len(),
                        modified,
                    })?;
                }
            }
        }
        Ok(())
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let at = self.at(dir, false)?;
        let entries = match fs::read_dir(&at) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(about(&at, e)),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| about(&at, e))?;
            if entry.file_type().is_ok_and(|k| k.is_dir())
                && let Ok(name) = entry.file_name().into_string()
            {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        modified: u64,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let to = self.at(path, true)?;
        let mut src = File::open(from)?;
        let size = src.metadata()?.len();
        if let Some(dir) = to.parent() {
            fs::create_dir_all(dir).map_err(|e| about(dir, e))?;
        }
        let mut name = to.file_name().unwrap_or_default().to_owned();
        name.push(PARTIAL);
        let tmp = to.with_file_name(name);
        let written = (|| {
            let mut out = File::create(&tmp)?;
            let mut buf = vec![0u8; CHUNK];
            let mut done = 0u64;
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
                done += n as u64;
                if !moved(done, size.max(done)) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
                }
            }
            out.set_modified(UNIX_EPOCH + Duration::from_secs(modified))?;
            out.sync_all()?;
            Ok(())
        })();
        match written.and_then(|()| fs::rename(&tmp, &to)) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(if e.kind() == io::ErrorKind::Interrupted {
                    e
                } else {
                    about(&to, e)
                })
            }
        }
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (a, b) = (self.at(from, false)?, self.at(to, false)?);
        // (Nothing to move: no folder made for it.)
        fs::symlink_metadata(&a).map_err(|e| about(&a, e))?;
        if let Some(dir) = b.parent() {
            fs::create_dir_all(dir).map_err(|e| about(dir, e))?;
        }
        fs::rename(&a, &b).map_err(|e| about(&a, e))?;
        // (The folders it leaves empty go with it, up to the top.)
        let mut dir = a.parent();
        while let Some(d) = dir {
            if d == self.root || !d.starts_with(&self.root) || fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        Ok(())
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        let at = self.at(path, false)?;
        match fs::remove_file(&at) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(about(&at, e)),
        }
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        if dir.trim_matches('/').is_empty() {
            return Err(idn_common::err::invalid_input(
                "the destination's top is never removed",
            ));
        }
        let at = self.at(dir, false)?;
        match fs::remove_dir_all(&at) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(about(&at, e)),
        }
    }

    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let at = self.at(path, false)?;
        let mut f = match File::open(&at) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(about(&at, e)),
        };
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            let n = f.read(&mut buf).map_err(|e| about(&at, e))?;
            if n == 0 {
                return Ok(Some(done));
            }
            sink(&buf[..n])?;
            done += n as u64;
        }
    }

    fn keeps_times(&self) -> bool {
        true
    }
}
