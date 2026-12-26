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
//!   an item taken from a copy of a library ([`index::Archived::from_copy`]) is never deleted,
//!   brought back or not: the library the copy was made of may still have its item there.
//!   Nor is a file sent over an object that is in the bucket already: each is sent under a
//!   key of its own.
//!
//! Events on the changes feed: `archived`, `restored` (the item's entry changed),
//! `archive_progress`, `restore_progress` (`{"done", "total"}`, a recording's over all its
//! files) and `archive_failed` (`{"what": "archive"|"restore", "error"}`).

mod deletes;
mod jobs;
mod location;
mod moves;
mod reader;
mod recordings;
mod requests;
mod settings;

use crate::index::{self, Entry, ObjectPlace};
use crate::server::LibraryServer;
use deletes::{Elsewhere, Owing};
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Place, PutAs, Trouble, sign_in_refused, trouble};
use idn_storage::Storage;
use jobs::{JobError, Jobs};
use location::LocationBucket;
use reader::Staging;
pub use reader::{ArchivedSource, Reader};
pub(crate) use requests::request;
use serde_json::{Value, json};
pub use settings::ArchiveSettings;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What a call that needs an archived item's file here is refused with (then why).
pub const ARCHIVED: &str = "archived";
/// What a read of an archived item says while the bucket doesn't answer (then why).
pub const BUCKET_UNREACHABLE: &str = "bucket unreachable";
/// What a read that brought an archived item back by itself is answered while it comes
/// back: `restoring: DONE of TOTAL bytes …` ([`restoring_progress`]). Ask again shortly.
pub const RESTORING: &str = "restoring";
/// Where the archive keeps its files in the library's [`crate::META_DIR`]: copies being fetched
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
    /// [`Place::put`] for a job: within the speed limit, where the bucket has one, and given
    /// up when `go_on` says no (asked while it waits for the limit too).
    fn send(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        go_on: &dyn Fn() -> bool,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.put(path, from, with, &mut |done, size| {
            go_on() && moved(done, size)
        })
    }
    /// [`Place::fetch`] for a job, as [`Bucket::send`].
    fn bring(
        &self,
        path: &str,
        to: &Path,
        go_on: &dyn Fn() -> bool,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        self.fetch(path, to, &mut |done, size| go_on() && moved(done, size))
    }
}

/// Whether `e` is the disk here being full, or not to be written: nothing of the bucket's.
/// (Taken for a bucket not answering, a restore was tried for ever, and held up those behind
/// it.)
pub(crate) fn no_room(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::StorageFull
            | io::ErrorKind::QuotaExceeded
            | io::ErrorKind::ReadOnlyFilesystem
    )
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
            !no_room(e)
                && e.kind() != io::ErrorKind::InvalidData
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
// The library's archive state.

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
            j.last_error = None;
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
                    .spawn(move || {
                        crate::server::kept_running("archive", &stop, || {
                            jobs::worker(weak.clone(), stop.clone());
                        });
                    })
                    .map_err(|e| e.to_string())?,
            );
        }
        Ok(())
    }

    /// Settings of an archive that were refused, for `why`: the status's `last_error`, until
    /// an archive is set.
    pub fn archive_refused(&self, why: &str) {
        self.archive.jobs.lock_ok().last_error = Some(format!("the archive's settings: {why}"));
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

    /// The archived recordings: each one's folder in the library, and the paths in it of its
    /// files whose bytes are in the bucket (its sound files).
    pub fn archived_recordings(&self) -> Vec<(String, Vec<String>)> {
        self.index
            .lock_ok()
            .items()
            .filter(|e| e.kind == crate::recording::KIND)
            .filter_map(|e| {
                let a = e.archived.as_ref()?;
                let files = a.files.iter().map(|f| f.file.clone()).collect();
                Some((e.path.clone(), files))
            })
            .collect()
    }

    /// Whether item `id` is archived.
    pub fn is_archived(&self, id: &str) -> bool {
        self.index
            .lock_ok()
            .get(id)
            .is_some_and(|e| e.archived.is_some())
    }

    /// What is in use that the index alone doesn't say ([`Busy`]), taken before the index
    /// is held.
    pub(crate) fn busy(&self) -> Busy {
        Busy {
            arriving: self.replacing(),
            edits: self.edit_holds(),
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
}

#[cfg(test)]
mod tests;
