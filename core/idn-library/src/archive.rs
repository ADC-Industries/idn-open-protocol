//! The library's archive tier (idn-extensions.md §E.12.11): items' bytes in a bucket, beside
//! the library's folder or in place of it. An item is in one of three places
//! ([`crate::Item::cloud`]): only here (`local`), here and in the bucket, the same bytes
//! (`both`), or only in the bucket (`cloud`, archived): its entry stays then (its size and
//! SHA-256 as they were) with its small files (thumbnail, preview copy, the prober's facts).
//!
//! - **The store**: a folder in one of the machine's storage locations ([`idn_storage`]):
//!   a folder, an S3-compatible store, an SMB share, a Google Drive, whatever it is, the
//!   files kept there as plain files under their paths. It is opened on the archive's
//!   threads, not as the library opens; until it answers (or is set up) the archive waits as
//!   for any bucket that doesn't answer. The location's health and its speed limit are the
//!   ones every other use of it shares.
//! - **Where**: the object's key is `LIBRARY/FOLDER/NAME (ID-RANDOM).EXT` (the item's path
//!   in the library when it was sent, its id, and 8 hex digits of the job's own), the
//!   file as it is: the bucket is readable without IDN. Each time an item is sent it gets a
//!   key of its own: nothing is sent over an object, an old one is never read for a new one,
//!   and two libraries with the same item (one restored from the other's copy) never send
//!   under one key. The key is kept with the item: a move in the library leaves the object
//!   where it is. A recording's sound files go each under `LIBRARY/PATH (ID-RANDOM)/FILE`.
//! - **What is asked**: a copy sent, the file kept ([`LibraryServer::archive_copy`]); the item
//!   left only in the bucket ([`LibraryServer::archive`]), with nothing sent when its copy is
//!   there; brought back, its object kept or not ([`LibraryServer::archive_restore`]); its copy
//!   let go of ([`LibraryServer::archive_forget_copy`]). Of a recording (a folder of tracks) its
//!   sound files move; its manifest, markers, waveforms, edit lists and other small files stay,
//!   so it still lists and draws. Never an item of an indexed folder.
//! - **By itself**: the rules, all off by default (`rules`): copies of what came in, items not
//!   read for days archived, room made on a full disk of items that have their copy.
//!   Always: a recording's markers, manifest, edit lists and mix versions sent again after they
//!   changed, its sound being in the bucket (`moves::small`).
//! - **The jobs** (`jobs`, `moves`): two queues and two threads, one bringing back, one sending
//!   and removing. A restore never waits for an upload, which rests meanwhile and goes on from
//!   what it has. A bucket that doesn't answer is waited for (back-off; no longer than until its
//!   location is put right) and said in the status.
//! - **Safely**: the file's SHA-256 is worked out again and checked against the index's
//!   before it is sent, and what the bucket has is checked after, by its content where the
//!   store can ([`index::Archived::verified`] says how). A file is removed at one place in the
//!   code, in a job that has just compared it with what was sent and looked at its object, and
//!   never one that is pinned, held, read lately or having new bytes come in: those are asked
//!   with everything held still that could change the answer, so a hold given a moment before
//!   keeps the file ([`LibraryServer::hold`], `holds`).
//! - **An old copy never passes for the current one**: a copy counts only while the item has the
//!   bytes that were sent. Every way an item gets others takes the copy from it in the same step.
//!   A file that has only another time is read first, and keeps its copy when it has the bytes
//!   that were sent.
//! - **The copy of a changed file is kept for the trash's days**: a file may have changed by
//!   damage or by mistake, and its copy be the only good one. It is a version of the item then
//!   ([`index::Replaced::in_store`]), listed with the others and given back as they are
//!   ([`LibraryServer::replaced_restore`]); its object is deleted once the version's days are up.
//!   The item's new bytes go under a key of their own, never over it. (A file replaced through
//!   the library, its old bytes kept in the trash here: the copy goes at once.)
//!   A file gone from its folder while its disk is there leaves the item only in the bucket; the
//!   item's own file put back at its place puts it in both again.
//! - **Reading**: a play link or a ranged read of an archived item streams from the bucket
//!   through the library, ranges of at most [`crate::proxy::CHUNK`] fetched as asked with a small
//!   cache read ahead ([`ArchivedSource`]). A fetch over the file channel (a recording's
//!   track fetched: the recording opened) brings the item back by itself
//!   ([`ArchiveSettings::restore_on_open`]): it is answered [`RESTORING`] with how far it
//!   is until it is back; with that off, it is served from a copy fetched first (a slower
//!   start). What needs the file itself (a replace, a merge, a desk playing it from the
//!   folder: [`LibraryServer::local_path`]) is refused with [`ARCHIVED`] until it is
//!   restored.
//! - **Deletes**: an archived item deleted goes into the trash as any item (no file to
//!   move); once its days there are up it leaves the trash and its object is noted, in one
//!   write, then deleted: a restore comes before that or is refused. An object needed no more
//!   is noted in the index with the place it is in, in the write that lets go of it, and deleted
//!   there: also after a restart, and once the archive is kept in another location. A delete the
//!   bucket refuses (versions kept, a locked object) is tried [`ArchiveSettings::delete_tries`]
//!   times, counted and said once, then left. The object of an item taken from a copy of a
//!   library ([`index::Archived::from_copy`]) is never deleted: the library the copy was made of
//!   may still have its item there; until this one takes them over
//!   ([`LibraryServer::archive_take_over`]).
//!
//! **What a program that ended half-way through leaves**, and what the next start makes of it
//! (the queue itself isn't kept):
//! - an upload: the object, or its parts, noted before the first byte was sent: deleted, as the
//!   item doesn't name them;
//! - a copy or an archive written in the index: done; a file still at its place is the item's own
//!   by its bytes, so the item is in both places;
//! - a restore: the part fetched, beside the library: gone on from when it is asked for again,
//!   removed after a day;
//! - a file put back, the index not written: the item's own at its place, as above.
//!
//! Events on the changes feed: `copied`, `archived`, `restored` and `copy_forgotten` (the item's
//! entry changed), `archive_progress`, `restore_progress` (`{"done", "total"}`, a recording's over
//! all its files) and `archive_failed` (`{"what": "copy"|"archive"|"restore", "error", "code"}`,
//! one of [`FAILED_CODES`]).

mod deletes;
mod holds;
mod jobs;
mod location;
mod moves;
mod reader;
mod recordings;
mod requests;
mod rules;
mod settings;

use crate::index::{self, Entry, ObjectPlace};
use crate::server::LibraryServer;
use deletes::{Elsewhere, Owing};
pub use holds::{HOLD_KEPT, Hold};
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Found, Place, PutAs, Sent, Trouble, sign_in_refused, trouble};
use idn_storage::Storage;
pub use jobs::FAILED_CODES;
use jobs::{JobError, Jobs, Lane, Way};
use location::LocationBucket;
pub use reader::{ArchivedSource, Reader};
use reader::{StagedChecked, Staging};
pub(crate) use recordings::sound_files;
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
    /// [`Place::check_kept`] for a job, as [`Bucket::send`].
    fn check(&self, path: &str, sent: &Sent<'_>, go_on: &dyn Fn() -> bool) -> io::Result<Found> {
        self.check_kept(path, sent, &mut |_| go_on())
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

/// The most items whose last read is kept (the oldest let go first).
const READS_KEPT: usize = 4096;

/// Item `id`'s files read now, in `reads` ([`Archive::reads`]).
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
    /// Its two threads: of the uploads, and of the restores.
    pub(crate) worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(crate) restorer: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(crate) listened: crate::listened::Log,
    /// The items whose files programs use from their paths.
    pub(crate) holds: Arc<holds::Holds>,
    /// When each item's file, or a recording's files, were last read here (fetched, played
    /// by a link or in a browser): one read lately is played, followed, or a mix of it being
    /// exported, and is not archived meanwhile. Shared with the browser's playing
    /// ([`crate::play`]), which notes its reads itself.
    pub(crate) reads: Arc<Mutex<BTreeMap<String, Instant>>>,
    /// The copies being fetched to be served over the file channel, by their files here
    /// ([`LibraryServer::staged`]).
    staging: Mutex<BTreeMap<PathBuf, Staging>>,
    /// Those copies found to be their items', as they were left since: not read again at each
    /// use.
    staged_checked: Mutex<BTreeMap<PathBuf, StagedChecked>>,
    /// The machine's storage locations, once the archive was set to one of them.
    storage: Mutex<Option<Arc<Storage>>>,
    /// The places it was kept in before where objects still wait to be deleted.
    elsewhere: Mutex<BTreeMap<ObjectPlace, Elsewhere>>,
    /// How the places where objects wait to be deleted did when last asked (said once).
    owing: Mutex<BTreeMap<ObjectPlace, Owing>>,
    /// Recordings' files with the names and sizes of their sound in the bucket, read to have
    /// other bytes: not read again until one changes.
    other_sound: Mutex<BTreeMap<String, index::SoundBack>>,
}

impl Archive {
    pub(crate) fn new() -> Archive {
        Archive {
            set: Mutex::new(None),
            reader: Arc::new(Reader::new()),
            jobs: Mutex::new(Jobs::default()),
            worker: Mutex::new(None),
            restorer: Mutex::new(None),
            listened: crate::listened::Log::default(),
            holds: Arc::default(),
            reads: Arc::new(Mutex::new(BTreeMap::new())),
            staging: Mutex::new(BTreeMap::new()),
            staged_checked: Mutex::new(BTreeMap::new()),
            storage: Mutex::new(None),
            elsewhere: Mutex::new(BTreeMap::new()),
            owing: Mutex::new(BTreeMap::new()),
            other_sound: Mutex::new(BTreeMap::new()),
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

    /// The jobs under way stopped (the library closing).
    pub(crate) fn stop_job(&self) {
        let mut j = self.jobs.lock_ok();
        j.up.stop_for_good();
        j.down.stop_for_good();
    }

    /// The jobs under way stopped and the store let go of (the library closing): what its
    /// location runs for it ends, and the location is no longer in use by it.
    pub(crate) fn halt(&self) {
        self.stop_job();
        if let Some(b) = self.reader.bucket() {
            b.halt();
        }
        self.leave_elsewhere();
    }

    /// Item `id`'s files read now.
    pub(crate) fn note_read(&self, id: &str) {
        note_read_in(&self.reads, id);
    }

    /// How long ago item `id`'s files were last read here (`None`: not since the
    /// library opened).
    pub(crate) fn read_ago(&self, id: &str) -> Option<Duration> {
        self.reads.lock_ok().get(id).map(Instant::elapsed)
    }

    /// How long an item, or a `recording`, counts as read after a read of it.
    pub(crate) fn idle(&self, recording: bool) -> Duration {
        let set = self.set.lock_ok();
        let (item, rec) = set
            .as_ref()
            .map_or((Duration::from_secs(60), Duration::from_secs(600)), |s| {
                (s.drop_idle, s.recording_idle)
            });
        if recording { rec } else { item }
    }

    /// The items held by a program, or read lately ([`idle`](Self::idle)).
    fn used_now(&self, ix: &index::Index) -> BTreeSet<String> {
        let mut used = self.holds.items();
        let (item, rec) = (self.idle(false), self.idle(true));
        for (id, at) in self.reads.lock_ok().iter() {
            let recording = ix.get(id).is_some_and(|e| e.kind == crate::recording::KIND);
            let idle = if recording { rec } else { item };
            if at.elapsed() < idle {
                used.insert(id.clone());
            }
        }
        used
    }
}

/// What is said of `n` items in both places whose files here are gone.
fn files_gone_text(n: u64) -> String {
    let (items, are) = if n == 1 {
        ("item", "is")
    } else {
        ("items", "are")
    };
    format!(
        "the files of {n} {items} that had a copy in the cloud are gone from the library's folder: \
         the {items} {are} only in the cloud now"
    )
}

/// The bytes archived item `e` has in the bucket: a recording's sound files', else its
/// own.
pub(crate) fn bucket_bytes(e: &Entry) -> u64 {
    e.archived.as_ref().map_or(e.size, |a| a.bytes(e.size))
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
    /// waited for, and one changed later is followed. The archive's work runs on threads of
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
        let held = {
            let mut ix = self.index.lock_ok();
            ix.archive_place = Some(place.clone());
            if ix.place_unneeded(&place) {
                self.saved(&ix);
            }
            ix.uploads_held
        };
        {
            let mut j = self.archive.jobs.lock_ok();
            j.uploads_held = held;
            j.cleared_at = None;
            j.wait_until = None;
            j.backoff = Duration::ZERO;
            // (Of the bucket before.)
            j.sending.clear();
            j.last_error = None;
            // (The rule's first look a while after: not at every start.)
            j.rule_at.get_or_insert_with(Instant::now);
        }
        for (thread, name, way) in [
            (&self.archive.worker, "idn-library-archive", Way::Up),
            (&self.archive.restorer, "idn-library-restore", Way::Down),
        ] {
            let mut w = thread.lock_ok();
            if w.is_some() {
                continue;
            }
            let weak = Arc::downgrade(self);
            let stop = self.work.stop.clone();
            let work = move || {
                crate::server::kept_running("archive", &stop, || {
                    jobs::worker(weak.clone(), stop.clone(), way);
                });
            };
            let made = std::thread::Builder::new().name(name.into()).spawn(work);
            *w = Some(made.map_err(|e| e.to_string())?);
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
    /// "archived_bytes", "totals", "queued", "running", "up", "down", "uploads_held",
    /// "waiting_s", "last_error", "delete_failed", "delete_waiting", "problems"}` (`location`:
    /// the storage location's id, `null` with no archive;
    /// `location_state`: its health's state on this machine, `ok`, `failing` and so on, or
    /// `not_here` until the machine has it: waited for;
    /// `up`, `down`: the copies and archives, and the restores, each `{"queued", "running":
    /// {"id", "what", "done", "total"}}`; `queued`, `running`: of both, the restore under way
    /// where there is one; `uploads_held`: nothing is sent
    /// ([`archive_hold_uploads`](Self::archive_hold_uploads)); `waiting_s`: the bucket didn't
    /// answer, jobs wait this long yet; `delete_waiting`: objects no longer needed, still to be
    /// deleted where they are; `problems`: what is wrong, each `{"problem", "level", "text"}`:
    /// `files_gone` with how many `items` were found with their file here gone and a copy in
    /// the bucket since the library opened).
    pub fn archive_status(&self) -> Value {
        let ix = self.index.lock_ok();
        self.archive_status_of(&ix)
    }

    /// [`archive_status`](Self::archive_status) with the index held.
    pub(crate) fn archive_status_of(&self, ix: &index::Index) -> Value {
        let t = &ix.totals;
        let checked_only = self
            .archive
            .set
            .lock_ok()
            .as_ref()
            .is_none_or(|s| s.drop_needs_content_check);
        let kept: u64 = self
            .archive
            .used_now(ix)
            .iter()
            .map(|id| ix.droppable(id, checked_only))
            .sum();
        let droppable = t.checked + if checked_only { 0 } else { t.by_size };
        let totals = json!({"local": t.local.to_json(), "both": t.both.to_json(),
            "cloud": t.cloud.to_json(), "droppable_bytes": droppable.saturating_sub(kept)});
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
        let running = |l: &Lane| {
            l.running.as_ref().map(|r| {
                let (done, total) = l.progress.unwrap_or((0, 0));
                json!({"id": r.id, "what": r.what.as_str(), "done": done, "total": total})
            })
        };
        let of = |l: &Lane| json!({"queued": l.queue.len(), "running": running(l)});
        let (location, folder) = at.unzip();
        let mut problems = Vec::new();
        if ix.files_gone > 0 {
            problems.push(json!({"problem": "files_gone", "level": "warning",
                "items": ix.files_gone, "text": files_gone_text(ix.files_gone)}));
        }
        json!({"location": location, "folder": folder, "location_state": state,
            "archived_items": t.cloud.items, "archived_bytes": t.cloud.bytes,
            "totals": totals, "queued": j.queued(),
            "running": running(&j.down).or_else(|| running(&j.up)),
            "up": of(&j.up), "down": of(&j.down), "uploads_held": ix.uploads_held,
            "waiting_s": waiting, "last_error": j.last_error,
            "delete_failed": j.delete_failed, "delete_waiting": ix.unneeded.len(),
            "problems": problems})
    }

    /// The places of the archived items, as a copy's filter rules (rclone's): an
    /// archived item has no file here, and a restore of the library leaves a copy's
    /// older file for it where it is (a recording: its whole folder).
    pub fn archived_places(&self) -> Vec<String> {
        self.places_of(|_| true)
    }

    /// Of [`archived_places`](Self::archived_places), those of items taken from a copy of the
    /// library that this one has sent nothing for since
    /// ([`Archived::from_copy`](index::Archived::from_copy)): a restore that still owes the
    /// file of one brings the item's own bytes.
    pub fn archived_from_copy(&self) -> Vec<String> {
        self.places_of(|a| a.from_copy)
    }

    fn places_of(&self, which: impl Fn(&index::Archived) -> bool) -> Vec<String> {
        let mut out: Vec<String> = self
            .index
            .lock_ok()
            .items()
            .filter(|e| e.archived.as_ref().is_some_and(&which))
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

    /// Those of `there` (the recordings only in the bucket whose sound files seem to be back,
    /// [`index::Index::sound_there`]) whose files have the bytes in the bucket, each read whole
    /// with the index let go, at the background's rate.
    pub(crate) fn read_sound(&self, there: Vec<index::SoundBack>) -> Vec<index::SoundBack> {
        let mut own = Vec::new();
        for x in there {
            if self.archive.other_sound.lock_ok().get(&x.id) == Some(&x) {
                continue;
            }
            // (`None`: one can't be read now.)
            let same = x.files.iter().try_fold(true, |same, f| {
                if !same {
                    return Some(false);
                }
                let at = x.dir.join(&f.file);
                let sha = index::sha256_of_until(&at, crate::server::HASH_RATE, &self.work.stop);
                let sha = sha.ok()?;
                index::is_as_kept(&at, f).then(|| sha.eq_ignore_ascii_case(&f.sha256))
            });
            match same {
                Some(true) => own.push(x),
                Some(false) => {
                    let mut other = self.archive.other_sound.lock_ok();
                    other.insert(x.id.clone(), x);
                }
                None => {}
            }
        }
        own
    }

    /// Says once that items' files are gone from the folder and the items only in the bucket
    /// now, when `ix` found more of them than `was` ([`index::Index::files_gone`]): in the log
    /// here, and in the archive's status (`problems`).
    pub(crate) fn say_files_gone(&self, ix: &index::Index, was: u64) {
        let n = ix.files_gone.saturating_sub(was);
        if n > 0 {
            idn_open_protocol::log::log(&format!("library: {}", files_gone_text(n)));
        }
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
