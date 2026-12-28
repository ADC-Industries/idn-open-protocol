//! Reading archived items: ranges of their objects with a small cache read ahead, as a play
//! link reads them ([`ArchivedSource`]), and whole copies fetched to be served over the file
//! channel.

use super::{ARCHIVE_DIR, ARCHIVED, BUCKET_UNREACHABLE, Bucket, said};
use crate::META_DIR;
use crate::index;
use crate::server::LibraryServer;
use idn_common::sync::LockOk as _;
use idn_web::Response;
use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

/// Ranges of archived items read, the oldest first: (key, range number) → the bytes.
type Ranges = VecDeque<((String, u64), Arc<Vec<u8>>)>;

/// A copy fetched to be served over the file channel, as it was when it was last found to be
/// its item's.
pub(super) struct StagedChecked {
    size: u64,
    modified: std::time::SystemTime,
    /// The item's SHA-256 it was checked against, when known.
    sha256: Option<String>,
}

/// The size and the time of the file at `p`.
fn stat(p: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// The bucket and the ranges of archived items read lately.
pub struct Reader {
    pub(super) bucket: RwLock<Option<Arc<dyn Bucket>>>,
    /// Ranges read, the oldest first.
    cache: Mutex<Ranges>,
    /// Ranges being read ahead.
    ahead: Mutex<BTreeSet<(String, u64)>>,
    /// How many ranges are kept.
    pub(super) keep: std::sync::atomic::AtomicUsize,
}

/// A range's size: what one answer of a link carries at most.
const RANGE: u64 = crate::proxy::CHUNK;

impl Reader {
    pub(super) fn new() -> Reader {
        Reader {
            bucket: RwLock::new(None),
            cache: Mutex::new(VecDeque::new()),
            ahead: Mutex::new(BTreeSet::new()),
            keep: std::sync::atomic::AtomicUsize::new(4),
        }
    }

    pub(crate) fn bucket(&self) -> Option<Arc<dyn Bucket>> {
        self.bucket
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn cached(&self, key: &str, n: u64) -> Option<Arc<Vec<u8>>> {
        let mut c = self.cache.lock_ok();
        let i = c.iter().position(|((k, m), _)| k == key && *m == n)?;
        // (The newest last.)
        let hit = c.remove(i)?;
        let bytes = hit.1.clone();
        c.push_back(hit);
        Some(bytes)
    }

    fn keep_range(&self, key: &str, n: u64, bytes: Arc<Vec<u8>>) {
        let mut c = self.cache.lock_ok();
        c.retain(|((k, m), _)| !(k == key && *m == n));
        c.push_back(((key.to_owned(), n), bytes));
        let keep = self.keep.load(Ordering::Relaxed).max(1);
        while c.len() > keep {
            c.pop_front();
        }
    }

    /// Range `n` of the object at `key` (of `size` bytes), from the cache or the bucket.
    fn range(&self, key: &str, size: u64, n: u64) -> io::Result<Arc<Vec<u8>>> {
        if let Some(b) = self.cached(key, n) {
            return Ok(b);
        }
        let bucket = self
            .bucket()
            .ok_or_else(|| io::Error::other("the library has no bucket set"))?;
        let got = bucket
            .read_range(key, n * RANGE, RANGE)
            .map_err(|e| io::Error::new(e.kind(), said(&e)))?;
        let Some((bytes, total)) = got else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the archived copy isn't in the bucket",
            ));
        };
        if total != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the archived copy in the bucket isn't the item's (another size)",
            ));
        }
        let bytes = Arc::new(bytes);
        self.keep_range(key, n, bytes.clone());
        Ok(bytes)
    }

    /// Up to `len` bytes of the object at `key` (of `size` bytes) from `start`: the rest of
    /// the range `start` is in at most (a reader asks again for more). The next range is
    /// read ahead meanwhile.
    pub(crate) fn read(
        self: &Arc<Self>,
        key: &str,
        size: u64,
        start: u64,
        len: u64,
    ) -> io::Result<Vec<u8>> {
        let n = start / RANGE;
        let bytes = self.range(key, size, n)?;
        let from = usize::try_from(start - n * RANGE).unwrap_or(usize::MAX);
        let to = from.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
        let out = bytes
            .get(from..to.min(bytes.len()))
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        // The next range, on a thread of its own (one at a time for each).
        let next = n + 1;
        if next * RANGE < size
            && self.cached(key, next).is_none()
            && self.ahead.lock_ok().insert((key.to_owned(), next))
        {
            let me = self.clone();
            let key = key.to_owned();
            let spawned = std::thread::Builder::new()
                .name("idn-library-ahead".into())
                .spawn({
                    let key = key.clone();
                    let me = me.clone();
                    move || {
                        let _ = me.range(&key, size, next);
                        me.ahead.lock_ok().remove(&(key, next));
                    }
                });
            if spawned.is_err() {
                me.ahead.lock_ok().remove(&(key, next));
            }
        }
        Ok(out)
    }

    pub(super) fn forget(&self, key: &str) {
        self.cache.lock_ok().retain(|((k, _), _)| k != key);
    }
}

/// An archived item as a play link reads it: from the bucket, through the library.
#[derive(Clone)]
pub struct ArchivedSource {
    reader: Arc<Reader>,
    key: String,
    size: u64,
    /// Its path in the library (its name, its kind).
    path: String,
}

impl fmt::Debug for ArchivedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchivedSource")
            .field("key", &self.key)
            .field("size", &self.size)
            .finish()
    }
}

impl ArchivedSource {
    /// Its size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Its path in the library.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Up to `len` bytes from `start` (fewer at a range's end: ask again for the rest).
    pub fn read(&self, start: u64, len: u64) -> io::Result<Vec<u8>> {
        self.reader.read(&self.key, self.size, start, len)
    }

    /// The answer to a link's `GET` or `HEAD` (`range`: its `Range` header), as
    /// [`crate::proxy::file_answer`] answers a file's, at most `chunk` bytes: `503` with
    /// [`BUCKET_UNREACHABLE`] while the bucket doesn't answer, `404` when the object is
    /// missing.
    pub fn answer(&self, method: &str, range: Option<&str>, chunk: u64) -> Response {
        let ctype = crate::links::content_type(Path::new(&self.path));
        let src = self.clone();
        let r = crate::proxy::range_answer(
            method,
            range,
            self.size,
            ctype,
            chunk.min(RANGE),
            move |start, len| src.read(start, len),
        );
        match r {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Response::json_err("404 Not Found", &e.to_string())
            }
            Err(e) => Response::json_err("503 Service Unavailable", &e.to_string()),
        }
    }
}

/// One such fetch: how it ended, once it has. Whoever asks for the same file meanwhile
/// waits for it.
pub(super) type Staging = Arc<OnceLock<Result<(), String>>>;

impl LibraryServer {
    /// Archived item `id` as a play link reads it ([`ArchivedSource::answer`]): refused
    /// when it isn't archived, or no bucket is set. (A recording's tracks:
    /// [`archived_track`](Self::archived_track).)
    pub fn archived_source(&self, id: &str) -> Result<ArchivedSource, String> {
        let (key, size, path) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or("no such item")?;
            let a = e.archived.as_ref().ok_or("not archived")?;
            if !a.files.is_empty() {
                return Err("a recording: its tracks are read one at a time".into());
            }
            (a.key.clone(), e.size, e.path.clone())
        };
        self.source(key, size, path)
    }

    /// File `file` (its path in the recording) of archived recording `id`, when it is one
    /// of those in the bucket, as a play link reads it: refused when it isn't (a file
    /// still in the recording's folder is read there), or no bucket is set.
    pub fn archived_track(&self, id: &str, file: &str) -> Result<ArchivedSource, String> {
        let (key, size, path) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or("no such item")?;
            let a = e.archived.as_ref().ok_or("not archived")?;
            let f = a
                .files
                .iter()
                .find(|f| f.file == file)
                .ok_or_else(|| format!("no file {file:?} of the recording in the bucket"))?;
            (format!("{}/{}", a.key, f.file), f.size, f.file.clone())
        };
        self.source(key, size, path)
    }

    fn source(&self, key: String, size: u64, path: String) -> Result<ArchivedSource, String> {
        if self.archive.reader.bucket().is_none() {
            return Err(format!(
                "{BUCKET_UNREACHABLE}: the library has no bucket set"
            ));
        }
        Ok(ArchivedSource {
            reader: self.archive.reader.clone(),
            key,
            size,
            path,
        })
    }

    /// Whether archived recording `id` has file `file` (its path in it) in the bucket.
    pub(crate) fn archived_file(&self, id: &str, file: &str) -> bool {
        self.index
            .lock_ok()
            .get(id)
            .and_then(|e| e.archived.as_ref())
            .is_some_and(|a| a.files.iter().any(|f| f.file == file))
    }

    /// Archived item `id` (with `file`: that file of an archived recording) fetched into
    /// the archive's folder to be served over the file channel (a fetch, resumed from
    /// where it stopped): its file there. Blocks while it comes (a fetch from the bucket
    /// starts slower); asked for by several at once, it is fetched once, and all are
    /// answered with how that went. Refused when it isn't archived or the bucket doesn't give it
    /// ([`BUCKET_UNREACHABLE`] while it doesn't answer).
    pub(crate) fn staged(&self, id: &str, file: Option<&str>) -> Result<PathBuf, String> {
        let (key, size, sha, name, real_id) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or("no such item")?;
            let a = e.archived.as_ref().ok_or("not archived")?;
            match file {
                Some(file) => {
                    let f = a.files.iter().find(|f| f.file == file).ok_or_else(|| {
                        format!("no file {file:?} of the recording in the bucket")
                    })?;
                    (
                        format!("{}/{}", a.key, f.file),
                        f.size,
                        Some(f.sha256.clone()),
                        f.file.clone(),
                        e.id.clone(),
                    )
                }
                None => {
                    let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
                    (a.key.clone(), e.size, e.sha256.clone(), name, e.id.clone())
                }
            }
        };
        let to = self
            .dir
            .join(META_DIR)
            .join(ARCHIVE_DIR)
            .join("stage")
            .join(&real_id)
            .join(&name);
        // (Its disk away: not put into the empty folder.)
        self.may_change()?;
        let turn = self
            .archive
            .staging
            .lock_ok()
            .entry(to.clone())
            .or_default()
            .clone();
        let done = turn
            .get_or_init(|| self.stage(&key, &to, size, sha.as_deref(), &real_id))
            .clone();
        {
            // (Over: the next to ask looks at the file again.)
            let mut staging = self.archive.staging.lock_ok();
            if staging.get(&to).is_some_and(|t| Arc::ptr_eq(t, &turn)) {
                staging.remove(&to);
            }
        }
        done?;
        // (Its last use: kept for the archive's `stage_keep` after it.)
        if let Ok(f) = std::fs::File::options().write(true).open(&to) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
        if let Some((size, modified)) = stat(&to) {
            let is = StagedChecked {
                size,
                modified,
                sha256: sha,
            };
            self.archive.staged_checked.lock_ok().insert(to.clone(), is);
        }
        Ok(to)
    }

    /// The object at `key` (of `size` bytes, its SHA-256 `sha` when known; item
    /// `real_id`'s) in the file `to`: fetched and checked, unless it is there already. One there
    /// is checked as one fetched is, but once for as long as it isn't touched: a program that
    /// ended before the check left it as it came.
    fn stage(
        &self,
        key: &str,
        to: &Path,
        size: u64,
        sha: Option<&str>,
        real_id: &str,
    ) -> Result<(), String> {
        // (Checked whole once, as it came: what the channel serves is the item.)
        let is_the_items = || {
            std::fs::metadata(to).is_ok_and(|m| m.len() == size)
                && sha.is_none_or(|s| {
                    index::sha256_of_until(to, 0, &self.work.stop)
                        .is_ok_and(|h| h.eq_ignore_ascii_case(s))
                })
        };
        let checked = stat(to).is_some_and(|(n, modified)| {
            let known = self.archive.staged_checked.lock_ok();
            n == size
                && known.get(to).is_some_and(|c| {
                    (c.size, c.modified, c.sha256.as_deref()) == (n, modified, sha)
                })
        });
        let fresh = checked || is_the_items();
        // (Closing: not looked at to its end, and left for the next time.)
        self.go_on()?;
        if !fresh {
            if to.exists() {
                idn_open_protocol::log::log(&format!(
                    "library: {real_id}: the copy of it kept here isn't the item's (size or \
                     SHA-256): fetched again"
                ));
                let _ = std::fs::remove_file(to);
            }
            let bucket =
                self.archive.reader.bucket().ok_or_else(|| {
                    format!("{BUCKET_UNREACHABLE}: the library has no bucket set")
                })?;
            let got = std::fs::create_dir_all(to.parent().unwrap_or(&self.dir))
                .and_then(|()| bucket.fetch(key, to, &mut |_, _| self.go_on().is_ok()));
            // (Given up as the library closes: a part of it is carried on another time, but
            // one not checked is not left as if it were.)
            let closing = || {
                self.go_on().inspect_err(|_| {
                    let _ = std::fs::remove_file(to);
                })
            };
            closing()?;
            match got {
                Ok(true) => {}
                Ok(false) => {
                    idn_open_protocol::log::log(&format!(
                        "library: {real_id}: its archived copy isn't in the bucket"
                    ));
                    return Err(format!(
                        "{ARCHIVED}: its archived copy isn't in the library's bucket"
                    ));
                }
                Err(e) => {
                    let why = said(&e);
                    idn_open_protocol::log::log(&format!(
                        "library: {real_id}: fetching its archived copy: {why}"
                    ));
                    return Err(why);
                }
            }
            let ok = is_the_items();
            closing()?;
            if !ok {
                let _ = std::fs::remove_file(to);
                idn_open_protocol::log::log(&format!(
                    "library: {real_id}: its archived copy isn't the item's (size or SHA-256)"
                ));
                return Err(format!(
                    "{ARCHIVED}: the copy in the library's bucket isn't the item's (size or SHA-256)"
                ));
            }
        }
        Ok(())
    }

    /// The copies fetched to be served over the file channel, unused for `keep`, removed;
    /// and those of items no longer archived.
    pub(super) fn tidy_stage(&self, keep: Duration) {
        let dir = self.dir.join(META_DIR).join(ARCHIVE_DIR).join("stage");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        for d in rd.flatten() {
            let id = d.file_name().to_string_lossy().into_owned();
            // (One being fetched into now is left alone: its folder is empty until the
            // first bytes are there, and looked unused.)
            let at = d.path();
            if self
                .archive
                .staging
                .lock_ok()
                .keys()
                .any(|to| to.starts_with(&at))
            {
                continue;
            }
            let archived = self.is_archived(&id);
            let aged = |m: std::io::Result<std::fs::Metadata>| {
                m.and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_none_or(|age| age >= keep)
            };
            // (An empty folder by its own time: one just made is not an old one.)
            let old = aged(d.metadata())
                && std::fs::read_dir(&at)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .all(|f| aged(f.metadata()));
            if !archived || old {
                let _ = std::fs::remove_dir_all(&at);
                let mut checked = self.archive.staged_checked.lock_ok();
                checked.retain(|to, _| !to.starts_with(&at));
            }
        }
    }
}
