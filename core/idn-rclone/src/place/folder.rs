//! A folder as a place ([`FolderPlace`]), by IDN's own code: no rclone program is started
//! for it.
//!
//! What is put there lies as plain files under their paths, readable without IDN. A write
//! goes to a name ending in [`PARTIAL`] beside the file, is flushed to the disk, then takes
//! the file's name ([`super::write_whole`]): a reader sees the old file or the new one,
//! never part of one.
//!
//! Before every call the folder's mount (if it names one) is asked for
//! ([`Remote::mounted`]) and the folder itself must be there, so nothing lands on the disk
//! under a share that dropped and a share that dropped doesn't read as empty. A folder set
//! to be made (its `create`) is made at the first write instead, once its mount was found
//! mounted; until then a read finds nothing in it and makes nothing.

use super::{Entry, PassedOver, Place, PutAs, Trouble, beside, stopped, told, top_kept};
use crate::path::local;
use crate::{Remote, walk};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// What a file's name ends in while it is being written into a folder: never a file of a
/// copy, and removed by the next copy when found left over.
pub const PARTIAL: &str = ".partial";

/// The bytes read and written at a time.
const CHUNK: usize = 256 * 1024;

/// A folder destination ([`Remote::Folder`]), or a folder in it that is a bucket.
#[derive(Debug, Clone)]
pub struct FolderPlace {
    remote: Remote,
    /// The destination's folder: its being there is asked for.
    base: PathBuf,
    /// The place's top: `base`, or the bucket's folder in it (made at the first write).
    root: PathBuf,
    /// `base` is made at the first write when it isn't there.
    create: bool,
}

/// `e` with the path it is about in front; one the system refused is a refusal of the
/// place's ([`Trouble::Refused`]).
fn about(path: &Path, e: io::Error) -> io::Error {
    let text = format!("folder {}: {e}", path.display());
    if e.kind() == io::ErrorKind::PermissionDenied {
        told(Trouble::Refused, text)
    } else {
        super::reworded(e, text)
    }
}

/// Whether `e` says that no file is there (a folder of its path that is a file holds none).
fn not_there(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The file `at` open for reading, and its size; `None` when there is none (or a folder is
/// there, which holds other files, not this one).
fn open(at: &Path) -> io::Result<Option<(File, u64)>> {
    // (Looked at first: some systems don't open a folder at all.)
    match fs::metadata(at) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if not_there(&e) => return Ok(None),
        Err(e) => return Err(about(at, e)),
    }
    let f = match File::open(at) {
        Ok(f) => f,
        // (Removed meanwhile.)
        Err(e) if not_there(&e) => return Ok(None),
        Err(e) => return Err(about(at, e)),
    };
    let size = f.metadata().map_err(|e| about(at, e))?.len();
    Ok(Some((f, size)))
}

/// [`Read::read`], asked again when a signal broke it off.
fn read_some(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match f.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            r => return r,
        }
    }
}

impl FolderPlace {
    /// The folder `remote` names (a [`Remote::Folder`]; another kind is refused). Its
    /// settings are checked; nothing is reached.
    pub fn new(remote: &Remote) -> io::Result<FolderPlace> {
        let Remote::Folder { path, create, .. } = remote else {
            return Err(idn_common::err::invalid_input(format!(
                "a folder destination, not {} (reached through rclone)",
                remote.kind()
            )));
        };
        remote.check()?;
        Ok(FolderPlace {
            remote: remote.clone(),
            base: PathBuf::from(path),
            root: PathBuf::from(path),
            create: *create,
        })
    }

    /// The folder `bucket` in the folder `remote` names, as a bucket: its files' paths are
    /// their keys. It is made at the first write.
    pub fn bucket(remote: &Remote, bucket: &str) -> io::Result<FolderPlace> {
        let mut p = FolderPlace::new(remote)?;
        if bucket.contains('/') {
            return Err(idn_common::err::invalid_input(
                "bucket: one folder's name (no /, \\, . or .. and not empty)",
            ));
        }
        p.root = local(&p.base, bucket).map_err(|_| {
            idn_common::err::invalid_input(
                "bucket: one folder's name (no /, \\, . or .. and not empty)",
            )
        })?;
        Ok(p)
    }

    /// The destination it was made from.
    pub fn remote(&self) -> &Remote {
        &self.remote
    }

    /// Whether it can be used now: the folder's mount (if it names one) mounted, and the
    /// folder there (unless it is made at the first write). Nothing is made.
    pub fn ready(&self) -> io::Result<()> {
        self.remote.mounted()?;
        match fs::metadata(&self.base) {
            Ok(m) if m.is_dir() => Ok(()),
            Ok(_) => Err(told(
                Trouble::BadPath,
                format!("folder {}: a file, not a folder", self.base.display()),
            )),
            // (Made only when the destination says so: a folder that is gone may be a
            // drive that was taken out, and what is under it then isn't the destination.)
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.create => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(told(
                Trouble::NotThere,
                format!(
                    "folder {} isn't there (a share or a disk not attached?): nothing is written \
                     or read until it is",
                    self.base.display()
                ),
            )),
            Err(e) => Err(about(&self.base, e)),
        }
    }

    /// The file at `path`, once the place is [`FolderPlace::ready`].
    fn at(&self, path: &str) -> io::Result<PathBuf> {
        let at = local(&self.root, path)?;
        self.ready()?;
        Ok(at)
    }

    /// [`FolderPlace::at`] for a folder: "" is the top.
    fn dir(&self, path: &str) -> io::Result<PathBuf> {
        match path.trim_matches('/') {
            "" => self.ready().map(|()| self.root.clone()),
            p => self.at(p),
        }
    }

    /// The folders above `at` that are empty now removed, up to the top (kept).
    fn tidy_above(&self, at: &Path) {
        let mut dir = at.parent();
        while let Some(d) = dir {
            // (One not empty, or taken by a write meanwhile: left.)
            if d == self.root || !d.starts_with(&self.root) || fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
    }

    /// The file at `path` written whole from what `fill` writes into a new file.
    fn write(
        &self,
        path: &str,
        modified: Option<u64>,
        fill: &mut dyn FnMut(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        let to = self.at(path)?;
        let temp = super::temp_for(&to, PARTIAL);
        super::write_whole(&to, &temp, modified, true, &mut |temp| {
            fill(&mut OpenOptions::new().write(true).create_new(true).open(temp)?)
        })
        .map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted {
                e
            } else {
                about(&to, e)
            }
        })
    }

    /// `body` put at `path`, whole or not at all: for what is in memory already.
    pub fn put_bytes(&self, path: &str, body: &[u8]) -> io::Result<()> {
        self.write(path, None, &mut |out| out.write_all(body))
    }

    /// The file at `path`, whole (up to [`idn_s3::GET_MAX`]; a larger one is read in ranges);
    /// `None` when there is none.
    pub fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        let most = idn_s3::GET_MAX as u64;
        match self.read_range(path, 0, most)? {
            Some((_, size)) if size > most => Err(idn_common::err::invalid_data(format!(
                "folder: {path} is larger than one read gives ({} MiB): read it in ranges",
                most >> 20
            ))),
            got => Ok(got.map(|(b, _)| b)),
        }
    }
}

impl Place for FolderPlace {
    fn reach(&self, _folder: &str) -> io::Result<()> {
        self.ready()?;
        if self.create {
            fs::create_dir_all(&self.base).map_err(|e| about(&self.base, e))?;
        }
        Ok(())
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let top = self.dir(dir)?;
        if fs::metadata(&top).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            return Ok(());
        }
        let mut odd = PassedOver::default();
        // (What `each` ended the walk with is given back as it is.)
        let mut ended = false;
        let walked = walk::walk(&top, &|_| true, &mut |f| match f {
            walk::Found::File(e) => each(e).inspect_err(|_| ended = true),
            walk::Found::Odd(p) => {
                odd.note(&p);
                Ok(())
            }
        });
        odd.say(&top.display().to_string());
        walked.map_err(|e| {
            if !ended && e.kind() == io::ErrorKind::PermissionDenied {
                told(Trouble::Refused, format!("folder {e}"))
            } else {
                e
            }
        })
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let at = self.dir(dir)?;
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
                && crate::path::is_safe(&name)
            {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        let at = self.at(path)?;
        match fs::metadata(&at) {
            Ok(m) => Ok(m.is_file().then_some(m.len())),
            Err(e) if not_there(&e) => Ok(None),
            Err(e) => Err(about(&at, e)),
        }
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let mut src = File::open(from)?;
        let size = src.metadata()?.len();
        let mut buf = vec![0u8; CHUNK];
        self.write(path, with.modified, &mut |out| {
            let mut done = 0u64;
            loop {
                let n = read_some(&mut src, &mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
                done += n as u64;
                if !moved(done, size.max(done)) {
                    return Err(stopped());
                }
            }
            if done == 0 {
                moved(0, 0);
            }
            Ok(())
        })
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (a, b) = (self.at(from)?, self.at(to)?);
        // (Nothing to move: no folder made for it.)
        fs::symlink_metadata(&a).map_err(|e| about(&a, e))?;
        if let Some(dir) = b.parent() {
            fs::create_dir_all(dir).map_err(|e| about(dir, e))?;
        }
        fs::rename(&a, &b).map_err(|e| about(&a, e))?;
        self.tidy_above(&a);
        Ok(())
    }

    /// (The folders it leaves empty go with it, up to the top.)
    fn remove(&self, path: &str) -> io::Result<()> {
        if self.size(path)?.is_none() {
            return Ok(());
        }
        let at = self.at(path)?;
        match fs::remove_file(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(about(&at, e)),
        }
        self.tidy_above(&at);
        Ok(())
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        if dir.trim_matches('/').is_empty() {
            return Err(top_kept());
        }
        let at = self.dir(dir)?;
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
        let at = self.at(path)?;
        let Some((mut f, _)) = open(&at)? else {
            return Ok(None);
        };
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            let n = read_some(&mut f, &mut buf).map_err(|e| about(&at, e))?;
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

    fn read_range(&self, path: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        let at = self.at(path)?;
        let Some((mut f, size)) = open(&at)? else {
            return Ok(None);
        };
        let len = len.min(idn_s3::GET_MAX as u64);
        if len == 0 || start >= size {
            return Ok(Some((Vec::new(), size)));
        }
        let n = len.min(size - start);
        let mut out = Vec::with_capacity(n as usize);
        f.seek(SeekFrom::Start(start))
            .and_then(|_| f.take(n).read_to_end(&mut out))
            .map_err(|e| about(&at, e))?;
        Ok(Some((out, size)))
    }

    /// (A `.part` an earlier try left is carried on from where it stopped.)
    fn fetch(
        &self,
        path: &str,
        to: &Path,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        let at = self.at(path)?;
        let Some((mut from, size)) = open(&at)? else {
            return Ok(false);
        };
        let part = beside(to, ".part")?;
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
            .map_err(|e| about(&at, e))?;
        let mut buf = vec![0u8; CHUNK];
        while done < size {
            let want = ((size - done) as usize).min(CHUNK);
            let n = read_some(&mut from, &mut buf[..want]).map_err(|e| about(&at, e))?;
            if n == 0 {
                // (Made shorter meanwhile: what was copied is of another file.)
                drop(out);
                let _ = fs::remove_file(&part);
                return Err(io::Error::other(
                    "folder: the file changed while it was copied",
                ));
            }
            out.write_all(&buf[..n])?;
            done += n as u64;
            if !moved(done, size) {
                // (Kept, to carry on from.)
                out.sync_data()?;
                return Err(stopped());
            }
        }
        if size == 0 {
            moved(0, 0);
        }
        out.sync_all()?;
        drop(out);
        fs::rename(&part, to)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::trouble;
    use super::*;
    use idn_common::testing::TempDir;

    fn remote(path: &Path, mount: Option<&Path>, create: bool) -> Remote {
        Remote::Folder {
            path: path.display().to_string(),
            mount: mount.map(|m| m.display().to_string()),
            create,
        }
    }

    /// The bucket `voice` in the folder `dest` of `base`.
    fn bucket(base: &TempDir) -> FolderPlace {
        let root = base.join("dest");
        fs::create_dir_all(&root).unwrap();
        FolderPlace::bucket(&remote(&root, None, false), "voice").unwrap()
    }

    fn put(p: &FolderPlace, path: &str, from: &Path) -> io::Result<()> {
        p.put(path, from, PutAs::default(), &mut |_, _| true)
    }

    fn files(p: &dyn Place, dir: &str) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        p.files(dir, &mut |e| {
            out.push(e.path);
            Ok(())
        })?;
        out.sort();
        Ok(out)
    }

    #[test]
    fn files_lie_plain_under_the_bucket_and_read_back() {
        let base = TempDir::new("place-folder-round");
        let s = bucket(&base);
        assert_eq!(s.get("a/b/c.opus").unwrap(), None);
        assert_eq!(s.size("a/b/c.opus").unwrap(), None);
        s.put_bytes("a/b/c.opus", b"OggS-bytes").unwrap();
        assert_eq!(
            fs::read(base.join("dest/voice/a/b/c.opus")).unwrap(),
            b"OggS-bytes"
        );
        assert_eq!(s.get("a/b/c.opus").unwrap().unwrap(), b"OggS-bytes");
        assert_eq!(s.size("a/b/c.opus").unwrap(), Some(10));
        // A file, in and out, by a copy with its progress; its time kept when it is given.
        let src = base.join("src.bin");
        let bytes: Vec<u8> = (0..(3 * CHUNK + 17)).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &bytes).unwrap();
        let mut calls = Vec::new();
        let with = PutAs {
            modified: Some(2_000),
            ..Default::default()
        };
        s.put("big/one.bin", &src, with, &mut |d, t| {
            calls.push((d, t));
            true
        })
        .unwrap();
        let whole = bytes.len() as u64;
        assert!(calls.len() >= 4, "{calls:?}");
        assert_eq!(calls.last().copied(), Some((whole, whole)));
        let mut listed = Vec::new();
        s.files("big", &mut |e| {
            listed.push(e);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            listed,
            [Entry {
                path: "one.bin".into(),
                size: whole,
                modified: 2_000
            }]
        );
        let back = base.join("back.bin");
        assert!(s.fetch("big/one.bin", &back, &mut |_, _| true).unwrap());
        assert_eq!(fs::read(&back).unwrap(), bytes);
        assert!(!s.fetch("big/none.bin", &back, &mut |_, _| true).unwrap());
        assert!(!base.join("back.bin.part").exists());
        let mut n = 0;
        assert_eq!(
            s.read("big/one.bin", &mut |b| {
                n += b.len();
                Ok(())
            })
            .unwrap(),
            Some(whole)
        );
        assert_eq!(n as u64, whole);
        // Nothing but them: no name of a file on its way.
        assert_eq!(files(&s, "").unwrap(), ["a/b/c.opus", "big/one.bin"]);
        assert_eq!(s.folders("").unwrap(), ["a", "big"]);
        assert!(s.folders("none").unwrap().is_empty() && files(&s, "none").unwrap().is_empty());
        // An empty one, told of once.
        fs::write(&src, b"").unwrap();
        let mut told = 0;
        s.put("empty", &src, PutAs::default(), &mut |_, _| {
            told += 1;
            true
        })
        .unwrap();
        assert_eq!((s.size("empty").unwrap(), told), (Some(0), 1));
    }

    #[test]
    fn ranges_read_as_a_store_answers_them() {
        let base = TempDir::new("place-folder-range");
        let s = bucket(&base);
        let bytes: Vec<u8> = (0..1000u32).map(|i| (i % 256) as u8).collect();
        s.put_bytes("r/x", &bytes).unwrap();
        let range = |start, len| s.read_range("r/x", start, len).unwrap();
        assert_eq!(range(100, 50), Some((bytes[100..150].to_vec(), 1000)));
        assert_eq!(range(990, 50), Some((bytes[990..].to_vec(), 1000)));
        assert_eq!(range(1000, 10), Some((Vec::new(), 1000)));
        assert_eq!(range(5000, 10), Some((Vec::new(), 1000)));
        assert_eq!(range(0, 0), Some((Vec::new(), 1000)));
        assert_eq!(s.read_range("r/none", 0, 10).unwrap(), None);
        // (A folder is no file.)
        assert_eq!(s.read_range("r", 0, 10).unwrap(), None);
        assert_eq!(s.get("r").unwrap(), None);
        assert_eq!(s.size("r").unwrap(), None);
        // (Nor is anything under a file.)
        assert_eq!(s.get("r/x/y").unwrap(), None);
        // A fetch carried on after what an earlier try left.
        let to = base.join("got.bin");
        fs::write(base.join("got.bin.part"), &bytes[..400]).unwrap();
        let mut first = None;
        assert!(
            s.fetch("r/x", &to, &mut |d, _| {
                first.get_or_insert(d);
                true
            })
            .unwrap()
        );
        assert_eq!(fs::read(&to).unwrap(), bytes);
        assert_eq!(first, Some(1000), "only the rest copied");
        // Stopped: the part kept for the next try, nothing at the file's name.
        let to2 = base.join("stopped.bin");
        let e = s.fetch("r/x", &to2, &mut |_, _| false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(!to2.exists());
        assert_eq!(fs::read(base.join("stopped.bin.part")).unwrap(), bytes);
    }

    #[test]
    fn an_overwrite_is_whole_or_nothing() {
        let base = TempDir::new("place-folder-atomic");
        let s = bucket(&base);
        let old = vec![1u8; CHUNK + 5];
        s.put_bytes("k/clip", &old).unwrap();
        let src = base.join("new.bin");
        let new = vec![2u8; 3 * CHUNK];
        fs::write(&src, &new).unwrap();
        // While the new bytes are written, the old file is what a reader gets, and what is
        // written has a name of its own.
        let reader = s.clone();
        s.put("k/clip", &src, PutAs::default(), &mut |_, _| {
            assert_eq!(reader.get("k/clip").unwrap().unwrap(), old);
            let there = files(&reader, "k").unwrap();
            assert!(there.len() == 2 && there[1].ends_with(PARTIAL), "{there:?}");
            true
        })
        .unwrap();
        assert_eq!(s.get("k/clip").unwrap().unwrap(), new);
        // A copy stopped part way: the file as it was, nothing left beside it.
        let mut n = 0;
        let e = s
            .put("k/clip", &src, PutAs::default(), &mut |_, _| {
                n += 1;
                n < 2
            })
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert_eq!(s.get("k/clip").unwrap().unwrap(), new);
        assert_eq!(files(&s, "").unwrap(), ["k/clip"]);
    }

    #[test]
    fn moves_and_removals_take_the_emptied_folders_up_to_the_top() {
        let base = TempDir::new("place-folder-remove");
        let s = bucket(&base);
        s.put_bytes("site/2026/a/one.opus", b"1").unwrap();
        s.put_bytes("site/2026/b/two.opus", b"2").unwrap();
        s.remove("site/2026/a/one.opus").unwrap();
        assert!(!base.join("dest/voice/site/2026/a").exists());
        assert!(base.join("dest/voice/site/2026/b/two.opus").exists());
        s.rename("site/2026/b/two.opus", "kept/two.opus").unwrap();
        assert!(!base.join("dest/voice/site").exists());
        assert_eq!(files(&s, "").unwrap(), ["kept/two.opus"]);
        // Over one there; one that isn't there can't be moved, and nothing is made for it.
        s.put_bytes("other", b"3").unwrap();
        s.rename("other", "kept/two.opus").unwrap();
        assert_eq!(s.get("kept/two.opus").unwrap().unwrap(), b"3");
        let e = s.rename("none", "new/place").unwrap_err();
        assert_eq!(trouble(&e), Trouble::NotThere);
        assert!(!base.join("dest/voice/new").exists());
        s.remove("kept/two.opus").unwrap();
        assert!(base.join("dest/voice").is_dir(), "the bucket kept");
        // One already gone, and a folder named as a file: no error, nothing removed.
        s.remove("kept/two.opus").unwrap();
        s.put_bytes("x/y", b"y").unwrap();
        s.remove("x").unwrap();
        assert_eq!(s.get("x/y").unwrap().unwrap(), b"y");
        // A folder whole; never the top.
        s.remove_all("x").unwrap();
        s.remove_all("x").unwrap();
        assert!(files(&s, "").unwrap().is_empty());
        for top in ["", "/"] {
            assert_eq!(trouble(&s.remove_all(top).unwrap_err()), Trouble::BadPath);
        }
    }

    #[test]
    fn paths_that_leave_the_folder_are_refused() {
        let base = TempDir::new("place-folder-paths");
        let s = bucket(&base);
        s.put_bytes("a", b"a").unwrap();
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
            let refused = |e: io::Error| trouble(&e) == Trouble::BadPath;
            assert!(refused(s.put_bytes(bad, b"x").unwrap_err()), "{bad:?}");
            assert!(refused(s.size(bad).unwrap_err()), "{bad:?}");
            assert!(refused(s.remove(bad).unwrap_err()), "{bad:?}");
            assert!(refused(s.rename("a", bad).unwrap_err()), "{bad:?}");
        }
        assert!(files(&s, "a/../..").is_err() && s.folders("../dest").is_err());
        assert!(!base.join("x").exists());
        // Its bucket must be one folder's name; only a folder destination is taken.
        let r = remote(&base.join("dest"), None, false);
        for name in ["", "..", "a/b", "a\\b"] {
            assert!(FolderPlace::bucket(&r, name).is_err(), "{name:?}");
        }
        assert!(FolderPlace::new(&Remote::Rclone { fs: "nas:".into() }).is_err());
    }

    #[test]
    fn a_file_and_a_longer_name_sharing_its_start_are_two() {
        let base = TempDir::new("place-folder-prefix");
        let s = bucket(&base);
        s.put_bytes("clip", b"short").unwrap();
        s.put_bytes("clip.opus", b"longer").unwrap();
        s.put_bytes("dir/a", b"a").unwrap();
        s.put_bytes("dir/ab", b"ab").unwrap();
        assert_eq!(s.get("clip").unwrap().unwrap(), b"short");
        assert_eq!(s.get("dir/a").unwrap().unwrap(), b"a");
        s.remove("dir/a").unwrap();
        assert_eq!(s.get("dir/ab").unwrap().unwrap(), b"ab");
        assert_eq!(s.size("clip").unwrap(), Some(5));
    }

    #[test]
    fn a_folder_whose_share_isnt_mounted_or_isnt_there_is_not_used() {
        let base = TempDir::new("place-folder-mount");
        // (A plain folder is named as the mount: it isn't one.)
        let dest = base.join("dest");
        fs::create_dir_all(&dest).unwrap();
        let s = FolderPlace::new(&remote(&dest, Some(base.path()), false)).unwrap();
        for e in [
            s.put_bytes("a/b", b"x").unwrap_err(),
            s.size("a/b").unwrap_err(),
            s.reach("").unwrap_err(),
            files(&s, "").unwrap_err(),
        ] {
            assert_eq!(trouble(&e), Trouble::NotMounted, "{e}");
            assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
        }
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0, "nothing written");
        // A folder that isn't there: not read as empty, nothing made.
        let gone = FolderPlace::new(&remote(&base.join("gone"), None, false)).unwrap();
        for e in [
            gone.get("a/b").unwrap_err(),
            gone.put_bytes("a/b", b"x").unwrap_err(),
            gone.reach("").unwrap_err(),
            files(&gone, "").unwrap_err(),
        ] {
            assert_eq!(trouble(&e), Trouble::NotThere, "{e}");
        }
        assert!(!base.join("gone").exists());
        // A file at its place.
        fs::write(base.join("file"), b"x").unwrap();
        let file = FolderPlace::new(&remote(&base.join("file"), None, false)).unwrap();
        assert_eq!(trouble(&file.ready().unwrap_err()), Trouble::BadPath);
    }

    #[test]
    fn a_folder_set_to_be_made_is_made_by_a_write_only() {
        let base = TempDir::new("place-folder-create");
        let dest = base.join("new/dest");
        let s = FolderPlace::bucket(&remote(&dest, None, true), "voice").unwrap();
        // Read before anything was written: nothing there, and nothing made.
        s.ready().unwrap();
        assert_eq!(s.get("a/b").unwrap(), None);
        assert!(files(&s, "").unwrap().is_empty() && s.folders("").unwrap().is_empty());
        let to = base.join("got.bin");
        assert!(!s.fetch("a/b", &to, &mut |_, _| true).unwrap());
        s.remove("a/b").unwrap();
        s.remove_all("a").unwrap();
        assert!(s.rename("a/b", "a/c").is_err());
        assert!(!base.join("new").exists(), "nothing made by a read");
        // The first write makes it; so does looking whether it can be written to.
        s.put_bytes("a/b", b"x").unwrap();
        assert_eq!(fs::read(dest.join("voice/a/b")).unwrap(), b"x");
        fs::remove_dir_all(base.join("new")).unwrap();
        s.reach("").unwrap();
        assert!(dest.is_dir());
        // Its share not mounted: never made under the mount point.
        let share = base.join("share");
        fs::create_dir_all(&share).unwrap();
        let unmounted = FolderPlace::new(&remote(&share.join("idn"), Some(&share), true)).unwrap();
        assert!(unmounted.reach("").is_err());
        assert!(put(&unmounted, "a", &dest).is_err());
        assert!(unmounted.put_bytes("a", b"x").is_err() && unmounted.get("a").is_err());
        assert!(!share.join("idn").exists(), "nothing made under the mount");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_listing_passes_over_odd_names() {
        use std::os::unix::ffi::OsStrExt as _;
        let base = TempDir::new("place-folder-odd");
        let s = bucket(&base);
        s.put_bytes("songs/a.wav", b"a").unwrap();
        let songs = base.join("dest/voice/songs");
        fs::write(songs.join(std::ffi::OsStr::from_bytes(b"caf\xe9.wav")), "x").unwrap();
        fs::write(songs.join("a\\b.wav"), "x").unwrap();
        fs::create_dir_all(songs.join("c\\d")).unwrap();
        assert_eq!(files(&s, "").unwrap(), ["songs/a.wav"]);
        assert!(s.folders("songs").unwrap().is_empty());
    }
}
