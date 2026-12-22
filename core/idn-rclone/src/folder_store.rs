//! A folder destination ([`Remote::Folder`]) as an object store, by IDN's own code: no
//! rclone program is started for it. The calls are those of [`idn_s3::Client`] (the same
//! names, arguments and answers), so a caller takes one or the other.
//!
//! The files lie as a folder served as an S3 store left them: an object of bucket
//! `BUCKET` at key `a/b/c.opus` is the file `PATH/BUCKET/a/b/c.opus`, readable without
//! IDN. A write goes to a name ending in `.part` beside the file (a name the backups and
//! the library take as a file being written), is flushed to the disk, then takes the
//! file's name: a reader sees the old object or the new one, never part of one.
//!
//! Before every call the folder's mount (if it names one) is asked for
//! ([`Remote::mounted`]) and the folder itself must be there, so nothing lands on the
//! disk under a share that dropped and a share that dropped doesn't read as empty. Those
//! errors are `NotConnected` and `NotFound`; a refusal by the system is
//! `PermissionDenied`; a key that can't name a file is `InvalidInput`. A destination set
//! to make its folder (its `create`) has it made at the first write instead, once its
//! mount was found mounted; until then a read finds no object in it and makes nothing.

use crate::Remote;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

/// How much is copied between two calls of a progress callback.
const CHUNK: usize = 1 << 20;

/// A folder destination's bucket: the folder `bucket` in the destination's folder.
#[derive(Debug, Clone)]
pub struct FolderStore {
    remote: Remote,
    /// The destination's folder.
    root: PathBuf,
    bucket: String,
    /// The destination's folder is made at the first write when it isn't there.
    create: bool,
}

fn bad(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::invalid_input(format!("folder: {m}"))
}

/// `e` saying what it was about (`folder PATH: …`), its kind kept.
fn about(e: io::Error, path: &Path) -> io::Error {
    io::Error::new(e.kind(), format!("folder {}: {e}", path.display()))
}

/// Whether `part` is one plain name of a file or folder (not `.`, `..`, a drive or a
/// root, nothing a system reads as a separator).
fn plain_part(part: &str) -> bool {
    if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut c = Path::new(part).components();
    matches!((c.next(), c.next()), (Some(Component::Normal(n)), None) if n == part)
}

/// The key's parts, each a plain name ([`plain_part`]); `InvalidInput` otherwise (empty,
/// absolute, an empty, `.` or `..` part, a backslash or a NUL).
fn key_parts(key: &str) -> io::Result<Vec<&str>> {
    if key.is_empty() {
        return Err(bad("a key can't be empty"));
    }
    if key.starts_with('/') {
        return Err(bad("a key can't start with /"));
    }
    let parts: Vec<&str> = key.split('/').collect();
    if parts.iter().any(|p| !plain_part(p)) {
        return Err(bad(
            "a key is names joined by /, none empty, . or .., with no \\ or NUL",
        ));
    }
    Ok(parts)
}

/// The file `path` is a file now: its size; `None` when there is none (or a folder is
/// there, which holds other objects, not this one).
fn file_size(path: &Path) -> io::Result<Option<u64>> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => Ok(Some(m.len())),
        Ok(_) => Ok(None),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(about(e, path)),
    }
}

/// The folder `dir`'s entries written to the disk (where the system can do it): a
/// rename in it outlives a power cut.
#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

/// What `fill` writes put into `out` (the new file `temp`), flushed to the disk, then
/// `temp` moved to `file`.
fn fill_and_move(
    mut out: File,
    fill: &mut dyn FnMut(&mut File) -> io::Result<()>,
    temp: &Path,
    file: &Path,
) -> io::Result<()> {
    fill(&mut out)?;
    out.sync_all().map_err(|e| about(e, temp))?;
    drop(out);
    std::fs::rename(temp, file).map_err(|e| about(e, file))
}

impl FolderStore {
    /// The folder destination `remote`'s bucket `bucket` (a folder of that name in it,
    /// made at the first write). Its settings are checked; nothing is reached.
    pub fn new(remote: &Remote, bucket: &str) -> io::Result<FolderStore> {
        let Remote::Folder { path, create, .. } = remote else {
            return Err(bad(format!(
                "a folder destination, not {} (reached through rclone)",
                remote.kind()
            )));
        };
        remote.check()?;
        if !plain_part(bucket) {
            return Err(bad(
                "bucket: one folder's name (no /, \\, . or .. and not empty)",
            ));
        }
        Ok(FolderStore {
            remote: remote.clone(),
            root: PathBuf::from(path),
            bucket: bucket.to_owned(),
            create: *create,
        })
    }

    /// The destination it was made from.
    pub fn remote(&self) -> &Remote {
        &self.remote
    }

    /// The bucket's name.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// The bucket's folder (`PATH/BUCKET`).
    pub fn dir(&self) -> PathBuf {
        self.root.join(&self.bucket)
    }

    /// Whether it can be used now: the folder's mount (if it names one) mounted
    /// (`NotConnected` otherwise) and the folder there (`NotFound` otherwise, unless it is
    /// made at the first write; a file there, `InvalidInput`). Asked before every call.
    pub fn ready(&self) -> io::Result<()> {
        self.remote.mounted()?;
        match std::fs::metadata(&self.root) {
            Ok(m) if m.is_dir() => Ok(()),
            Ok(_) => Err(bad(format!("{} isn't a folder", self.root.display()))),
            // (Made by the first write, as the folders in it are: nothing in it until
            // then.)
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.create => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "folder {} isn't there (a share or a disk not attached?): nothing is written \
                     or read until it is",
                    self.root.display()
                ),
            )),
            Err(e) => Err(about(e, &self.root)),
        }
    }

    /// The file of the object at `key`, once [`FolderStore::ready`].
    fn file(&self, key: &str) -> io::Result<PathBuf> {
        let parts = key_parts(key)?;
        self.ready()?;
        let mut p = self.dir();
        p.extend(parts);
        Ok(p)
    }

    /// A new name beside `file` for what is being written to it (`NAME.RANDOM.part`).
    fn temp_for(file: &Path) -> PathBuf {
        let mut name = file.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{}.part", idn_open_protocol::random::token_hex(4)));
        file.with_file_name(name)
    }

    /// `file` written whole from what `fill` writes into a new file beside it, then
    /// moved into place: a reader never sees part of it. Its folders are made as needed
    /// (the destination's own too, once [`FolderStore::ready`] allowed that).
    /// What `fill` fails with leaves nothing behind.
    fn write_whole(
        &self,
        file: &Path,
        fill: &mut dyn FnMut(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        let parent = file
            .parent()
            .ok_or_else(|| bad("the object's file has no folder"))?;
        let temp = Self::temp_for(file);
        // (A delete may take away an emptied folder between the folder made and the file
        // made in it: made again.)
        let mut tries = 0;
        let out = loop {
            std::fs::create_dir_all(parent).map_err(|e| about(e, parent))?;
            match OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(f) => break f,
                Err(e) if e.kind() == io::ErrorKind::NotFound && tries < 3 => tries += 1,
                Err(e) => return Err(about(e, &temp)),
            }
        };
        let written = fill_and_move(out, fill, &temp, file);
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
            return written;
        }
        sync_dir(parent);
        Ok(())
    }

    /// Puts `body` at `key`, replacing what was there (`content_type` isn't kept: a
    /// folder keeps none).
    pub fn put(&self, key: &str, body: &[u8], content_type: &str) -> io::Result<()> {
        let _ = content_type;
        let file = self.file(key)?;
        self.write_whole(&file, &mut |out: &mut File| {
            out.write_all(body).map_err(|e| about(e, &file))
        })
    }

    /// Puts the file at `path` at `key` (`content_type` isn't kept). `progress` is told
    /// the bytes copied so far and the file's size; returning `false` stops the copy (an
    /// error of kind `Interrupted`), the object as it was.
    pub fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let _ = content_type;
        let file = self.file(key)?;
        let mut from = File::open(path)?;
        let size = from.metadata()?.len();
        let mut buf = vec![0u8; CHUNK];
        self.write_whole(&file, &mut |out: &mut File| {
            let mut done = 0u64;
            loop {
                let n = match from.read(&mut buf) {
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| about(e, &file))?;
                done += n as u64;
                if !progress(done, size.max(done)) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "folder: the copy was stopped",
                    ));
                }
            }
            if done == 0 {
                progress(0, 0);
            }
            Ok(())
        })
    }

    /// The object at `key`, whole (up to [`idn_s3::GET_MAX`]; a larger one is read in
    /// ranges); `None` when there is none.
    pub fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        let file = self.file(key)?;
        let Some(size) = file_size(&file)? else {
            return Ok(None);
        };
        if size > idn_s3::GET_MAX as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "folder: {key} is larger than one read gives ({} MiB): read it in ranges",
                    idn_s3::GET_MAX >> 20
                ),
            ));
        }
        match std::fs::read(&file) {
            Ok(b) => Ok(Some(b)),
            // (Deleted meanwhile.)
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(about(e, &file)),
        }
    }

    /// Up to `len` bytes (at most [`idn_s3::GET_MAX`]) of the object at `key` from
    /// `start`, and the object's whole size; `None` when there is no such object. A
    /// `start` at or past the end gives no bytes.
    pub fn get_range(&self, key: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        let file = self.file(key)?;
        let mut f = match File::open(&file) {
            Ok(f) => f,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(e) => {
                // (A folder there: no such object.)
                return match file_size(&file)? {
                    None => Ok(None),
                    Some(_) => Err(about(e, &file)),
                };
            }
        };
        let m = f.metadata().map_err(|e| about(e, &file))?;
        if !m.is_file() {
            return Ok(None);
        }
        let size = m.len();
        let len = len.min(idn_s3::GET_MAX as u64);
        if len == 0 || start >= size {
            return Ok(Some((Vec::new(), size)));
        }
        let n = len.min(size - start) as usize;
        f.seek(SeekFrom::Start(start))
            .map_err(|e| about(e, &file))?;
        let mut out = Vec::with_capacity(n);
        f.take(n as u64)
            .read_to_end(&mut out)
            .map_err(|e| about(e, &file))?;
        Ok(Some((out, size)))
    }

    /// The size of the object at `key`; `None` when there is none.
    pub fn head(&self, key: &str) -> io::Result<Option<u64>> {
        file_size(&self.file(key)?)
    }

    /// Copies the object at `key` into the file at `path`: `false` when there is no such
    /// object (nothing is written). It is written beside `path` as `NAME.part` and moved
    /// into place when whole, so a reader never sees half of it; a `.part` left by an
    /// earlier try is carried on from where it stopped. `progress` as for
    /// [`FolderStore::put_file`].
    pub fn get_to_file(
        &self,
        key: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        let file = self.file(key)?;
        if file_size(&file)?.is_none() {
            return Ok(false);
        }
        let mut from = match File::open(&file) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(about(e, &file)),
        };
        let size = from.metadata().map_err(|e| about(e, &file))?.len();
        let mut name = path
            .file_name()
            .ok_or_else(|| bad("the file to write has no name"))?
            .to_os_string();
        name.push(".part");
        let part = path.with_file_name(name);
        let mut out = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part)?;
        let mut done = out.metadata()?.len();
        if done > size {
            out.set_len(0)?;
            done = 0;
        }
        out.seek(SeekFrom::Start(done))?;
        from.seek(SeekFrom::Start(done))
            .map_err(|e| about(e, &file))?;
        let mut buf = vec![0u8; CHUNK];
        while done < size {
            let want = ((size - done) as usize).min(CHUNK);
            let n = match from.read(&mut buf[..want]) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(about(e, &file)),
            };
            if n == 0 {
                // (Made shorter meanwhile: what was copied is of another object.)
                drop(out);
                let _ = std::fs::remove_file(&part);
                return Err(io::Error::other(
                    "folder: the object changed while it was copied",
                ));
            }
            out.write_all(&buf[..n])?;
            done += n as u64;
            if !progress(done, size) {
                out.sync_data()?;
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "folder: the copy was stopped",
                ));
            }
        }
        if size == 0 {
            progress(0, 0);
        }
        out.sync_all()?;
        drop(out);
        std::fs::rename(&part, path)?;
        Ok(true)
    }

    /// Deletes the object at `key`; one that isn't there is no error. The folders it
    /// leaves empty are removed, up to the bucket's (kept).
    pub fn delete(&self, key: &str) -> io::Result<()> {
        let file = self.file(key)?;
        if file_size(&file)?.is_none() {
            return Ok(());
        }
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(about(e, &file)),
        }
        let top = self.dir();
        let mut dir = file.parent();
        while let Some(d) = dir {
            if d == top || !d.starts_with(&top) {
                break;
            }
            // (One not empty, or taken by a write meanwhile: left.)
            if std::fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(base: &idn_common::testing::TempDir) -> FolderStore {
        let root = base.join("dest");
        std::fs::create_dir_all(&root).unwrap();
        FolderStore::new(
            &Remote::Folder {
                path: root.display().to_string(),
                mount: None,
                create: false,
            },
            "voice",
        )
        .unwrap()
    }

    /// No `.part` file anywhere under `dir`.
    fn no_part_files(dir: &Path) -> bool {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return true;
        };
        rd.flatten().all(|e| {
            let p = e.path();
            if p.is_dir() {
                no_part_files(&p)
            } else {
                !p.to_string_lossy().ends_with(".part")
            }
        })
    }

    #[test]
    fn objects_lie_as_plain_files_under_the_bucket_and_read_back() {
        let base = idn_common::testing::TempDir::new("rclone-folder-round");
        let s = store(&base);
        assert_eq!(s.get("a/b/c.opus").unwrap(), None);
        assert_eq!(s.head("a/b/c.opus").unwrap(), None);
        s.put("a/b/c.opus", b"OggS-bytes", "audio/ogg").unwrap();
        assert_eq!(
            std::fs::read(base.join("dest/voice/a/b/c.opus")).unwrap(),
            b"OggS-bytes"
        );
        assert_eq!(s.get("a/b/c.opus").unwrap().unwrap(), b"OggS-bytes");
        assert_eq!(s.head("a/b/c.opus").unwrap(), Some(10));
        // A file, in and out, by a copy with its progress.
        let src = base.join("src.bin");
        let bytes: Vec<u8> = (0..(3 * CHUNK + 17)).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &bytes).unwrap();
        let mut calls = Vec::new();
        s.put_file("big/one.bin", &src, "", &mut |d, t| {
            calls.push((d, t));
            true
        })
        .unwrap();
        assert!(calls.len() >= 4, "{calls:?}");
        assert_eq!(
            calls.last().copied(),
            Some((bytes.len() as u64, bytes.len() as u64))
        );
        let back = base.join("back.bin");
        assert!(
            s.get_to_file("big/one.bin", &back, &mut |_, _| true)
                .unwrap()
        );
        assert_eq!(std::fs::read(&back).unwrap(), bytes);
        assert!(
            !s.get_to_file("big/none.bin", &back, &mut |_, _| true)
                .unwrap()
        );
        assert!(no_part_files(&base.join("dest")));
        assert!(!base.join("back.bin.part").exists());
    }

    #[test]
    fn ranges_read_as_a_store_answers_them() {
        let base = idn_common::testing::TempDir::new("rclone-folder-range");
        let s = store(&base);
        let bytes: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
        s.put("r/x", &bytes, "").unwrap();
        let (b, size) = s.get_range("r/x", 100, 50).unwrap().unwrap();
        assert_eq!((b.as_slice(), size), (&bytes[100..150], 1000));
        let (b, size) = s.get_range("r/x", 990, 50).unwrap().unwrap();
        assert_eq!((b.as_slice(), size), (&bytes[990..], 1000));
        assert_eq!(
            s.get_range("r/x", 1000, 10).unwrap(),
            Some((Vec::new(), 1000))
        );
        assert_eq!(
            s.get_range("r/x", 5000, 10).unwrap(),
            Some((Vec::new(), 1000))
        );
        assert_eq!(s.get_range("r/x", 0, 0).unwrap(), Some((Vec::new(), 1000)));
        assert_eq!(s.get_range("r/none", 0, 10).unwrap(), None);
        // (A folder is no object.)
        assert_eq!(s.get_range("r", 0, 10).unwrap(), None);
        assert_eq!(s.get("r").unwrap(), None);
        // A fetch carried on after what an earlier try left.
        let to = base.join("got.bin");
        std::fs::write(base.join("got.bin.part"), &bytes[..400]).unwrap();
        let mut first = None;
        assert!(
            s.get_to_file("r/x", &to, &mut |d, _| {
                first.get_or_insert(d);
                true
            })
            .unwrap()
        );
        assert_eq!(std::fs::read(&to).unwrap(), bytes);
        assert_eq!(first, Some(1000), "only the rest copied");
        // Stopped: the part kept for the next try, nothing at the file's name.
        let to2 = base.join("stopped.bin");
        let e = s.get_to_file("r/x", &to2, &mut |_, _| false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(!to2.exists());
        assert_eq!(std::fs::read(base.join("stopped.bin.part")).unwrap(), bytes);
    }

    #[test]
    fn an_overwrite_is_whole_or_nothing() {
        let base = idn_common::testing::TempDir::new("rclone-folder-atomic");
        let s = store(&base);
        let old = vec![1u8; CHUNK + 5];
        s.put("k/clip", &old, "").unwrap();
        let src = base.join("new.bin");
        let new = vec![2u8; 3 * CHUNK];
        std::fs::write(&src, &new).unwrap();
        // While the new bytes are written, the old object is what a reader gets.
        let reader = s.clone();
        s.put_file("k/clip", &src, "", &mut |_, _| {
            assert_eq!(reader.get("k/clip").unwrap().unwrap(), old);
            true
        })
        .unwrap();
        assert_eq!(s.get("k/clip").unwrap().unwrap(), new);
        // A copy stopped part way: the object as it was, nothing left beside it.
        let mut n = 0;
        let e = s
            .put_file("k/clip", &base.join("new.bin"), "", &mut |_, _| {
                n += 1;
                n < 2
            })
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert_eq!(s.get("k/clip").unwrap().unwrap(), new);
        assert!(no_part_files(&base.join("dest")));
    }

    #[test]
    fn a_delete_takes_the_emptied_folders_up_to_the_bucket() {
        let base = idn_common::testing::TempDir::new("rclone-folder-delete");
        let s = store(&base);
        s.put("site/2026/a/one.opus", b"1", "").unwrap();
        s.put("site/2026/b/two.opus", b"2", "").unwrap();
        s.delete("site/2026/a/one.opus").unwrap();
        assert!(!base.join("dest/voice/site/2026/a").exists());
        assert!(base.join("dest/voice/site/2026/b/two.opus").exists());
        s.delete("site/2026/b/two.opus").unwrap();
        assert!(!base.join("dest/voice/site").exists());
        assert!(base.join("dest/voice").is_dir(), "the bucket kept");
        // One already gone, and a folder named as a key: no error, nothing removed.
        s.delete("site/2026/b/two.opus").unwrap();
        s.put("x/y", b"y", "").unwrap();
        s.delete("x").unwrap();
        assert_eq!(s.get("x/y").unwrap().unwrap(), b"y");
    }

    #[test]
    fn keys_that_cant_name_a_file_are_refused() {
        let base = idn_common::testing::TempDir::new("rclone-folder-keys");
        let s = store(&base);
        for bad in [
            "",
            "/abs",
            "a//b",
            "a/",
            "./a",
            "a/./b",
            "../x",
            "a/../../x",
            "a\\b",
            "a\0b",
            "..",
        ] {
            assert_eq!(
                s.put(bad, b"x", "").unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{bad:?}"
            );
            assert_eq!(
                s.head(bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{bad:?}"
            );
            assert_eq!(
                s.delete(bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{bad:?}"
            );
        }
        assert!(!base.join("x").exists());
        // Its bucket must be one folder's name; only a folder destination is taken.
        let root = base.join("dest").display().to_string();
        for bucket in ["", "..", "a/b", "a\\b"] {
            let r = Remote::Folder {
                path: root.clone(),
                mount: None,
                create: false,
            };
            assert!(FolderStore::new(&r, bucket).is_err(), "{bucket:?}");
        }
        assert!(FolderStore::new(&Remote::Rclone { fs: "nas:".into() }, "b").is_err());
    }

    #[test]
    fn a_key_and_a_longer_key_sharing_its_start_are_two_objects() {
        let base = idn_common::testing::TempDir::new("rclone-folder-prefix");
        let s = store(&base);
        s.put("clip", b"short", "").unwrap();
        s.put("clip.opus", b"longer", "").unwrap();
        s.put("dir/a", b"a", "").unwrap();
        s.put("dir/ab", b"ab", "").unwrap();
        assert_eq!(s.get("clip").unwrap().unwrap(), b"short");
        assert_eq!(s.get("clip.opus").unwrap().unwrap(), b"longer");
        assert_eq!(s.get("dir/a").unwrap().unwrap(), b"a");
        assert_eq!(s.get("dir/ab").unwrap().unwrap(), b"ab");
        s.delete("dir/a").unwrap();
        assert_eq!(s.get("dir/ab").unwrap().unwrap(), b"ab");
        assert_eq!(s.head("clip").unwrap(), Some(5));
    }

    #[test]
    fn a_folder_whose_share_isnt_mounted_or_isnt_there_is_not_used() {
        let base = idn_common::testing::TempDir::new("rclone-folder-mount");
        // (A plain folder is named as the mount: it isn't one.)
        let dest = base.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let s = FolderStore::new(
            &Remote::Folder {
                path: dest.display().to_string(),
                mount: Some(base.path().display().to_string()),
                create: false,
            },
            "voice",
        )
        .unwrap();
        let e = s.put("a/b", b"x", "").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
        assert_eq!(
            s.head("a/b").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert!(s.ready().is_err());
        assert!(!dest.join("voice").exists(), "nothing written");
        // A folder that isn't there: not read as empty, nothing made.
        let gone = FolderStore::new(
            &Remote::Folder {
                path: base.join("gone").display().to_string(),
                mount: None,
                create: false,
            },
            "voice",
        )
        .unwrap();
        assert_eq!(gone.get("a/b").unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(
            gone.put("a/b", b"x", "").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!base.join("gone").exists());
    }

    #[test]
    fn a_folder_set_to_be_made_is_made_by_the_first_write_only() {
        let base = idn_common::testing::TempDir::new("rclone-folder-create");
        let dest = base.join("new/dest");
        let s = FolderStore::new(
            &Remote::Folder {
                path: dest.display().to_string(),
                mount: None,
                create: true,
            },
            "voice",
        )
        .unwrap();
        // Read before anything was written: nothing there, and nothing made.
        s.ready().unwrap();
        assert_eq!(s.get("a/b").unwrap(), None);
        assert_eq!(s.head("a/b").unwrap(), None);
        assert_eq!(s.get_range("a/b", 0, 10).unwrap(), None);
        let to = base.join("got.bin");
        assert!(!s.get_to_file("a/b", &to, &mut |_, _| true).unwrap());
        s.delete("a/b").unwrap();
        assert!(!base.join("new").exists(), "nothing made by a read");
        // The first write makes it.
        s.put("a/b", b"x", "").unwrap();
        assert_eq!(std::fs::read(dest.join("voice/a/b")).unwrap(), b"x");
        assert_eq!(s.get("a/b").unwrap().unwrap(), b"x");
        // Not set: refused, nothing made.
        let plain = FolderStore::new(
            &Remote::Folder {
                path: base.join("plain").display().to_string(),
                mount: None,
                create: false,
            },
            "voice",
        )
        .unwrap();
        assert_eq!(
            plain.put("a/b", b"x", "").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!base.join("plain").exists());
        // Its share not mounted: never made under the mount point.
        let share = base.join("share");
        std::fs::create_dir_all(&share).unwrap();
        let unmounted = FolderStore::new(
            &Remote::Folder {
                path: share.join("idn").display().to_string(),
                mount: Some(share.display().to_string()),
                create: true,
            },
            "voice",
        )
        .unwrap();
        assert_eq!(
            unmounted.put("a/b", b"x", "").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(
            unmounted.get("a/b").unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        assert!(unmounted.ready().is_err());
        assert!(!share.join("idn").exists(), "nothing made under the mount");
    }
}
