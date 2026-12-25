//! The library's archive tier (idn-extensions.md §E.12.11): an item's bytes moved into a
//! bucket and gone from the library's folder, its catalog entry kept (`archived`, its size
//! and SHA-256 as they were) with its small files beside it (thumbnail, preview copy, the
//! prober's facts). The folder stays the working store.
//!
//! - **The store**: a folder in one of the machine's storage locations ([`idn_storage`]):
//!   a folder, an S3-compatible store, an SMB share, a Google Drive, whatever it is, the
//!   files kept there as plain files under their paths. It is opened on the archive's
//!   thread, not as the library opens; until it answers (or is set up) the archive waits as
//!   for any bucket that doesn't answer. The location's health and its speed limit are the
//!   ones every other use of it shares.
//! - **Where**: the object's key is `LIBRARY/FOLDER/NAME (ID-RANDOM).EXT` (the item's path
//!   in the library when it was archived, its id, and 8 hex digits of the job's own), the
//!   file as it is: the bucket is readable without IDN, an item archived from a place
//!   another was archived from before never takes that one's object, and two libraries with
//!   the same item (one restored from the other's copy) never send under one key. The
//!   key is kept with the item: a move in the library leaves the object where it is.
//!   A recording's sound files go each under
//!   `LIBRARY/PATH (ID-RANDOM)/FILE`.
//! - **Reading**: a play link or a ranged read streams from the bucket through the
//!   library, ranges of at most [`crate::proxy::CHUNK`] fetched as asked with a small
//!   cache read ahead ([`ArchivedSource`]). A fetch over the file channel (a recording's
//!   track fetched: the recording opened) brings the item back by itself
//!   ([`ArchiveSettings::restore_on_open`]): it is answered [`RESTORING`] with how far it
//!   is until it is back; with that off, it is served from a copy fetched first (a slower
//!   start). What needs the file itself (a replace, a merge, a desk playing it from the
//!   folder: [`LibraryServer::local_path`]) is refused with [`ARCHIVED`] until it is
//!   restored ([`LibraryServer::archive_restore`]).
//! - **What moves**: what is asked (`archive`, one item or a folder), and with the rule on
//!   ([`ArchiveSettings::after_days`], [`ArchiveSettings::recordings_after_days`]) the
//!   items not read and not changed for that many days, at least
//!   [`ArchiveSettings::min_bytes`] big, not pinned, held by no program. Of a recording (a
//!   folder of tracks) its sound files move; its manifest, markers, waveforms, edit lists
//!   and other small files stay, so it still lists and draws. Never an item of an indexed
//!   folder, an item whose new bytes are coming in, or a recording in use (being made or
//!   fetched, an edit list of it open, its files read lately: followed, played, or a mix
//!   of it being exported).
//! - **Safely**: the file's SHA-256 is worked out again and checked against the index's
//!   before it is sent; the object's size is checked after; only then is the file
//!   removed. One job at a time, a bounded queue, the location's speed limit; a bucket that
//!   doesn't answer is waited for (back-off; no longer than until its location is put right)
//!   and said in the status.
//! - **Deletes**: an archived item deleted goes into the trash as any item (no file to
//!   move); once its days there are up its object is deleted. A delete the bucket refuses
//!   (versions kept, a locked object) is tried [`ArchiveSettings::delete_tries`] times,
//!   counted and said once, then left. The object of an item whose own file was put back by
//!   hand is noted in the index with the place it is in, and deleted there: also after a
//!   restart, and once the archive is kept in another location. The object of
//!   an item taken from a copy of a library ([`Archived::from_copy`]) is never deleted,
//!   brought back or not: the library the copy was made of may still have its item there.
//!   Nor is a file sent over an object that is in the bucket already: each is sent under a
//!   key of its own.
//!
//! Events on the changes feed: `archived`, `restored` (the item's entry changed),
//! `archive_progress`, `restore_progress` (`{"done", "total"}`, a recording's over all its
//! files) and `archive_failed` (`{"what": "archive"|"restore", "error"}`).

mod location;
mod recordings;

use crate::index::{self, Archived, Entry, ObjectPlace, Unneeded};
use crate::server::{Caller, LibraryServer, refuse_unknown_fields};
use crate::{Item, Library, META_DIR, kinds};
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::Peer;
use idn_rclone::path::is_path;
use idn_rclone::place::{Place, PutAs, Trouble, sign_in_refused, trouble};
use idn_storage::Storage;
use idn_web::Response;
use location::{LocationBucket, Pace};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

/// What a call that needs an archived item's file here is refused with (then why).
pub const ARCHIVED: &str = "archived";
/// What a read of an archived item says while the bucket doesn't answer (then why).
pub const BUCKET_UNREACHABLE: &str = "bucket unreachable";
/// What a read that brought an archived item back by itself is answered while it comes
/// back: `restoring: DONE of TOTAL bytes …` ([`restoring_progress`]). Ask again shortly.
pub const RESTORING: &str = "restoring";
/// Where the archive keeps its files in the library's [`META_DIR`]: copies being fetched
/// back (`restore/`) and copies fetched to be served over the file channel (`stage/`).
pub const ARCHIVE_DIR: &str = "archive";
/// The folder in the location the archive's files go into unless the settings name one.
pub const ARCHIVE_FOLDER: &str = "idn-library";

/// The refusal for a call that needs an archived item's file here.
pub(crate) fn archived_refusal() -> String {
    format!("{ARCHIVED}: its bytes are in the library's bucket (restore it first)")
}

/// How far a restore is, as a [`RESTORING`] answer says it: (bytes back, of how many).
/// `None` for any other text.
pub fn restoring_progress(answer: &str) -> Option<(u64, u64)> {
    let rest = answer.strip_prefix(RESTORING)?.strip_prefix(": ")?;
    let mut words = rest.split(' ');
    let done = words.next()?.parse().ok()?;
    if words.next()? != "of" {
        return None;
    }
    let total = words.next()?.parse().ok()?;
    Some((done, total))
}

/// The type an object is sent with, by its file's name: what the library knows of its
/// kind (a store answers a plain read of it so, and a browser opening it plays it); ""
/// when it doesn't know (the store's own default).
pub(crate) fn object_type(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mpg" | "mpeg" => "video/mpeg",
        "ts" => "video/mp2t",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "svg" => "image/svg+xml",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "aif" | "aiff" => "audio/aiff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "txt" | "srt" => "text/plain",
        "vtt" => "text/vtt",
        "zip" => "application/zip",
        _ => "",
    }
}

// ---------------------------------------------------------------------------------------
// Settings.

/// Where a library's archive is kept and its rule ([`LibraryServer::set_archive`]). The
/// location's address, sign-in and speed limit are its own.
#[derive(Clone, Debug)]
pub struct ArchiveSettings {
    /// The storage location's id.
    pub location: String,
    /// The folder in it (default [`ARCHIVE_FOLDER`]; "": its top).
    pub folder: String,
    /// The library's part of the keys ("": the library's name).
    pub library: String,
    /// The rule: items not read and not changed for this many days are archived
    /// (0, the default: the rule is off; at most 3650). Recordings by their own days.
    pub after_days: u32,
    /// The rule for recordings: their sound files archived once not read and not changed
    /// for this many days (0, the default: the rule never archives a recording; at most
    /// 3650).
    pub recordings_after_days: u32,
    /// The rule leaves smaller items in the folder (default 1 MiB).
    pub min_bytes: u64,
    /// The most jobs waiting (default 1000; 1 to 100 000).
    pub queue_max: usize,
    /// The first wait after the bucket didn't answer, doubling up to `retry_max`
    /// (defaults 5 s and 5 min). A wait ends early once the location has another address or
    /// sign-in, or, `retry_min` after the try, once it is seen working.
    pub retry_min: Duration,
    pub retry_max: Duration,
    /// How many times a delete the bucket refuses is tried before the object is left
    /// there (default 3; 1 to 100).
    pub delete_tries: u32,
    /// Ranges of an archived item kept in memory for reads, each at most
    /// [`crate::proxy::CHUNK`] (default 4; 1 to 64).
    pub cache_ranges: usize,
    /// How often the rule looks for items to archive (default 1 h; 1 min to 1 day).
    pub rule_every: Duration,
    /// How long a copy fetched to be served over the file channel is kept after its last
    /// use (default 1 h; 1 min to 7 days).
    pub stage_keep: Duration,
    /// How long a recording's files must have gone unread (no machine following it, no
    /// mix of it being exported) before it is archived (default 10 min; 1 min to 1 day).
    pub recording_idle: Duration,
    /// A fetch of an archived item over the file channel, or a recording's track (the
    /// recording opened), brings it back by itself (on by default): answered
    /// [`RESTORING`] until it is back. Off: the fetch is served from a copy fetched first.
    pub restore_on_open: bool,
    /// Items bigger than this many MiB are not brought back by themselves: the open is
    /// refused with [`ARCHIVED`], for the application to ask first and then restore it
    /// (0, the default: no limit; at most 16 TiB).
    pub restore_on_open_max_mb: u64,
}

impl Default for ArchiveSettings {
    fn default() -> ArchiveSettings {
        ArchiveSettings {
            location: String::new(),
            folder: ARCHIVE_FOLDER.to_owned(),
            library: String::new(),
            after_days: 0,
            recordings_after_days: 0,
            min_bytes: 1 << 20,
            queue_max: 1000,
            retry_min: Duration::from_secs(5),
            retry_max: Duration::from_secs(300),
            delete_tries: 3,
            cache_ranges: 4,
            rule_every: Duration::from_secs(3600),
            stage_keep: Duration::from_secs(3600),
            recording_idle: Duration::from_secs(600),
            restore_on_open: true,
            restore_on_open_max_mb: 0,
        }
    }
}

impl ArchiveSettings {
    /// Whether the settings can be used: a location named, its folder a plain path, each
    /// limit in its bounds. The refusal names the setting. (Whether the machine has the
    /// location isn't asked: it may be added later.)
    pub fn check(&self) -> Result<(), String> {
        if self.location.trim().is_empty() {
            return Err("archive: location: a storage location's id is needed".into());
        }
        self.check_limits()
    }

    /// Each limit in its bounds (the location not looked at).
    pub(crate) fn check_limits(&self) -> Result<(), String> {
        let within = |what: &str, n: u64, lo: u64, hi: u64| {
            if (lo..=hi).contains(&n) {
                Ok(())
            } else {
                Err(format!("archive: {what}: {lo} to {hi}"))
            }
        };
        if self.library.chars().any(char::is_control) {
            return Err("archive: library: no control characters".into());
        }
        let folder = self.folder.trim().trim_matches('/');
        if folder.chars().any(char::is_control) || !(folder.is_empty() || is_path(folder)) {
            return Err(
                "archive: folder: names joined by /, none empty, . or .., with no \\ in them"
                    .into(),
            );
        }
        within("after_days", u64::from(self.after_days), 0, 3650)?;
        within(
            "recordings_after_days",
            u64::from(self.recordings_after_days),
            0,
            3650,
        )?;
        within("min_bytes", self.min_bytes, 0, 1 << 40)?;
        within("queue_max", self.queue_max as u64, 1, 100_000)?;
        within("retry_min (seconds)", self.retry_min.as_secs(), 1, 3600)?;
        within(
            "retry_max (seconds)",
            self.retry_max.as_secs(),
            self.retry_min.as_secs(),
            86_400,
        )?;
        within("delete_tries", u64::from(self.delete_tries), 1, 100)?;
        within("cache_ranges", self.cache_ranges as u64, 1, 64)?;
        within(
            "rule_every (seconds)",
            self.rule_every.as_secs(),
            60,
            86_400,
        )?;
        within(
            "stage_keep (seconds)",
            self.stage_keep.as_secs(),
            60,
            7 * 86_400,
        )?;
        within(
            "recording_idle (seconds)",
            self.recording_idle.as_secs(),
            60,
            86_400,
        )?;
        within(
            "restore_on_open_max_mb",
            self.restore_on_open_max_mb,
            0,
            1 << 24,
        )?;
        Ok(())
    }

    /// Where they put the archive's objects.
    fn place(&self) -> ObjectPlace {
        let folder = self.folder.trim().trim_matches('/');
        (self.location.trim().to_owned(), folder.to_owned())
    }

    /// As the library says them: `{"location", "folder", …the rule and the limits}`.
    pub fn to_json(&self) -> Value {
        json!({"location": self.location, "folder": self.folder, "library": self.library,
            "after_days": self.after_days,
            "recordings_after_days": self.recordings_after_days,
            "min_bytes": self.min_bytes, "queue_max": self.queue_max,
            "retry_min_s": self.retry_min.as_secs(), "retry_max_s": self.retry_max.as_secs(),
            "delete_tries": self.delete_tries, "cache_ranges": self.cache_ranges,
            "rule_every_s": self.rule_every.as_secs(), "stage_keep_s": self.stage_keep.as_secs(),
            "recording_idle_s": self.recording_idle.as_secs(),
            "restore_on_open": self.restore_on_open,
            "restore_on_open_max_mb": self.restore_on_open_max_mb})
    }

    /// These settings from the environment, for a library a program opens on its own (the
    /// IDN Node's): `IDN_LIBRARY_ARCHIVE_LOCATION` (the storage location's id; not set: no
    /// archive, `None`), `IDN_LIBRARY_ARCHIVE_FOLDER` (the folder in it; default
    /// [`ARCHIVE_FOLDER`], `/`: its top) and `_NAME` (the library's part of the keys); the
    /// rule's `_AFTER_DAYS`, `_RECORDINGS_AFTER_DAYS` and `_MIN_MB`; bringing items back on
    /// open: `_RESTORE_ON_OPEN` (`off`: not) and `_RESTORE_ON_OPEN_MAX_MB`. A number that
    /// can't be read is refused naming its variable; the rest is checked by
    /// [`check`](Self::check).
    pub fn from_env() -> Result<Option<ArchiveSettings>, String> {
        let var = idn_common::switches::value;
        let text = |name: &str| var(name).map(|v| v.trim().to_owned());
        let number = |name: &str| -> Result<Option<u64>, String> {
            text(name)
                .map(|v| {
                    v.parse::<u64>()
                        .map_err(|_| format!("{name}: a whole number, not {v:?}"))
                })
                .transpose()
        };
        let Some(location) = text("IDN_LIBRARY_ARCHIVE_LOCATION").filter(|l| !l.is_empty()) else {
            return Ok(None);
        };
        let mut s = ArchiveSettings {
            location,
            ..Default::default()
        };
        if let Some(folder) = text("IDN_LIBRARY_ARCHIVE_FOLDER") {
            s.folder = folder;
        }
        s.library = text("IDN_LIBRARY_ARCHIVE_NAME").unwrap_or_default();
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_AFTER_DAYS")? {
            s.after_days = u32::try_from(n).unwrap_or(u32::MAX);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_RECORDINGS_AFTER_DAYS")? {
            s.recordings_after_days = u32::try_from(n).unwrap_or(u32::MAX);
        }
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_MIN_MB")? {
            s.min_bytes = n.saturating_mul(1 << 20);
        }
        s.restore_on_open = idn_common::switches::on("IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN");
        if let Some(n) = number("IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN_MAX_MB")? {
            s.restore_on_open_max_mb = n;
        }
        s.check()?;
        Ok(Some(s))
    }

    /// The key of the item at library path `path` in a library named `name`, `id` its id and
    /// its job's random part ([`LibraryServer::free_key`]): `LIBRARY/FOLDER/NAME (ID).EXT`;
    /// of a `recording` (a folder: its name has no ending) `LIBRARY/PATH (ID)`.
    pub(crate) fn key_for(&self, name: &str, path: &str, id: &str, recording: bool) -> String {
        let path = with_id(path, id, recording);
        let lib = if self.library.trim().is_empty() {
            name
        } else {
            self.library.trim()
        };
        let lib: String = lib
            .chars()
            .map(|c| {
                if c == '/' || c == '\\' || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let lib = if !is_path(lib.trim()) {
            "library".to_owned()
        } else {
            lib.trim().to_owned()
        };
        format!("{lib}/{path}")
    }
}

/// The longest an object's own name may be (bytes): a folder or a share takes 255, some of
/// it left for what a store adds while it writes.
const OBJECT_NAME_MOST: usize = 230;
/// The longest a file's ending is (bytes) to be kept after the id: more isn't one.
const ENDING_MOST: usize = 16;

/// Library path `path` with ` (ID)` in its name: before its ending, or after a
/// `folder`'s whole name. A name too long for that is cut short, never the id.
fn with_id(path: &str, id: &str, folder: bool) -> String {
    let (dir, name) = match path.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n),
        None => (String::new(), path),
    };
    let (stem, ending) = match name.rsplit_once('.') {
        Some((s, e)) if !folder && !s.is_empty() && e.len() <= ENDING_MOST => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let tail = format!(" ({id}){ending}");
    let mut most = OBJECT_NAME_MOST.saturating_sub(tail.len()).min(stem.len());
    while !stem.is_char_boundary(most) {
        most -= 1;
    }
    format!("{dir}{}{tail}", &stem[..most])
}

// ---------------------------------------------------------------------------------------
// The bucket.

/// The archive's bucket: a place its files go ([`Place`]: a folder in a storage location;
/// another one, or a stand-in in tests, may be given: [`LibraryServer::set_archive_bucket`]),
/// an object's key being its path there, and what the library does with it as it opens and
/// closes. An error of a call that isn't a refusal is taken as the bucket not answering.
pub trait Bucket: Place {
    /// The store brought up when it isn't (a program that serves it started): called on
    /// the archive's thread before its work, so it may take a while. An error: it doesn't
    /// answer yet (waited for, as a bucket that doesn't answer). A store reached directly
    /// has nothing to start.
    fn start(&self) -> io::Result<()> {
        Ok(())
    }
    /// What it started stopped (the library closing, another bucket set): every call
    /// after fails.
    fn halt(&self) {}
    /// How it is doing, for the archive's state (`null`: nothing to say).
    fn state(&self) -> Value {
        Value::Null
    }
    /// How long a job waits after `bytes` more were sent (`up`) or fetched: what a speed
    /// limit asks for.
    fn owe(&self, up: bool, bytes: u64) -> Duration {
        let _ = (up, bytes);
        Duration::ZERO
    }
    /// Kept while a job sends (`up`) or fetches: a limit is shared by those that do.
    fn busy(&self, up: bool) -> Option<idn_storage::speed::Busy> {
        let _ = up;
        None
    }
}

/// Whether a bucket call's error is the bucket not answering (no answer at all, or a
/// store busy or failing: 408, 429, 5xx; a folder whose share dropped or that isn't there)
/// or a store refusing the sign-in ([`sign_in_refused`]: a key replaced, a clock that is
/// wrong), to be tried again later, rather than a refusal of what was asked
/// ([`Trouble::Refused`]: a store's any other, a folder the system won't let IDN read or
/// write).
pub(crate) fn unreachable(e: &io::Error) -> bool {
    match idn_s3::refusal(e) {
        Some(_) => trouble(e) == Trouble::NotReached || sign_in_refused(e),
        None => {
            e.kind() != io::ErrorKind::InvalidData
                && !matches!(
                    trouble(e),
                    Trouble::Refused | Trouble::BadPath | Trouble::Stopped
                )
        }
    }
}

/// A bucket call's error as said: [`BUCKET_UNREACHABLE`] first when the bucket didn't
/// answer.
fn said(e: &io::Error) -> String {
    if unreachable(e) {
        said_waiting(e)
    } else {
        e.to_string()
    }
}

/// An error that is waited out as said: [`BUCKET_UNREACHABLE`], and that the sign-in was
/// refused where that is why.
fn said_waiting(e: &io::Error) -> String {
    let why = if sign_in_refused(e) {
        "the sign-in is refused: "
    } else {
        ""
    };
    format!("{BUCKET_UNREACHABLE}: {why}{e}")
}

// ---------------------------------------------------------------------------------------
// Reading archived items.

/// Ranges of archived items read, the oldest first: (key, range number) → the bytes.
type Ranges = VecDeque<((String, u64), Arc<Vec<u8>>)>;

/// The bucket and the ranges of archived items read lately.
pub struct Reader {
    bucket: RwLock<Option<Arc<dyn Bucket>>>,
    /// Ranges read, the oldest first.
    cache: Mutex<Ranges>,
    /// Ranges being read ahead.
    ahead: Mutex<BTreeSet<(String, u64)>>,
    /// How many ranges are kept.
    keep: std::sync::atomic::AtomicUsize,
}

/// A range's size: what one answer of a link carries at most.
const RANGE: u64 = crate::proxy::CHUNK;

impl Reader {
    fn new() -> Reader {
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

    fn forget(&self, key: &str) {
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

// ---------------------------------------------------------------------------------------
// The library's archive state.

/// One job: an item archived, or brought back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) id: String,
    pub(crate) restore: bool,
}

/// The jobs and how they went.
#[derive(Default)]
pub(crate) struct Jobs {
    pub(crate) queue: VecDeque<Job>,
    pub(crate) running: Option<Job>,
    /// The job under way: its bytes moved so far, of how many.
    pub(crate) progress: Option<(u64, u64)>,
    /// The job under way stops at its next piece.
    pub(crate) stop_running: Arc<AtomicBool>,
    pub(crate) last_error: Option<String>,
    /// The bucket didn't answer: jobs wait until then, the wait doubling each time.
    pub(crate) wait_until: Option<Instant>,
    pub(crate) backoff: Duration,
    /// When that wait began, and the bucket's state then ([`Bucket::state`]).
    waits_since: Option<(Instant, Value)>,
    /// Deletes the bucket refused that were left, and the tries of those still tried.
    pub(crate) delete_failed: u64,
    pub(crate) delete_tries: BTreeMap<String, u32>,
    /// The key each item is being sent under, by item: from just before its first byte is
    /// sent (nothing was there then, so what is there now is this library's own) until its
    /// job ends. Kept past that only while the job waits for the bucket.
    pub(crate) sending: BTreeMap<String, String>,
    /// Restores that failed lately (not for the bucket not answering), by item: when and
    /// why. An open of such an item says why rather than queueing it again at once.
    pub(crate) restore_failed: BTreeMap<String, (Instant, String)>,
    /// When the rule, the trash's objects and the fetched copies were last looked at.
    pub(crate) rule_at: Option<Instant>,
    pub(crate) tidy_at: Option<Instant>,
}

impl Jobs {
    /// The bucket, in the state `state` now, didn't answer (`why`): jobs wait, a while longer
    /// each time it goes on.
    fn wait_for_bucket(&mut self, set: &ArchiveSettings, state: Value, why: String) {
        self.backoff = if self.backoff.is_zero() {
            set.retry_min
        } else {
            (self.backoff * 2).min(set.retry_max)
        };
        self.wait_until = Some(Instant::now() + self.backoff);
        self.waits_since = Some((Instant::now(), state));
        self.last_error = Some(why);
    }

    /// The bucket's location is past what went wrong, `state` (`ok` or `never_used`) now: a
    /// wait for it ends. At once where it was given another address or sign-in, or came to
    /// this machine, since the wait began; else once `least` has passed: another use of the
    /// location may work while the archive's own fails, and it isn't asked without a rest then.
    fn location_is_past_it(&mut self, state: &Value, least: Duration) {
        if !self.waiting() {
            return;
        }
        let Some((since, was)) = &self.waits_since else {
            return;
        };
        let changed = state == "never_used" && was != "never_used";
        if !changed && since.elapsed() < least {
            return;
        }
        self.wait_until = None;
        if changed {
            self.backoff = Duration::ZERO;
        }
    }

    /// Whether what went wrong last is the bucket not answering.
    fn outage(&self) -> bool {
        self.last_error
            .as_ref()
            .is_some_and(|e| e.starts_with(BUCKET_UNREACHABLE))
    }

    /// Whether jobs wait for the bucket now.
    fn waiting(&self) -> bool {
        self.wait_until.is_some_and(|t| t > Instant::now())
    }

    /// Job `job` queued, ahead of the others when `first` (a restore someone waits for):
    /// why not when it can't be.
    fn put(&mut self, job: Job, first: bool, max: usize) -> Result<(), String> {
        if self.running.as_ref() == Some(&job) {
            return Ok(());
        }
        let queued = self.queue.contains(&job);
        if queued && !first {
            return Ok(());
        }
        if !queued && self.queue.len() >= max {
            return Err(format!("the archive's queue is full ({max})"));
        }
        // (The other way queued before, or this one further back: this one instead.)
        self.queue.retain(|q| q.id != job.id);
        if first {
            self.queue.push_front(job);
        } else {
            self.queue.push_back(job);
        }
        Ok(())
    }
}

/// The most recordings whose last read is kept (the oldest let go first).
const READS_KEPT: usize = 4096;

/// Recording `id`'s files read now, in `reads` ([`Archive::reads`]).
pub(crate) fn note_read_in(reads: &Mutex<BTreeMap<String, Instant>>, id: &str) {
    let mut r = reads.lock_ok();
    if r.len() >= READS_KEPT && !r.contains_key(id) {
        // (The one read longest ago let go of.)
        if let Some(old) = r.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone()) {
            r.remove(&old);
        }
    }
    r.insert(id.to_owned(), Instant::now());
}

/// A library's archive: its settings, its bucket and reads, its jobs and their thread,
/// and the listened-to log.
pub(crate) struct Archive {
    pub(crate) set: Mutex<Option<ArchiveSettings>>,
    pub(crate) reader: Arc<Reader>,
    pub(crate) jobs: Mutex<Jobs>,
    pub(crate) worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(crate) listened: crate::listened::Log,
    /// When each recording's files were last read here (fetched, played by a link or in
    /// a browser): a recording read lately is followed, played, or a mix of it being
    /// exported, and is not archived meanwhile. Shared with the browser's playing
    /// ([`crate::play`]), which notes its reads itself.
    pub(crate) reads: Arc<Mutex<BTreeMap<String, Instant>>>,
    /// The copies being fetched to be served over the file channel, by their files here
    /// ([`LibraryServer::staged`]).
    staging: Mutex<BTreeMap<PathBuf, Staging>>,
    /// The machine's storage locations, once the archive was set to one of them.
    storage: Mutex<Option<Arc<Storage>>>,
    /// The places it was kept in before where objects still wait to be deleted.
    elsewhere: Mutex<BTreeMap<ObjectPlace, Elsewhere>>,
    /// How the places where objects wait to be deleted did when last asked (said once).
    owing: Mutex<BTreeMap<ObjectPlace, Owing>>,
}

/// A place the archive isn't kept in any more, while objects there wait to be deleted.
struct Elsewhere {
    /// `None`: no storage locations to look for it in.
    bucket: Option<Arc<LocationBucket>>,
    /// It didn't answer: not asked again until then.
    next: Option<Instant>,
}

/// How a storage location where objects wait to be deleted does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owing {
    /// It answers.
    Answers,
    /// It isn't in the machine's list of storage locations.
    NotListed,
    /// It is in the list, and doesn't answer.
    OutOfReach,
    /// It refuses the sign-in (said by the location, [`Storage::removal_failed`]).
    Refuses,
}

impl Owing {
    /// By the error a call of a location in the list ended with.
    fn of(e: &io::Error) -> Owing {
        if sign_in_refused(e) {
            Owing::Refuses
        } else if unreachable(e) {
            Owing::OutOfReach
        } else {
            Owing::Answers
        }
    }

    /// What the log says of the location `id`, where `n` objects wait to be deleted, doing
    /// so now and as `was` before (`None`: not looked at yet); nothing while it stays so.
    /// (One in the list but out of reach was said not to be on this machine.)
    fn line(self, was: Option<Owing>, id: &str, n: usize) -> Option<String> {
        if was == Some(self) {
            return None;
        }
        Some(match (self, was) {
            (Owing::Answers | Owing::Refuses, _) => return None,
            (Owing::NotListed, None) => format!(
                "library: archived copies no longer needed ({n}) are in the storage location {id}, which isn't in this machine's list: deleted once it is"
            ),
            (Owing::NotListed, Some(_)) => format!(
                "library: the storage location {id} was taken out of the list with archived copies still to be deleted there ({n}): they stay until one with that id is in it again"
            ),
            (Owing::OutOfReach, _) => format!(
                "library: archived copies no longer needed ({n}) are in the storage location {id}, which is in the list but out of reach now: deleted once it answers"
            ),
        })
    }
}

/// One such fetch: how it ended, once it has. Whoever asks for the same file meanwhile
/// waits for it.
type Staging = Arc<OnceLock<Result<(), String>>>;

impl Archive {
    pub(crate) fn new() -> Archive {
        Archive {
            set: Mutex::new(None),
            reader: Arc::new(Reader::new()),
            jobs: Mutex::new(Jobs::default()),
            worker: Mutex::new(None),
            listened: crate::listened::Log::default(),
            reads: Arc::new(Mutex::new(BTreeMap::new())),
            staging: Mutex::new(BTreeMap::new()),
            storage: Mutex::new(None),
            elsewhere: Mutex::new(BTreeMap::new()),
            owing: Mutex::new(BTreeMap::new()),
        }
    }

    /// The `n` objects waiting to be deleted at `place` found it doing as `now` says: a line
    /// in the log where that is news.
    fn owing_at(&self, place: &ObjectPlace, n: usize, now: Owing) {
        let was = self.owing.lock_ok().insert(place.clone(), now);
        if let Some(line) = now.line(was, &place.0, n) {
            idn_open_protocol::log::log(&line);
        }
    }

    /// [`owing_at`](Self::owing_at) for the archive's own bucket, a call of which failed.
    fn owing_here(&self, place: &ObjectPlace, n: usize, bucket: &dyn Bucket, e: &io::Error) {
        let now = if bucket.state() == "not_here" {
            Owing::NotListed
        } else {
            Owing::of(e)
        };
        self.owing_at(place, n, now);
    }

    /// Where the archive is kept now; `None`: no archive.
    pub(crate) fn place(&self) -> Option<ObjectPlace> {
        self.set.lock_ok().as_ref().map(ArchiveSettings::place)
    }

    /// The settings and the bucket they go with; `None`: no archive.
    fn in_use(&self) -> Option<(ArchiveSettings, Arc<dyn Bucket>)> {
        let set = self.set.lock_ok();
        Some((set.clone()?, self.reader.bucket()?))
    }

    /// The bucket and the settings changed together ([`in_use`](Self::in_use) sees both of
    /// one archive); the one before stopped, and the places before it let go of.
    fn change(&self, to: Option<(ArchiveSettings, Arc<dyn Bucket>)>) {
        let (set, bucket) = to.unzip();
        let old = {
            let mut now = self.set.lock_ok();
            *now = set;
            let mut b = self
                .reader
                .bucket
                .write()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *b, bucket.clone())
        };
        if let Some(old) = old
            && bucket.is_none_or(|b| !Arc::ptr_eq(&old, &b))
        {
            old.halt();
        }
        self.leave_elsewhere();
    }

    /// The places it was kept in before no longer in use by it (until objects there are to
    /// be deleted again).
    fn leave_elsewhere(&self) {
        let all = std::mem::take(&mut *self.elsewhere.lock_ok());
        for b in all.into_values().filter_map(|e| e.bucket) {
            b.halt();
        }
    }

    /// The job under way stopped (the library closing).
    pub(crate) fn stop_job(&self) {
        self.jobs
            .lock_ok()
            .stop_running
            .store(true, Ordering::Relaxed);
    }

    /// The job under way stopped and the store let go of (the library closing): what its
    /// location runs for it ends, and the location is no longer in use by it.
    pub(crate) fn halt(&self) {
        self.stop_job();
        if let Some(b) = self.reader.bucket() {
            b.halt();
        }
        self.leave_elsewhere();
    }

    /// Recording `id`'s files read now.
    pub(crate) fn note_read(&self, id: &str) {
        note_read_in(&self.reads, id);
    }

    /// How long ago recording `id`'s files were last read here (`None`: not since the
    /// library opened).
    pub(crate) fn read_ago(&self, id: &str) -> Option<Duration> {
        self.reads.lock_ok().get(id).map(Instant::elapsed)
    }
}

/// How a job ended badly: the bucket didn't answer (tried again later), or it can't be
/// done (said and dropped).
#[derive(Debug)]
pub(crate) enum JobError {
    Wait(String),
    Fail(String),
}

impl JobError {
    pub(crate) fn of(e: &io::Error) -> JobError {
        if unreachable(e) {
            JobError::Wait(said(e))
        } else {
            JobError::Fail(said(e))
        }
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JobError::Wait(e) | JobError::Fail(e) => f.write_str(e),
        }
    }
}

/// The most keys looked at for one nothing is under; the next is taken without a look. (Each
/// has its own random part: a store that says something is there every time is wrong.)
const KEYS_LOOKED_AT: usize = 20;

/// How often a job's progress is told on the feed, at most.
pub(crate) const PROGRESS_EVERY: Duration = Duration::from_secs(2);

/// The bytes archived item `e` has in the bucket: a recording's sound files', else its
/// own.
pub(crate) fn bucket_bytes(e: &Entry) -> u64 {
    match &e.archived {
        Some(a) if !a.files.is_empty() => a.files.iter().map(|f| f.size).sum(),
        _ => e.size,
    }
}

/// What a library knows of the items in use that it can't learn from its index alone,
/// taken before the index is held: items whose new bytes are coming in (an upload
/// replacing them), and recordings with an edit list held open by a machine (its name).
pub(crate) struct Busy {
    pub(crate) arriving: BTreeSet<String>,
    pub(crate) edits: BTreeMap<String, String>,
}

impl LibraryServer {
    /// This library's archive kept in the location `s` names, one of `storage`'s, by its
    /// rule. Checked first ([`ArchiveSettings::check`]); nothing is asked of the location
    /// here (a job or a read does): one that isn't set up yet, or can't be reached, is
    /// waited for, and one changed later is followed. The archive's work runs on a thread of
    /// its own from now on. A bucket set before is let go of.
    pub fn set_archive(
        self: &Arc<Self>,
        s: ArchiveSettings,
        storage: &Arc<Storage>,
    ) -> Result<(), String> {
        s.check()?;
        let (id, folder) = s.place();
        let bucket = Arc::new(LocationBucket::new(
            storage.clone(),
            &id,
            &folder,
            self.archive_feature(),
        ));
        *self.archive.storage.lock_ok() = Some(storage.clone());
        // (Before the one before lets go of its own: the location is in use throughout.)
        bucket.used();
        self.set_archive_bucket(s, bucket)
    }

    /// What the library's archive is called among a location's users.
    fn archive_feature(&self) -> String {
        format!("media library archive ({})", self.name.lock_ok())
    }

    /// No archive for this library any more: archived items stay archived and can't be read
    /// until one is set again, and objects still to be deleted wait until then.
    pub fn clear_archive(&self) {
        self.archive.change(None);
    }

    /// [`set_archive`](Self::set_archive) with `bucket` in place of the location `s` names
    /// (a store of the host's own; a stand-in in tests). `s`'s limits are checked; its
    /// location is only said ([`archive_settings`](Self::archive_settings)), not reached.
    pub fn set_archive_bucket(
        self: &Arc<Self>,
        s: ArchiveSettings,
        bucket: Arc<dyn Bucket>,
    ) -> Result<(), String> {
        s.check_limits()?;
        self.archive
            .reader
            .keep
            .store(s.cache_ranges, Ordering::Relaxed);
        let place = s.place();
        self.archive.change(Some((s, bucket)));
        {
            let mut ix = self.index.lock_ok();
            if ix.place_unneeded(&place) {
                self.saved(&ix);
            }
        }
        {
            let mut j = self.archive.jobs.lock_ok();
            j.wait_until = None;
            j.backoff = Duration::ZERO;
            // (Of the bucket before.)
            j.sending.clear();
            // (The rule's first look a while after: not at every start.)
            j.rule_at.get_or_insert_with(Instant::now);
        }
        let mut w = self.archive.worker.lock_ok();
        if w.is_none() {
            let weak = Arc::downgrade(self);
            let stop = self.work.stop.clone();
            *w = Some(
                std::thread::Builder::new()
                    .name("idn-library-archive".into())
                    .spawn(move || worker(weak, stop))
                    .map_err(|e| e.to_string())?,
            );
        }
        Ok(())
    }

    /// The archive's settings as the library says them; `None`: no archive.
    pub fn archive_settings(&self) -> Option<Value> {
        self.archive
            .set
            .lock_ok()
            .as_ref()
            .map(ArchiveSettings::to_json)
    }

    /// The archive's state: `{"location", "folder", "location_state", "archived_items",
    /// "archived_bytes", "queued", "running", "waiting_s", "last_error",
    /// "delete_failed", "delete_waiting"}` (`location`: the storage location's id, `null`
    /// with no archive;
    /// `location_state`: its health's state on this machine, `ok`, `failing` and so on, or
    /// `not_here` until the machine has it: waited for;
    /// `running`: `{"id", "what", "done", "total"}`; `waiting_s`: the bucket didn't answer,
    /// jobs wait this long yet; `delete_waiting`: objects no longer needed, still to be
    /// deleted where they are).
    pub fn archive_status(&self) -> Value {
        let ix = self.index.lock_ok();
        self.archive_status_of(&ix)
    }

    /// [`archive_status`](Self::archive_status) with the index held.
    pub(crate) fn archive_status_of(&self, ix: &index::Index) -> Value {
        let (n, bytes) = ix
            .items()
            .filter(|e| e.archived.is_some())
            .fold((0u64, 0u64), |(n, b), e| (n + 1, b + bucket_bytes(e)));
        let at = self
            .archive
            .set
            .lock_ok()
            .as_ref()
            .map(|s| (s.location.clone(), s.folder.clone()));
        let state = self.bucket_state();
        let j = self.archive.jobs.lock_ok();
        let waiting = j
            .wait_until
            .map(|t| t.saturating_duration_since(Instant::now()).as_secs());
        let running = j.running.as_ref().map(|r| {
            let (done, total) = j.progress.unwrap_or((0, 0));
            json!({"id": r.id, "what": if r.restore { "restore" } else { "archive" },
                "done": done, "total": total})
        });
        let (location, folder) = at.unzip();
        json!({"location": location, "folder": folder, "location_state": state,
            "archived_items": n, "archived_bytes": bytes, "queued": j.queue.len(),
            "running": running, "waiting_s": waiting, "last_error": j.last_error,
            "delete_failed": j.delete_failed, "delete_waiting": ix.unneeded.len()})
    }

    /// Item `id`'s file in the library's folder, for what needs the file itself (a desk
    /// playing it, an edit): refused with [`ARCHIVED`] while its bytes are in the bucket.
    pub fn local_path(&self, id: &str) -> Result<PathBuf, String> {
        if self
            .index
            .lock_ok()
            .get(id)
            .is_some_and(|e| e.archived.is_some())
        {
            return Err(archived_refusal());
        }
        self.path_of(id).ok_or_else(|| "no such item".into())
    }

    /// The places of the archived items, as a copy's filter rules (rclone's): an
    /// archived item has no file here, and a restore of the library leaves a copy's
    /// older file for it where it is (a recording: its whole folder).
    pub fn archived_places(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .index
            .lock_ok()
            .items()
            .filter(|e| e.archived.is_some())
            .map(|e| {
                let path: Vec<String> = e
                    .path
                    .split('/')
                    .map(crate::recording::glob_escaped)
                    .collect();
                let all = if e.kind == crate::recording::KIND {
                    "/**"
                } else {
                    ""
                };
                format!("/{}{all}", path.join("/"))
            })
            .collect();
        out.sort();
        out
    }

    /// Whether item `id` is archived.
    pub fn is_archived(&self, id: &str) -> bool {
        self.index
            .lock_ok()
            .get(id)
            .is_some_and(|e| e.archived.is_some())
    }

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
        Ok(to)
    }

    /// The object at `key` (of `size` bytes, its SHA-256 `sha` when known; item
    /// `real_id`'s) in the file `to`, unless it is there already: fetched and checked.
    fn stage(
        &self,
        key: &str,
        to: &Path,
        size: u64,
        sha: Option<&str>,
        real_id: &str,
    ) -> Result<(), String> {
        let fresh = std::fs::metadata(to).is_ok_and(|m| m.len() == size);
        if !fresh {
            let bucket =
                self.archive.reader.bucket().ok_or_else(|| {
                    format!("{BUCKET_UNREACHABLE}: the library has no bucket set")
                })?;
            let got = std::fs::create_dir_all(to.parent().unwrap_or(&self.dir))
                .and_then(|()| bucket.fetch(key, to, &mut |_, _| true));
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
            // (Checked whole once, as it came: what the channel serves is the item.)
            let ok = std::fs::metadata(to).is_ok_and(|m| m.len() == size)
                && sha.is_none_or(|s| {
                    index::sha256_of(to, 0).is_ok_and(|h| h.eq_ignore_ascii_case(s))
                });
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

    /// What a read that needs archived item `id`'s bytes here is answered (a fetch over
    /// the file channel; a recording's track fetched, which opens the recording). With
    /// [`ArchiveSettings::restore_on_open`] its restore is queued ahead of the others and
    /// the answer is [`RESTORING`] with how far it is ([`BUCKET_UNREACHABLE`] while the
    /// bucket doesn't answer); refused with [`ARCHIVED`] when it is bigger than
    /// [`ArchiveSettings::restore_on_open_max_mb`] (the application asks the person, then
    /// restores it), when its restore failed lately (why), or with the setting off.
    pub(crate) fn opened_archived(&self, id: &str) -> String {
        let Some(set) = self.archive.set.lock_ok().clone() else {
            return format!("{BUCKET_UNREACHABLE}: the library has no bucket set");
        };
        if !set.restore_on_open {
            return archived_refusal();
        }
        let Some((real, size)) = self
            .index
            .lock_ok()
            .get(id)
            .filter(|e| e.archived.is_some())
            .map(|e| (e.id.clone(), bucket_bytes(e)))
        else {
            return "no such item".into();
        };
        let max = set.restore_on_open_max_mb.saturating_mul(1 << 20);
        if max > 0 && size > max {
            return format!(
                "{ARCHIVED}: {} MB in the library's bucket, more than is brought back by itself ({} MB): restore it first",
                size.div_ceil(1 << 20),
                set.restore_on_open_max_mb
            );
        }
        let mut j = self.archive.jobs.lock_ok();
        j.restore_failed
            .retain(|_, (at, _)| at.elapsed() < set.retry_max);
        if let Some((_, why)) = j.restore_failed.get(&real) {
            return format!("{ARCHIVED}: bringing it back failed: {why}");
        }
        let job = Job {
            id: real.clone(),
            restore: true,
        };
        if let Err(why) = j.put(job.clone(), true, set.queue_max) {
            return format!("{ARCHIVED}: its restore can't be queued now ({why})");
        }
        if j.waiting() {
            let last = j.last_error.clone().unwrap_or_default();
            let why = last
                .strip_prefix(BUCKET_UNREACHABLE)
                .map_or(last.as_str(), |w| w.trim_start_matches(':').trim());
            // (None: the location works again, and is asked in a moment.)
            let why = match why {
                "" => String::new(),
                why => format!(" ({why})"),
            };
            return format!("{BUCKET_UNREACHABLE}: its restore waits for the bucket{why}");
        }
        let (done, total) = match (j.running.as_ref() == Some(&job), j.progress) {
            (true, Some(p)) => p,
            _ => (0, size),
        };
        format!(
            "{RESTORING}: {done} of {total} bytes back from the library's bucket (ask again shortly)"
        )
    }

    /// What is in use that the index alone doesn't say ([`Busy`]), taken before the index
    /// is held.
    pub(crate) fn busy(&self) -> Busy {
        Busy {
            arriving: self.replacing(),
            edits: self.edit_holds(),
        }
    }

    /// Why item `e` isn't archived now (`None`: it may be). `rule`: by the rule (a pinned
    /// item, one held in use, one too small or read lately is left too; a recording only
    /// with its own days set).
    fn archive_refusal(
        &self,
        ix: &index::Index,
        e: &Entry,
        busy: &Busy,
        rule: Option<(&ArchiveSettings, u64)>,
    ) -> Option<String> {
        if e.archived.is_some() {
            return Some("archived already".into());
        }
        let rec = e.kind == crate::recording::KIND;
        if e.path.starts_with('@') {
            return Some("in an indexed folder (only the library's own folder is archived)".into());
        }
        if !rec && e.sha256.is_none() {
            return Some("its SHA-256 isn't worked out yet: try again shortly".into());
        }
        if busy.arriving.contains(&e.id) {
            return Some("new bytes are coming in for it".into());
        }
        if rec {
            let Some(dir) = ix.full(&e.path).filter(|d| d.is_dir()) else {
                return Some("its folder isn't in the library's folder now".into());
            };
            let idle = self
                .archive
                .set
                .lock_ok()
                .as_ref()
                .map_or(Duration::from_secs(600), |s| s.recording_idle);
            if let Some(why) = self.recording_in_use(&e.id, &dir, busy, idle) {
                return Some(why);
            }
            if recordings::sound_files(&dir).is_empty() {
                return Some("a recording with no sound files in its folder".into());
            }
        } else if ix.full(&e.path).is_none_or(|p| !p.is_file()) {
            return Some("its file isn't in the library's folder now".into());
        }
        if let Some((s, now)) = rule {
            let days = if rec {
                s.recordings_after_days
            } else {
                s.after_days
            };
            if days == 0 && rec {
                return Some("the rule leaves recordings (recordings_after_days: 0)".into());
            }
            if days == 0 {
                return Some("the rule is off (after_days: 0)".into());
            }
            if e.pinned {
                return Some("pinned".into());
            }
            if !ix.holders(&e.id).is_empty() {
                return Some("held in use".into());
            }
            if e.size < s.min_bytes {
                return Some("smaller than the rule's least".into());
            }
            let last = e.used.max(e.mtime).max(e.added);
            if now.saturating_sub(last) < u64::from(days) * 86_400 {
                return Some("read or changed lately".into());
            }
        }
        None
    }

    /// The items of `id` (one) or `folder` (each item in it, at any depth; "" the whole
    /// library), by id.
    fn ids_of(
        ix: &index::Index,
        id: Option<&str>,
        folder: Option<&str>,
    ) -> Result<Vec<String>, String> {
        match (id, folder) {
            (Some(id), None) => Ok(vec![ix.get(id).ok_or("no such item")?.id.clone()]),
            (None, Some(f)) => {
                let f = f.trim_matches('/');
                Ok(ix
                    .items()
                    .filter(|e| f.is_empty() || e.path.starts_with(&format!("{f}/")))
                    .map(|e| e.id.clone())
                    .collect())
            }
            _ => Err("id or folder (one of them)".into()),
        }
    }

    /// Queues `ids` (archives, or `restore`s): those queued, and those left with why.
    fn enqueue(&self, ids: Vec<(String, Option<String>)>, restore: bool) -> Result<Value, String> {
        let max = self
            .archive
            .set
            .lock_ok()
            .as_ref()
            .map(|s| s.queue_max)
            .ok_or("the library has no bucket set")?;
        let mut j = self.archive.jobs.lock_ok();
        let (mut queued, mut skipped) = (Vec::new(), Vec::new());
        for (id, why) in ids {
            if let Some(why) = why {
                skipped.push(json!({"id": id, "why": why}));
                continue;
            }
            let job = Job {
                id: id.clone(),
                restore,
            };
            match j.put(job, false, max) {
                Ok(()) => {
                    // (Asked for again: an open no longer answers why it failed before.)
                    j.restore_failed.remove(&id);
                    queued.push(id);
                }
                Err(why) => skipped.push(json!({"id": id, "why": why})),
            }
        }
        Ok(json!({"queued": queued, "skipped": skipped}))
    }

    /// Queues item `id`, or every item in `folder` ("" the whole library), to be
    /// archived: `{"queued": [ids], "skipped": [{"id", "why"}]}`. Not an item of an
    /// indexed folder, one archived already, one whose SHA-256 isn't known yet, one whose
    /// new bytes are coming in, or a recording in use (being made or fetched, an edit list
    /// of it open, its files read lately: [`ArchiveSettings::recording_idle`]). A pinned
    /// or protected item is archived when asked (only the rule leaves a pinned one).
    pub fn archive(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        let busy = self.busy();
        let ids = {
            let ix = self.index.lock_ok();
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                .map(|i| {
                    let why = ix
                        .get(&i)
                        .and_then(|e| self.archive_refusal(&ix, e, &busy, None));
                    (i, why)
                })
                .collect::<Vec<_>>()
        };
        // (A folder's items archived already are not listed as skipped.)
        let ids = ids
            .into_iter()
            .filter(|(_, why)| id.is_some() || why.as_deref() != Some("archived already"))
            .collect();
        self.enqueue(ids, false)
    }

    /// Queues archived item `id`, or every archived item in `folder`, to be brought back
    /// into the library's folder: as [`archive`](Self::archive) answers.
    pub fn archive_restore(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        let ids = {
            let ix = self.index.lock_ok();
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                .filter_map(|i| {
                    let archived = ix.get(&i).is_some_and(|e| e.archived.is_some());
                    match (archived, id.is_some()) {
                        (true, _) => Some((i, None)),
                        (false, true) => Some((i, Some("not archived".to_owned()))),
                        (false, false) => None,
                    }
                })
                .collect::<Vec<_>>()
        };
        self.enqueue(ids, true)
    }

    /// The job under way stopped (what it sent or fetched is let go of; it is tried again
    /// only when asked again) and the waiting ones dropped: `{"stopped", "dropped"}`.
    pub fn archive_stop(&self) -> Value {
        let mut j = self.archive.jobs.lock_ok();
        j.stop_running.store(true, Ordering::Relaxed);
        let dropped = std::mem::take(&mut j.queue);
        // (Those that waited for the bucket won't go on: their keys let go of.)
        for q in &dropped {
            j.sending.remove(&q.id);
        }
        json!({"stopped": j.running.as_ref().map(|r| r.id.clone()), "dropped": dropped.len()})
    }

    /// Item `id` pinned (`on`: never archived by the rule) or not: the item now.
    pub fn pin(&self, id: &str, on: bool) -> Result<Item, String> {
        self.flag(id, |e| {
            if e.pinned == on {
                return false;
            }
            e.pinned = on;
            true
        })
    }

    /// Item `id` protected by `by` (`on`) or not: a protected item can't be deleted,
    /// replaced, merged away or removed by a rule until unprotected (archiving it is still
    /// allowed: a move, not a removal). The item now.
    pub fn protect(&self, id: &str, on: bool, by: &str) -> Result<Item, String> {
        let by = by.to_owned();
        self.flag(id, move |e| {
            if e.protected.is_some() == on {
                return false;
            }
            e.protected = on.then(|| index::Protected {
                by: by.clone(),
                at: idn_common::epoch::secs(),
            });
            true
        })
    }

    /// Item `id`'s entry changed by `change` (`true`: it changed; told on the feed).
    fn flag(&self, id: &str, change: impl FnOnce(&mut Entry) -> bool) -> Result<Item, String> {
        {
            let mut ix = self.index.lock_ok();
            let id = ix.get(id).ok_or("no such item")?.id.clone();
            let changed = ix.items.get_mut(&id).is_some_and(change);
            if changed {
                ix.note("changed", &id);
                self.saved(&ix);
            }
        }
        self.item(id).ok_or_else(|| "no such item".into())
    }

    /// An archive event on the feed (its entry not changed: `touched`).
    fn tell_event(&self, kind: &'static str, id: &str, detail: Value) {
        let mut ix = self.index.lock_ok();
        ix.tell(kind, id, Some(detail));
        self.touched(&ix);
    }

    /// The job under way's progress: kept for the status and an open's answer, and told
    /// on the feed (`kind`) at most every [`PROGRESS_EVERY`] (`told`: when last) and at
    /// its end.
    fn progress(&self, kind: &'static str, id: &str, done: u64, total: u64, told: &mut Instant) {
        self.archive.jobs.lock_ok().progress = Some((done, total));
        if told.elapsed() >= PROGRESS_EVERY || done == total {
            *told = Instant::now();
            self.tell_event(kind, id, json!({"done": done, "total": total}));
        }
    }

    /// Archives item `id` now (on the archive's thread): its file's SHA-256 checked
    /// against the index's, the file sent, the object's size checked, then the entry
    /// marked and the file removed. The key it was sent under is kept for the next try only
    /// when the bucket didn't answer.
    pub(crate) fn archive_one(&self, id: &str, stop: &AtomicBool) -> Result<(), JobError> {
        let bucket = self
            .archive
            .reader
            .bucket()
            .ok_or_else(|| JobError::Fail("no bucket set".into()))?;
        let r = self.archive_to(id, &bucket, stop);
        let mut j = self.archive.jobs.lock_ok();
        // (Another bucket set meanwhile: what may be in the one before says nothing of it.)
        let same = self
            .archive
            .reader
            .bucket()
            .is_some_and(|b| Arc::ptr_eq(&b, &bucket));
        if !same || !matches!(r, Err(JobError::Wait(_))) {
            j.sending.remove(id);
        }
        drop(j);
        r
    }

    /// [`archive_one`](Self::archive_one)'s work, to `bucket`.
    fn archive_to(
        &self,
        id: &str,
        bucket: &Arc<dyn Bucket>,
        stop: &AtomicBool,
    ) -> Result<(), JobError> {
        let fail = |m: &str| JobError::Fail(m.to_owned());
        let set = self
            .archive
            .set
            .lock_ok()
            .clone()
            .ok_or_else(|| fail("no bucket set"))?;
        let busy = self.busy();
        let (file, want) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or_else(|| fail("no such item"))?;
            if let Some(why) = self.archive_refusal(&ix, e, &busy, None) {
                return Err(JobError::Fail(why));
            }
            let file = ix.full(&e.path).ok_or_else(|| fail("no such folder"))?;
            (file, e.clone())
        };
        // (Asked for now only to know that the bucket answers, before the file is read
        // through; asked again, and claimed, once it is.)
        self.free_key(&set, &want, &file, bucket.as_ref())?;
        // A recording: its sound files, each beside the others under its key.
        if want.kind == crate::recording::KIND {
            return self.archive_recording(&set, &want, &file, bucket, stop);
        }
        // The file as the index has it: its size and time, then its bytes.
        let m = std::fs::metadata(&file).map_err(|e| JobError::Fail(e.to_string()))?;
        if (m.len(), index::mtime_of(&m)) != (want.size, want.mtime) {
            return Err(fail(
                "its file changed since it was looked at: try again shortly",
            ));
        }
        let sha = index::sha256_of_until(&file, crate::server::HASH_RATE, stop)
            .map_err(|e| JobError::Fail(e.to_string()))?;
        if want
            .sha256
            .as_deref()
            .is_none_or(|s| !s.eq_ignore_ascii_case(&sha))
        {
            return Err(fail("its file isn't what the index has (another SHA-256)"));
        }
        let key = self.claim_key(&set, &want, &file, bucket.as_ref())?;
        // Sent, its progress told now and then.
        let go_on = || !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed);
        let mut pace = Pace::sending(bucket.as_ref());
        let mut told = Instant::now();
        let with = PutAs {
            modified: None,
            content_type: object_type(&want.path),
            ..Default::default()
        };
        let sent = bucket.put(&key, &file, with, &mut |done, total| {
            self.progress("archive_progress", &want.id, done, total, &mut told);
            pace.keep(done, &go_on)
        });
        sent.map_err(|e| JobError::of(&e))?;
        match bucket.size(&key) {
            Ok(Some(n)) if n == want.size => {}
            Ok(_) => {
                let _ = bucket.remove(&key);
                return Err(fail("the bucket holds another size than was sent"));
            }
            Err(e) => return Err(JobError::of(&e)),
        }
        // The entry marked, then the file removed (both under the index: a look at the
        // folder meanwhile keeps the item).
        let mut ix = self.index.lock_ok();
        let same = ix.get(id).is_some_and(|e| {
            (
                e.id.as_str(),
                e.path.as_str(),
                e.size,
                e.mtime,
                e.sha256.as_deref(),
                e.archived.is_none(),
            ) == (
                want.id.as_str(),
                want.path.as_str(),
                want.size,
                want.mtime,
                want.sha256.as_deref(),
                true,
            )
        });
        let still = std::fs::metadata(&file)
            .is_ok_and(|m| (m.len(), index::mtime_of(&m)) == (want.size, want.mtime));
        if !same || !still {
            drop(ix);
            let _ = bucket.remove(&key);
            return Err(fail("it changed while it was sent: not archived"));
        }
        let at = idn_common::epoch::secs();
        if let Some(e) = ix.items.get_mut(&want.id) {
            e.archived = Some(Archived {
                at,
                key: key.clone(),
                ..Default::default()
            });
            e.rev += 1;
        }
        if let Err(e) = std::fs::remove_file(&file) {
            idn_open_protocol::log::log(&format!(
                "library: {}: archived, its file not removed: {e}",
                want.id
            ));
        }
        ix.tell("archived", &want.id, Some(json!({"key": key, "at": at})));
        self.saved(&ix);
        Ok(())
    }

    /// The key item `want` is archived under ([`free_key`](Self::free_key)), claimed for
    /// its job: called just before its first byte is sent.
    pub(crate) fn claim_key(
        &self,
        set: &ArchiveSettings,
        want: &Entry,
        file: &Path,
        bucket: &dyn Bucket,
    ) -> Result<String, JobError> {
        let key = self.free_key(set, want, file, bucket)?;
        self.archive
            .jobs
            .lock_ok()
            .sending
            .insert(want.id.clone(), key.clone());
        Ok(key)
    }

    /// The key item `want` can be archived under now (its file, or a recording's folder:
    /// `file`): the one its job began to send it under before it waited for the bucket;
    /// else a new one, by its id and a random part, that nothing is under. The random part
    /// is what keeps two libraries apart that have the same item, one restored from a copy
    /// of the other. (By the id alone both found the same key free, both sent their file
    /// there, and what one deleted later was the other's only copy.)
    fn free_key(
        &self,
        set: &ArchiveSettings,
        want: &Entry,
        file: &Path,
        bucket: &dyn Bucket,
    ) -> Result<String, JobError> {
        let name = self.name.lock_ok().clone();
        let recording = want.kind == crate::recording::KIND;
        let new_key = || {
            let random = idn_common::hex::hex(&idn_open_protocol::random::secure_random::<4>());
            let id = format!("{}-{random}", want.id);
            set.key_for(&name, &want.path, &id, recording)
        };
        let sound: Vec<String> = if recording {
            recordings::sound_files(file)
                .into_iter()
                .map(|(f, _)| f)
                .collect()
        } else {
            Vec::new()
        };
        // (Begun by its job before the bucket was waited for: its own.)
        let begun = self.archive.jobs.lock_ok().sending.get(&want.id).cloned();
        if let Some(key) = begun
            && !self.index.lock_ok().holds_object(&key, &want.id)
        {
            return Ok(key);
        }
        for _ in 0..KEYS_LOOKED_AT {
            let key = new_key();
            if self.index.lock_ok().holds_object(&key, &want.id) {
                continue;
            }
            let objects: Vec<String> = if recording {
                sound.iter().map(|f| format!("{key}/{f}")).collect()
            } else {
                vec![key.clone()]
            };
            let mut taken = false;
            for o in &objects {
                match bucket.size(o) {
                    Ok(None) => {}
                    Ok(Some(_)) => {
                        taken = true;
                        break;
                    }
                    Err(e) => match JobError::of(&e) {
                        JobError::Wait(why) => return Err(JobError::Wait(why)),
                        // (The bucket doesn't say what is there: its random part alone.)
                        JobError::Fail(_) => return Ok(key),
                    },
                }
            }
            if !taken {
                return Ok(key);
            }
        }
        Ok(new_key())
    }

    /// Brings archived item `id` back now (on the archive's thread): fetched beside the
    /// library (carried on from an earlier try), its size and SHA-256 checked, put at its
    /// place with its time, the entry no longer archived, the object deleted when it is this
    /// library's to delete ([`index::Index::may_delete_object`]).
    pub(crate) fn restore_one(&self, id: &str, stop: &AtomicBool) -> Result<(), JobError> {
        let fail = |m: &str| JobError::Fail(m.to_owned());
        let set = self
            .archive
            .set
            .lock_ok()
            .clone()
            .ok_or_else(|| fail("no bucket set"))?;
        let bucket = self
            .archive
            .reader
            .bucket()
            .ok_or_else(|| fail("no bucket set"))?;
        let (want, key, place) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or_else(|| fail("no such item"))?;
            let key = e
                .archived
                .as_ref()
                .ok_or_else(|| fail("not archived"))?
                .key
                .clone();
            let place = ix.full(&e.path).ok_or_else(|| fail("no such folder"))?;
            (e.clone(), key, place)
        };
        // A recording: its sound files, each back into its folder.
        if want.archived.as_ref().is_some_and(|a| !a.files.is_empty()) {
            return self.restore_recording(&want, &set, &bucket, stop);
        }
        let name = want
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&want.path)
            .to_owned();
        let tmp = self
            .dir
            .join(META_DIR)
            .join(ARCHIVE_DIR)
            .join("restore")
            .join(&want.id)
            .join(&name);
        std::fs::create_dir_all(tmp.parent().unwrap_or(&self.dir))
            .map_err(|e| JobError::Fail(e.to_string()))?;
        let go_on = || !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed);
        let mut pace = Pace::fetching(bucket.as_ref(), &tmp);
        let mut told = Instant::now();
        let got = bucket.fetch(&key, &tmp, &mut |done, total| {
            self.progress("restore_progress", &want.id, done, total, &mut told);
            pace.keep(done, &go_on)
        });
        match got {
            Ok(true) => {}
            Ok(false) => return Err(fail("its archived copy isn't in the bucket")),
            Err(e) => return Err(JobError::of(&e)),
        }
        let sha =
            index::sha256_of_until(&tmp, 0, stop).map_err(|e| JobError::Fail(e.to_string()))?;
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        if size != want.size
            || want
                .sha256
                .as_deref()
                .is_some_and(|s| !s.eq_ignore_ascii_case(&sha))
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(fail(
                "the archived copy isn't the item's (size or SHA-256): left in the bucket",
            ));
        }
        // Its time as it was: the next look at the folder finds the item as it is kept.
        if let Ok(f) = std::fs::File::options().write(true).open(&tmp) {
            let _ = f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(want.mtime));
        }
        let mut ix = self.index.lock_ok();
        let now = ix.get(id).cloned();
        let Some(now) = now.filter(|e| e.archived.as_ref().is_some_and(|a| a.key == key)) else {
            return Err(fail("it changed meanwhile (moved back, deleted)"));
        };
        // (Moved since it was asked for: its place now.)
        let place = ix.full(&now.path).unwrap_or(place);
        if place.exists() {
            return Err(fail(
                "a file is at its place in the folder now: move that away first",
            ));
        }
        if let Some(d) = place.parent()
            && let Err(e) = std::fs::create_dir_all(d)
        {
            return Err(JobError::Fail(e.to_string()));
        }
        crate::merge::move_file(&tmp, &place).map_err(|e| JobError::Fail(e.to_string()))?;
        let ours = now
            .archived
            .as_ref()
            .is_some_and(|a| ix.may_delete_object(a, &now.id));
        // (Its bytes were read before they were put at its place.)
        ix.back_from_archive(&now.id, now.mtime);
        self.saved(&ix);
        drop(ix);
        let _ = std::fs::remove_dir(tmp.parent().unwrap_or(&self.dir));
        self.archive.reader.forget(&key);
        // The object is no longer needed: deleted, or noted to be deleted when the bucket
        // doesn't take it now. (It was given up on at the first try, and left there.)
        if ours && bucket.remove(&key).is_err() {
            let mut ix = self.index.lock_ok();
            ix.note_unneeded(key, Some(set.place()));
            self.saved(&ix);
        }
        Ok(())
    }

    /// A delete of `key` (item `id`'s object) refused or failed: a refusal counted, said
    /// once it is given up on after `tries`. Whether it is given up on.
    fn delete_refused(&self, id: &str, key: &str, e: &io::Error, tries: u32) -> bool {
        let mut j = self.archive.jobs.lock_ok();
        if unreachable(e) {
            j.last_error = Some(said(e));
            return false;
        }
        let n = {
            let n = j.delete_tries.entry(id.to_owned()).or_insert(0);
            *n += 1;
            *n
        };
        if n >= tries {
            j.delete_tries.remove(id);
            j.delete_failed += 1;
            j.last_error = Some(format!("{key}: not deleted: {}", said(e)));
            drop(j);
            idn_open_protocol::log::log(&format!(
                "library: the archived copy {key} was not deleted from the bucket ({}); left there",
                said(e)
            ));
            return true;
        }
        false
    }

    /// The bucket's outage no longer said, nor waited out ([`Jobs::location_is_past_it`]), once
    /// its location is known to be past it: seen working since by whatever uses it on this
    /// machine (`ok`), or given another address or sign-in (`never_used`: a failure of the one
    /// before is forgotten). Nothing is asked of the bucket.
    fn forget_outage(&self, set: &ArchiveSettings) {
        {
            let j = self.archive.jobs.lock_ok();
            if !j.outage() && !j.waiting() {
                return;
            }
        }
        let state = self.bucket_state();
        if state == "ok" || state == "never_used" {
            let mut j = self.archive.jobs.lock_ok();
            if j.outage() {
                j.last_error = None;
            }
            j.location_is_past_it(&state, set.retry_min);
        }
    }

    /// How the bucket is doing ([`Bucket::state`]); `null` with none.
    fn bucket_state(&self) -> Value {
        let bucket = self.archive.reader.bucket();
        bucket.map_or(Value::Null, |b| b.state())
    }

    /// The files `at` archived items' places that have the items' sizes
    /// ([`index::Index::at_archived_places`]) read whole, the index not held, at the
    /// background's rate: those with their items' own bytes; those with others told to
    /// `look`. One that can't be read, or changed meanwhile, is neither: the next look reads
    /// it again.
    pub(crate) fn read_at_archived(
        &self,
        at: Vec<(index::Checked, PathBuf)>,
        look: &mut index::Look,
    ) -> Vec<index::Checked> {
        let mut own = Vec::new();
        for (x, file) in at {
            let same =
                || std::fs::metadata(&file).is_ok_and(|m| (m.len(), index::mtime_of(&m)) == x.at);
            if !same() {
                continue;
            }
            let sha = index::sha256_of_until(&file, crate::server::HASH_RATE, &self.work.stop);
            let Ok(sha) = sha else {
                continue;
            };
            if !same() {
                continue;
            }
            if sha.eq_ignore_ascii_case(&x.was) {
                own.push(x);
            } else {
                look.another_at(x.path, x.at);
            }
        }
        own
    }

    /// The objects noted as needed no more ([`index::Unneeded`]) deleted, each where it is:
    /// in `bucket`, which is at `now`, or in the location it was put in before the archive's
    /// was changed. Whether `bucket` answered.
    fn delete_unneeded(
        &self,
        set: &ArchiveSettings,
        now: &ObjectPlace,
        bucket: &dyn Bucket,
    ) -> bool {
        let mut at: BTreeMap<ObjectPlace, Vec<Unneeded>> = BTreeMap::new();
        for u in self.index.lock_ok().unneeded.values() {
            if let Some(place) = &u.place {
                at.entry(place.clone()).or_default().push(u.clone());
            }
        }
        let here = at.remove(now).unwrap_or_default();
        if let Err(e) = self.delete_objects(bucket, &here, set.delete_tries) {
            self.archive.owing_here(now, here.len(), bucket, &e);
            self.archive.jobs.lock_ok().last_error = Some(said(&e));
            return false;
        }
        self.delete_elsewhere(set, &at);
        true
    }

    /// `objects`, all in `bucket`, deleted, unless an item has one by now; each no longer
    /// noted once it is gone, or given up on after `tries` refusals. The error: the bucket
    /// didn't answer (the rest still noted).
    fn delete_objects(
        &self,
        bucket: &dyn Bucket,
        objects: &[Unneeded],
        tries: u32,
    ) -> io::Result<()> {
        for u in objects {
            let held = self.index.lock_ok().holds_object(&u.key, "");
            if !held {
                match bucket.remove(&u.key) {
                    Ok(()) => self.archive.reader.forget(&u.key),
                    Err(e) if unreachable(&e) || trouble(&e) == Trouble::Stopped => return Err(e),
                    Err(e) => {
                        if !self.delete_refused(&u.key, &u.key, &e, tries) {
                            continue;
                        }
                    }
                }
            }
            let mut ix = self.index.lock_ok();
            if ix.unneeded.remove(&u.name()).is_some() {
                self.saved(&ix);
            }
        }
        Ok(())
    }

    /// The objects `at` places the archive is not kept in any more deleted there. Each such
    /// location is in use by the library until they are; one that doesn't answer is asked
    /// again after [`ArchiveSettings::retry_max`], and one the machine doesn't have as soon
    /// as it has it; each is said in the log once.
    fn delete_elsewhere(&self, set: &ArchiveSettings, at: &BTreeMap<ObjectPlace, Vec<Unneeded>>) {
        let storage = self.archive.storage.lock_ok().clone();
        let feature = self.archive_feature();
        for (place, objects) in at {
            if self.work.stop.load(Ordering::Relaxed) {
                return;
            }
            let (bucket, due) = {
                let mut all = self.archive.elsewhere.lock_ok();
                let e = all.entry(place.clone()).or_insert_with(|| {
                    let bucket = storage.as_ref().map(|s| {
                        let (id, folder) = place;
                        let b = LocationBucket::new(s.clone(), id, folder, feature.clone());
                        b.used();
                        Arc::new(b)
                    });
                    Elsewhere { bucket, next: None }
                });
                let here = e.bucket.clone().filter(|b| b.is_here());
                (here, e.next.is_none_or(|t| t <= Instant::now()))
            };
            if bucket.is_none() {
                self.archive
                    .owing_at(place, objects.len(), Owing::NotListed);
            }
            let Some(bucket) = bucket.filter(|_| due) else {
                continue;
            };
            let done = bucket
                .start()
                .and_then(|()| self.delete_objects(&*bucket, objects, set.delete_tries));
            if let Err(e) = &done {
                bucket.removal_failed(e);
            }
            let does = done.as_ref().err().map_or(Owing::Answers, Owing::of);
            self.archive.owing_at(place, objects.len(), does);
            let left = {
                let ix = self.index.lock_ok();
                ix.unneeded
                    .values()
                    .any(|u| u.place.as_ref() == Some(place))
            };
            let mut all = self.archive.elsewhere.lock_ok();
            if !left {
                all.remove(place);
                self.archive.owing.lock_ok().remove(place);
                bucket.halt();
            } else if let Some(e) = all.get_mut(place) {
                e.next = done.is_err().then(|| Instant::now() + set.retry_max);
            }
        }
    }

    /// The archived items in the trash past its days: their objects deleted (a
    /// recording's each), then they leave the trash (a recording's small files too). An
    /// object that isn't this library's to delete ([`index::Index::may_delete_object`]) is
    /// left, and its item leaves the trash all the same. Before them the objects no longer
    /// needed ([`delete_unneeded`](Self::delete_unneeded)). Stops at the first the bucket
    /// doesn't answer.
    pub(crate) fn delete_due(&self) {
        let Some((set, bucket)) = self.archive.in_use() else {
            return;
        };
        let tries = set.delete_tries;
        if !self.delete_unneeded(&set, &set.place(), bucket.as_ref()) {
            return;
        }
        let due = self.index.lock_ok().archived_trash_due();
        let waiting = due.len();
        for (id, a) in due {
            // (Asked at each one's turn: restored from the trash meanwhile, it is kept.)
            let ours = {
                let ix = self.index.lock_ok();
                if !ix.trash.contains_key(&id) {
                    continue;
                }
                ix.may_delete_object(&a, &id)
            };
            let keys: Vec<String> = if !ours {
                Vec::new()
            } else if a.files.is_empty() {
                vec![a.key.clone()]
            } else {
                a.files
                    .iter()
                    .map(|f| format!("{}/{}", a.key, f.file))
                    .collect()
            };
            let mut gone = true;
            for key in &keys {
                match bucket.remove(key) {
                    Ok(()) => self.archive.reader.forget(key),
                    Err(e) => {
                        if unreachable(&e) {
                            self.archive
                                .owing_here(&set.place(), waiting, bucket.as_ref(), &e);
                            self.archive.jobs.lock_ok().last_error = Some(said(&e));
                            return;
                        }
                        // (Given up on: left in the bucket, the others still deleted.)
                        if !self.delete_refused(&id, key, &e, tries) {
                            gone = false;
                        }
                    }
                }
            }
            if gone {
                let mut ix = self.index.lock_ok();
                let path = ix
                    .trash
                    .get(&id)
                    .filter(|t| t.entry.archived.as_ref().is_some_and(|x| x.key == a.key))
                    .map(|t| t.entry.path.clone());
                if let Some(path) = path {
                    // (A recording's small files went into the trash with it.)
                    let _ = std::fs::remove_dir_all(ix.trashed_at(&path, &id));
                    ix.trash.remove(&id);
                    self.saved(&ix);
                }
            }
        }
        self.archive.owing.lock_ok().remove(&set.place());
    }

    /// The rule's items queued now (none while it is off for both items and recordings):
    /// their ids.
    pub fn archive_rule_now(&self) -> Vec<String> {
        let Some(set) = self.archive.set.lock_ok().clone() else {
            return Vec::new();
        };
        if set.after_days == 0 && set.recordings_after_days == 0 {
            return Vec::new();
        }
        let busy = self.busy();
        let now = idn_common::epoch::secs();
        let ids: Vec<(String, Option<String>)> = {
            let ix = self.index.lock_ok();
            ix.items()
                .filter(|e| {
                    self.archive_refusal(&ix, e, &busy, Some((&set, now)))
                        .is_none()
                })
                .map(|e| (e.id.clone(), None))
                .collect()
        };
        match self.enqueue(ids, false) {
            Ok(v) => v["queued"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| i.as_str().map(str::to_owned))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// The copies fetched to be served over the file channel, unused for `keep`, removed;
    /// and those of items no longer archived.
    fn tidy_stage(&self, keep: Duration) {
        let dir = self.dir.join(META_DIR).join(ARCHIVE_DIR).join("stage");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        for d in rd.flatten() {
            let id = d.file_name().to_string_lossy().into_owned();
            let archived = self.is_archived(&id);
            let old = std::fs::read_dir(d.path())
                .into_iter()
                .flatten()
                .flatten()
                .all(|f| {
                    f.metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_none_or(|age| age >= keep)
                });
            if !archived || old {
                let _ = std::fs::remove_dir_all(d.path());
            }
        }
    }
}

/// The archive's thread: the store brought up (its location opened here, not as the library
/// opens), one job at a time; the rule, the trash's objects and
/// the fetched copies looked at now and then; a bucket that doesn't answer waited for.
fn worker(lib: Weak<LibraryServer>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let Some(s) = lib.upgrade() else { return };
        let set = s.archive.set.lock_ok().clone();
        let Some(set) = set else {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        s.forget_outage(&set);
        // The store first: while it doesn't answer, everything waits as for a bucket that
        // doesn't (the wait said in the status).
        let waiting = s.archive.jobs.lock_ok().waiting();
        if !waiting
            && let Some(b) = s.archive.reader.bucket()
            && let Err(e) = b.start()
        {
            let state = b.state();
            s.archive
                .jobs
                .lock_ok()
                .wait_for_bucket(&set, state, said_waiting(&e));
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        // The rule and the trash's objects, now and then.
        let (rule_due, tidy_due) = {
            let j = s.archive.jobs.lock_ok();
            let waiting = j.waiting();
            (
                !waiting && j.rule_at.is_none_or(|t| t.elapsed() >= set.rule_every),
                !waiting
                    && j.tidy_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(60)),
            )
        };
        if rule_due {
            s.archive.jobs.lock_ok().rule_at = Some(Instant::now());
            s.archive_rule_now();
        }
        if tidy_due {
            s.archive.jobs.lock_ok().tidy_at = Some(Instant::now());
            s.delete_due();
            s.tidy_stage(set.stage_keep);
            s.archive.listened.prune(&s.dir);
        }
        // The next job, unless the bucket is waited for.
        let next = {
            let mut j = s.archive.jobs.lock_ok();
            if j.waiting() {
                None
            } else {
                let job = j.queue.pop_front();
                if job.is_some() {
                    j.stop_running = Arc::new(AtomicBool::new(false));
                    j.running = job.clone();
                    j.progress = None;
                }
                job.map(|job| (job, j.stop_running.clone()))
            }
        };
        let Some((job, halt)) = next else {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let r = if job.restore {
            s.restore_one(&job.id, &halt)
        } else {
            s.archive_one(&job.id, &halt)
        };
        let what = if job.restore { "restore" } else { "archive" };
        let state = s.bucket_state();
        let mut j = s.archive.jobs.lock_ok();
        j.running = None;
        j.progress = None;
        match r {
            Ok(()) => {
                j.wait_until = None;
                j.backoff = Duration::ZERO;
                j.restore_failed.remove(&job.id);
                // (The bucket answers and the job went through: nothing is wrong now.)
                j.last_error = None;
            }
            // Stopped: dropped, not tried again unless asked.
            Err(_) if halt.load(Ordering::Relaxed) => {
                j.sending.remove(&job.id);
            }
            Err(JobError::Wait(e)) => {
                // (Tried again first once the bucket answers.)
                j.queue.push_front(job);
                j.wait_for_bucket(&set, state, e);
            }
            Err(JobError::Fail(e)) => {
                j.last_error = Some(format!("{}: {e}", job.id));
                if job.restore {
                    j.restore_failed
                        .insert(job.id.clone(), (Instant::now(), e.clone()));
                }
                drop(j);
                s.tell_event("archive_failed", &job.id, json!({"what": what, "error": e}));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// The requests and a program's calls.

/// The archive's requests, `None` when `kind` isn't one:
/// - `archive` / `archive_restore` `{"id"} | {"folder"}` → `{"queued", "skipped"}`;
/// - `archive_stop` `{}` → `{"stopped", "dropped"}`;
/// - `archive_status` `{}` → the archive's state;
/// - `pin` / `unpin` / `protect` / `unprotect` `{"id"}` → the item;
/// - `listened` `{"id"?, "from"?, "to"?, "after"?, "limit"?}` → `{"entries", "next"}`
///   (administrators only).
///
/// A viewer's token changes nothing; a protection is taken off by an administrator or by
/// whoever put it on.
pub(crate) fn request(
    lib: &LibraryServer,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    const VIEWER: &str = "a read-only token doesn't change the library";
    let id = || v["id"].as_str();
    let item = |r: Result<Item, String>| r.map(|i| i.to_json());
    let changes = who.role != "viewer";
    Some(match kind {
        kinds::ARCHIVE | kinds::ARCHIVE_RESTORE => {
            refuse_unknown_fields(kind, v, &["id", "folder"]).and_then(|()| {
                if !changes {
                    return Err(VIEWER.into());
                }
                if kind == kinds::ARCHIVE {
                    lib.archive(id(), v["folder"].as_str())
                } else {
                    lib.archive_restore(id(), v["folder"].as_str())
                }
            })
        }
        kinds::ARCHIVE_STOP => refuse_unknown_fields(kind, v, &[]).and_then(|()| {
            if !changes {
                return Err(VIEWER.into());
            }
            Ok(lib.archive_stop())
        }),
        kinds::ARCHIVE_STATUS => Ok(lib.archive_status()),
        kinds::PIN | kinds::UNPIN => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            if !changes {
                return Err(VIEWER.into());
            }
            item(lib.pin(id().unwrap_or(""), kind == kinds::PIN))
        }),
        kinds::PROTECT => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            if !changes {
                return Err(VIEWER.into());
            }
            item(lib.protect(id().unwrap_or(""), true, &who.label()))
        }),
        kinds::UNPROTECT => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            let by = lib
                .index
                .lock_ok()
                .get(id().unwrap_or(""))
                .and_then(|e| e.protected.as_ref().map(|p| p.by.clone()));
            if !(who.admin() || (changes && by.as_deref() == Some(who.label().as_str()))) {
                return Err(
                    "only an administrator, or who protected it, unprotects an item".into(),
                );
            }
            item(lib.protect(id().unwrap_or(""), false, &who.label()))
        }),
        kinds::LISTENED => refuse_unknown_fields(kind, v, &["id", "from", "to", "after", "limit"])
            .and_then(|()| {
                if !who.admin() {
                    return Err("only the site's administrators read who listened".into());
                }
                Ok(lib.listened(
                    id(),
                    v["from"].as_u64().unwrap_or(0),
                    v["to"].as_u64().unwrap_or(u64::MAX),
                    v["after"].as_u64().unwrap_or(0),
                    v["limit"].as_u64().unwrap_or(100) as usize,
                ))
            }),
        _ => return None,
    })
}

impl LibraryServer {
    /// A play link made, or a fetch begun, for item `id` by machine `from` (`how`:
    /// `link`, `fetch`): its last use kept ([`note_used`](Self::note_used)) and, with the
    /// listened-to log on ([`set_listened`](Self::set_listened)), written there.
    pub fn note_played(&self, from: &Peer, id: &str, how: &str) {
        self.note_used(id);
        if self.archive.listened.on() {
            let who = self.caller(from, &Value::Null);
            let id = self
                .index
                .lock_ok()
                .get(id)
                .map_or_else(|| id.to_owned(), |e| e.id.clone());
            self.archive.listened.record(&self.dir, &who, &id, how);
        }
    }

    /// The listened-to log on (`on`; off by default) or off, each entry kept `keep_days`
    /// (1 to 3650; default 365).
    pub fn set_listened(&self, on: bool, keep_days: u32) -> Result<(), String> {
        if !(1..=3650).contains(&keep_days) {
            return Err("listened: keep_days, 1 to 3650".into());
        }
        self.archive.listened.set(on, keep_days);
        Ok(())
    }

    /// The listened-to log (of item `id` only, when given) from `from` to `to` (Unix
    /// seconds), after entry `after` (a page's `next`), at most `limit` (1–1000):
    /// `{"on", "entries": [{"seq", "at", "id", "user", "machine", "how"}], "next"}`
    /// (`next`: `null` once there is no more).
    pub fn listened(
        &self,
        id: Option<&str>,
        from: u64,
        to: u64,
        after: u64,
        limit: usize,
    ) -> Value {
        let id = id.map(|i| {
            self.index
                .lock_ok()
                .get(i)
                .map_or_else(|| i.to_owned(), |e| e.id.clone())
        });
        let mut v = self.archive.listened.read(
            &self.dir,
            id.as_deref(),
            from,
            to,
            after,
            limit.clamp(1, 1000),
        );
        v["on"] = json!(self.archive.listened.on());
        v
    }

    /// The file behind a channel file id for machine `from` ([`file`](Self::file)); a
    /// fetch of an item written in the listened-to log. `Ok(None)`: no such file here
    /// (answered so). An archived item's, or an archived recording's track (which opens
    /// the recording), is brought back by itself and refused meanwhile with
    /// [`RESTORING`] and how far it is ([`opened_archived`](Self::opened_archived):
    /// [`ARCHIVED`] when it isn't brought back by itself, [`BUCKET_UNREACHABLE`] while the
    /// bucket doesn't answer); with [`ArchiveSettings::restore_on_open`] off it is fetched
    /// from the bucket first and served from there (a slower start).
    pub fn file_for(&self, from: &Peer, id: &str) -> Result<Option<PathBuf>, String> {
        let Some(rest) = id.strip_prefix(crate::FILE_PREFIX) else {
            return Ok(self.file(id));
        };
        let (item, file) = match rest.split_once('/') {
            Some((i, f)) => (i, Some(f)),
            None => (rest, None),
        };
        // (A recording's small files stay in its folder: served from there as any.)
        let in_bucket = match file {
            Some(f) => self.archived_file(item, f),
            None => self.is_archived(item),
        };
        if in_bucket {
            let open = self
                .archive
                .set
                .lock_ok()
                .as_ref()
                .is_none_or(|s| s.restore_on_open);
            if open {
                return Err(self.opened_archived(item));
            }
            let p = self.staged(item, file)?;
            if file.is_none() {
                self.note_played(from, item, "fetch");
            } else {
                self.archive.note_read(&self.real_id(item));
            }
            return Ok(Some(p));
        }
        if file.is_none() {
            let Some(p) = self.file(id) else {
                return Ok(None);
            };
            if self.archive.listened.on() {
                self.note_played(from, item, "fetch");
            }
            return Ok(Some(p));
        }
        Ok(self.file(id))
    }

    /// Item `id`'s own id (an alias: the item it answers as now).
    pub(crate) fn real_id(&self, id: &str) -> String {
        self.index
            .lock_ok()
            .get(id)
            .map_or_else(|| id.to_owned(), |e| e.id.clone())
    }
}

impl Library {
    /// Archives item `id` (its bytes moved into the library's bucket; it still plays and
    /// fetches from there): `{"queued": [ids], "skipped": [{"id", "why"}]}`.
    pub fn archive(&self, id: &str) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE, json!({ "id": id }).to_string().as_bytes())
    }

    /// Archives every item in `folder` ("" the whole library), as [`archive`](Self::archive).
    pub fn archive_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Brings archived item `id` back into the library's folder (what an edit, a replace
    /// or a desk playing it needs): as [`archive`](Self::archive) answers. The item says
    /// `archived: false` once it is back (a `restored` event).
    pub fn archive_restore(&self, id: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_RESTORE,
            json!({ "id": id }).to_string().as_bytes(),
        )
    }

    /// Brings every archived item in `folder` back, as [`archive_restore`](Self::archive_restore).
    pub fn archive_restore_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_RESTORE,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Stops the archive job under way and drops those waiting: `{"stopped", "dropped"}`.
    pub fn archive_stop(&self) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE_STOP, b"{}")
    }

    /// The archive's state: `{"location", "folder", "location_state",
    /// "archived_items", "archived_bytes", "queued", "running", "waiting_s", "last_error", "delete_failed",
    /// "delete_waiting"}` ([`LibraryServer::archive_status`]).
    pub fn archive_status(&self) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE_STATUS, b"{}")
    }

    /// Item `id` pinned: never archived by the library's rule. The item now.
    pub fn pin(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::PIN, id)
    }

    /// Item `id` no longer pinned. The item now.
    pub fn unpin(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::UNPIN, id)
    }

    /// Item `id` protected: it can't be deleted, replaced, merged away or removed by a
    /// rule until unprotected (archiving it is still allowed). The item now.
    pub fn protect(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::PROTECT, id)
    }

    /// Item `id` no longer protected (an administrator, or who protected it). The item
    /// now.
    pub fn unprotect(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::UNPROTECT, id)
    }

    fn item_call(&self, kind: &str, id: &str) -> io::Result<Item> {
        let v = self.ask_json(kind, json!({ "id": id }).to_string().as_bytes())?;
        Item::from_json(&v).ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// Who listened: the listened-to log (item `id`'s only, when given) from `from` to
    /// `to` (Unix seconds), after entry `after` (0 the first page; then the answer's
    /// `next`), at most `limit` entries: `{"on", "entries": [{"seq", "at", "id", "user",
    /// "machine", "how"}], "next"}`. Needs an administrator's token.
    pub fn listened(
        &self,
        id: Option<&str>,
        from: u64,
        to: u64,
        after: u64,
        limit: usize,
    ) -> io::Result<Value> {
        let mut v = json!({"from": from, "to": to, "after": after, "limit": limit});
        if let Some(id) = id {
            v["id"] = json!(id);
        }
        self.ask_json(kinds::LISTENED, v.to_string().as_bytes())
    }
}

#[cfg(test)]
mod tests;
