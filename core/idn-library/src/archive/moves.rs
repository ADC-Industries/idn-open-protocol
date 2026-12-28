//! One job done: an item's files sent to the bucket, or known to be there, and gone from the
//! folder; or brought back. An item's own file is moved as a recording's sound files are: a
//! list of one file, its path in the item "" and its object's key the item's.
//!
//! A file here is removed at one place only ([`LibraryServer::remove_files`]), in the job that
//! has just compared it with what was sent and looked at its object, and with everything that
//! may want it held still ([`LibraryServer::held_still`]).

use super::jobs::{Ask, Way, What};
use super::{
    ARCHIVE_DIR, ArchiveSettings, Bucket, Busy, JobError, no_room, object_type, recordings, said,
};
use crate::META_DIR;
use crate::index::{
    self, Archived, ArchivedFile, BY_SIZE, Entry, ObjectPlace, is_as_kept, object_key, objects_of,
};
use crate::recording as rec;
use crate::server::{KEEP_FREE, LibraryServer};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Found, PutAs, Sent};
use serde_json::{Value, json};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod small;

/// The most keys looked at for one nothing is under; the next is taken without a look. (Each
/// has its own random part: a store that says something is there every time is wrong.)
const KEYS_LOOKED_AT: usize = 20;

/// What a job fails with while the index can't be written.
pub(super) const NOT_WRITTEN: &str =
    "the library's index couldn't be written (the log says why): not archived";

/// How often a job's progress is told on the feed, at most.
const PROGRESS_EVERY: Duration = Duration::from_secs(2);

/// The files of an item that go to the bucket when it is archived (its file or folder:
/// `root`), by their paths in it: its own (""), or a `recording`'s sound files.
fn files_to_send(root: &Path, recording: bool) -> Vec<String> {
    if recording {
        let sound = recordings::sound_files(root);
        sound.into_iter().map(|(f, _)| f).collect()
    } else {
        vec![String::new()]
    }
}

/// The small files of the recording in `dir` that go to the bucket beside its sound
/// ([`rec::kept_file`]), each as it is now; its manifest last, so that a folder put together
/// again is a recording only once the others are in it.
fn small_now(dir: &Path, stop: &AtomicBool) -> Result<Vec<ArchivedFile>, JobError> {
    let mut names: Vec<String> = rec::files(dir).into_iter().map(|(f, _)| f).collect();
    names.retain(|f| rec::kept_file(f));
    names.sort_by_key(|f| f == rec::SESSION);
    if names.last().is_none_or(|f| f != rec::SESSION) {
        return Err(JobError::failed("the recording's manifest isn't there"));
    }
    names
        .into_iter()
        .map(|file| small_file(dir, file, stop))
        .collect()
}

/// Small file `file` of the recording in `dir` as it is now.
fn small_file(dir: &Path, file: String, stop: &AtomicBool) -> Result<ArchivedFile, JobError> {
    let at = dir.join(&file);
    let m = std::fs::metadata(&at).map_err(|e| failed(&file, e))?;
    let sha256 = index::sha256_of_until(&at, 0, stop).map_err(|e| failed(&file, e))?;
    Ok(ArchivedFile {
        file,
        size: m.len(),
        mtime: index::mtime_of(&m),
        sha256,
    })
}

/// File `file` of an item here, its file or folder at `root` ("": the item's own).
fn file_at(root: &Path, file: &str) -> PathBuf {
    if file.is_empty() {
        root.to_owned()
    } else {
        root.join(file)
    }
}

/// A job that can't be done for file `file` of its item (named where it is one of a
/// recording's).
fn failed(file: &str, why: impl fmt::Display) -> JobError {
    if file.is_empty() {
        JobError::failed(why)
    } else {
        JobError::failed(format_args!("{file}: {why}"))
    }
}

/// Files copied beside the places they are to be put at, on another disk than they were fetched
/// to. Those not put there are removed when this goes.
#[derive(Default)]
pub(super) struct Beside(Vec<(PathBuf, PathBuf)>);

impl Beside {
    /// The copies of `files` (each by its path in its item, where it is, and its place), made
    /// with the index let go; none left when one fails, or once `stop` is set.
    pub(super) fn made(
        files: &[(String, PathBuf, PathBuf)],
        stop: &AtomicBool,
    ) -> Result<Beside, JobError> {
        let mut made = Beside::default();
        for (file, from, place) in files {
            let at = crate::merge::beside(place);
            made.0.push((place.clone(), at.clone()));
            let time = std::fs::metadata(from).and_then(|m| m.modified()).ok();
            crate::merge::copy_bytes(from, &at, time, stop).map_err(|e| not_put(file, e, stop))?;
        }
        Ok(made)
    }

    /// The copy for the place `place`.
    fn of(&self, place: &Path) -> Option<&PathBuf> {
        self.0.iter().find(|(p, _)| p == place).map(|(_, at)| at)
    }
}

impl Drop for Beside {
    fn drop(&mut self) {
        for (_, at) in &self.0 {
            let _ = std::fs::remove_file(at);
        }
    }
}

/// A restore whose file `file` couldn't be put at its place, for `e`.
fn not_put(file: &str, e: io::Error, stop: &AtomicBool) -> JobError {
    if stop.load(Ordering::Relaxed) {
        JobError::Fail(Code::Cancelled.why("stopped"))
    } else if no_room(&e) {
        JobError::Fail(Code::NoRoom.why(e))
    } else {
        failed(file, e)
    }
}

/// [`JobError::failed`] with no archive set.
fn no_bucket() -> JobError {
    JobError::Fail(Code::StoreUnreachable.why("no bucket set"))
}

/// How the files of an item were checked, from how each was (`one` after `all` before it):
/// by their size alone when one was.
fn checked_by(all: Option<String>, one: String) -> String {
    match all {
        Some(a) if a == BY_SIZE => a,
        Some(a) if one != BY_SIZE => a,
        _ => one,
    }
}

/// The facts recording `dir` is listed with while its sound is away.
fn facts_kept(dir: &Path, e: &Entry) -> Value {
    let mut facts = rec::listing(dir, e.size, e.mtime);
    if let Some(o) = facts.as_object_mut() {
        o.remove("growing");
    }
    facts
}

/// The refusal to remove a file whose copy could be checked by its size alone.
fn unverified() -> Refusal {
    Code::CopyUnverified.why(
        "only the size of its copy in the bucket could be checked, not its bytes: its file stays \
         (drop_needs_content_check)",
    )
}

/// How a job ends that makes way for restores, to go on later.
fn rests() -> JobError {
    JobError::Fail(Code::Cancelled.why("it makes way for restores, or uploads are held"))
}

/// Where the files of an item are sent.
#[derive(Clone, Copy)]
struct SendTo<'a> {
    key: &'a str,
    bucket: &'a Arc<dyn Bucket>,
    place: &'a ObjectPlace,
    /// Its job began to send them under this key before.
    begun: bool,
    /// They are sent over what the item has there: not deleted when the job fails.
    over: bool,
}

/// How the entry of an item whose files were sent was marked.
enum Marked {
    /// As its job was to.
    Done,
    /// In both places, though its file was to go: why it stays.
    Kept(Refusal),
    /// Not at all: it is another now.
    Changed,
    /// Not at all: the index couldn't be written.
    NotWritten,
}

/// An item in both places looked at, before its file goes.
struct Both {
    want: Entry,
    /// Its file, or a recording's folder.
    root: PathBuf,
    copy: Archived,
}

impl LibraryServer {
    /// Item `id`'s `files` about to be sent under `key` to `place`: noted as objects needed no
    /// more until the item is marked, so that they are deleted when that never comes.
    fn note_sending(
        &self,
        id: &str,
        key: &str,
        files: &[ArchivedFile],
        place: &ObjectPlace,
    ) -> Result<(), JobError> {
        let mut ix = self.index.lock_ok();
        for f in files {
            ix.note_sending(object_key(key, &f.file), place.clone(), id);
        }
        if self.saved_whether(&ix) {
            return Ok(());
        }
        for f in files {
            ix.sent(object_key(key, &f.file), place.clone());
        }
        self.touched(&ix);
        Err(JobError::failed(NOT_WRITTEN))
    }

    /// `files` under `key` not archived after all: the first `sent` of them deleted again. One
    /// that can't be stays noted, to be deleted later; the others are noted no more.
    fn take_back(
        &self,
        bucket: &Arc<dyn Bucket>,
        key: &str,
        files: &[ArchivedFile],
        sent: usize,
        place: &ObjectPlace,
    ) {
        let mut gone = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let k = object_key(key, &f.file);
            let done = if i < sent {
                bucket.remove(&k)
            } else {
                // (What is there of it in parts.)
                bucket.forget_put(&k);
                Ok(())
            };
            match done {
                Ok(()) => gone.push(k),
                Err(e) => idn_open_protocol::log::log(&format!(
                    "library: {k}: sent for an item not archived, not deleted from the bucket now: {}",
                    said(&e)
                )),
            }
        }
        let mut ix = self.index.lock_ok();
        for k in gone {
            ix.sent(k, place.clone());
        }
        self.saved(&ix);
    }

    /// The job under way's progress: kept for the status and an open's answer, and told
    /// on the feed at most every [`PROGRESS_EVERY`] (`told`: when last) and at its end.
    fn progress(&self, way: Way, id: &str, done: u64, total: u64, told: &mut Instant) {
        self.archive.jobs.lock_ok().lane_mut(way).progress = Some((done, total));
        let kind = match way {
            Way::Up => "archive_progress",
            Way::Down => "restore_progress",
        };
        if told.elapsed() >= PROGRESS_EVERY || done == total {
            *told = Instant::now();
            self.tell_event(kind, id, json!({"done": done, "total": total}));
        }
    }

    /// Archives item `id` now (on the archive's thread). One in both places has its file
    /// compared with what was sent and its object looked at, and its file removed; any other is
    /// sent first ([`archive_to`](Self::archive_to)).
    pub(crate) fn archive_one(&self, id: &str, stop: &AtomicBool) -> Result<(), JobError> {
        self.to_bucket(id, false, stop)
    }

    /// Sends a copy of item `id` to the bucket now; its file stays. Done already for one in both
    /// places.
    pub(crate) fn copy_one(&self, id: &str, stop: &AtomicBool) -> Result<(), JobError> {
        self.to_bucket(id, true, stop)
    }

    /// [`archive_one`](Self::archive_one), or with `keep` [`copy_one`](Self::copy_one). The key
    /// it was sent under is kept for the next try only when the bucket didn't answer, or when
    /// the job made way for restores.
    fn to_bucket(&self, id: &str, keep: bool, stop: &AtomicBool) -> Result<(), JobError> {
        let bucket = self.archive.reader.bucket().ok_or_else(no_bucket)?;
        let r = self.dropped(id, keep, &bucket, stop).and_then(|done| {
            if done {
                Ok(())
            } else {
                self.archive_to(id, keep, &bucket, stop)
            }
        });
        let mut j = self.archive.jobs.lock_ok();
        // (Another bucket set meanwhile: what may be in the one before says nothing of it.)
        let same = self
            .archive
            .reader
            .bucket()
            .is_some_and(|b| Arc::ptr_eq(&b, &bucket));
        let goes_on = j.up.paused || matches!(r, Err(JobError::Wait(_)));
        if r.is_ok() || !same || !goes_on {
            j.sending.remove(id);
        }
        j.up.sends = false;
        drop(j);
        r
    }

    /// Item `id`, when it is in both places, given what its job asks for with no upload: with
    /// `keep` nothing, else its file removed. `false`: it isn't in both places, or not any more
    /// (its file has changed since it was sent, or its object is gone or another), and is to be
    /// sent; its file is where it was.
    ///
    /// Nothing is removed on what the index says alone. The file is compared with what was sent
    /// (its size and time; its SHA-256 worked out again where these differ, and always with
    /// [`ArchiveSettings::verify_before_drop`]), the object looked at in the bucket (its size,
    /// and its bytes with [`ArchiveSettings::drop_needs_content_check`]), and only then, with
    /// nothing using the file ([`keeps_file`](Self::keeps_file)), it goes.
    fn dropped(
        &self,
        id: &str,
        keep: bool,
        bucket: &Arc<dyn Bucket>,
        stop: &AtomicBool,
    ) -> Result<bool, JobError> {
        let set = self.archive.set.lock_ok().clone().ok_or_else(no_bucket)?;
        let both = self.held_still(|busy| -> Result<Option<Both>, JobError> {
            let ix = self.index.lock_ok();
            let e = ix
                .get(id)
                .ok_or_else(|| JobError::failed("no such item"))?
                .clone();
            let Some(copy) = e.copy.clone().filter(|_| !keep) else {
                return Ok(None);
            };
            if let Some(why) = self.keeps_file(&ix, &e, busy) {
                return Err(JobError::Fail(why));
            }
            let root = ix
                .full(&e.path)
                .ok_or_else(|| JobError::failed("no such folder"))?;
            Ok(Some(Both {
                want: e,
                root,
                copy,
            }))
        })?;
        let Some(both) = both else {
            // (With `keep`, one that has its copy already is done.)
            let ix = self.index.lock_ok();
            return Ok(keep && ix.get(id).is_some_and(|e| e.copy.is_some()));
        };
        let Some(seen) = self.still_as_sent(&both, &set, stop)? else {
            return Ok(false);
        };
        let Some(verified) = self.objects_are_right(&both, &set, bucket, stop)? else {
            return Ok(false);
        };
        self.drop_file(&both, &seen, verified)?;
        Ok(true)
    }

    /// The files of `both`, each as it is now, when they are what was sent; `None`: they
    /// aren't, and the item is only here from now on (its copy kept as a version). A file
    /// that isn't there, or whose disk isn't, says nothing of the copy: the job fails, and the
    /// copy stays.
    fn still_as_sent(
        &self,
        both: &Both,
        set: &ArchiveSettings,
        stop: &AtomicBool,
    ) -> Result<Option<Vec<ArchivedFile>>, JobError> {
        let Both { want, root, copy } = both;
        let recording = want.kind == rec::KIND;
        let there = || self.index.lock_ok().copys_disk_is_there(want);
        there().map_err(JobError::Fail)?;
        let mut names = files_to_send(root, recording);
        let mut sent: Vec<String> = copy.files.iter().map(|f| f.file.clone()).collect();
        names.sort();
        sent.sort();
        // (A disk mounted in the library that went away since leaves its folder empty: the sound
        // that was on it was taken for deleted, and the only copy let go of.)
        there().map_err(JobError::Fail)?;
        if sent.iter().any(|f| !names.contains(f)) {
            return Err(JobError::Fail(Code::Busy.why(
                "some of its sound files aren't in its folder now: its copy stays (the library's \
                 next look says whether they are gone)",
            )));
        }
        if names != sent {
            self.changed_since(want, None);
            return Ok(None);
        }
        let mut seen = Vec::new();
        for f in &copy.files {
            let at = file_at(root, &f.file);
            let m = std::fs::metadata(&at).map_err(|e| failed(&f.file, e))?;
            let now = (m.len(), index::mtime_of(&m));
            let as_sent = now == (f.size, f.mtime);
            // (An item's file never read at its place is known by its size and time alone.)
            let known = recording || (want.sha_here && !want.unsettled);
            if set.verify_before_drop || !as_sent || !known {
                let sha = index::sha256_of_until(&at, crate::server::HASH_RATE, stop)
                    .map_err(|e| failed(&f.file, e))?;
                if !sha.eq_ignore_ascii_case(&f.sha256) {
                    if as_sent {
                        // (A disk that has gone bad reads so too: the copy may be the only
                        // good one, so neither is let go of.)
                        return Err(JobError::Fail(Code::CopyDiffers.why(
                            "its file has other bytes than were sent, though the same size and \
                             time: neither it nor its copy is removed (the library's check says \
                             which files differ)",
                        )));
                    }
                    self.changed_since(want, (!recording).then_some((now, sha)));
                    return Ok(None);
                }
            }
            let (size, mtime) = now;
            seen.push(ArchivedFile {
                size,
                mtime,
                ..f.clone()
            });
        }
        Ok(Some(seen))
    }

    /// Item `want`, in both places by the index, has other bytes here than were sent: only here
    /// from now on, with its file as it is (`file`: its size and time, and its SHA-256), the
    /// copy kept as a version of it.
    fn changed_since(&self, want: &Entry, file: Option<((u64, u64), String)>) {
        // (The look finds a changed file by itself, and says so as for any.)
        self.rescan();
        let mut ix = self.index.lock_ok();
        let key = want.copy.as_ref().map(|c| c.key.as_str());
        if let Some((at, sha)) = file {
            ix.set_sha(&want.id, at, sha);
        }
        let still = ix
            .get(&want.id)
            .is_some_and(|e| e.copy.as_ref().map(|c| c.key.as_str()) == key);
        if still && ix.copy_of_before(&want.id) {
            ix.note("changed", &want.id);
        }
        self.saved(&ix);
    }

    /// How the objects of `both` were checked now, when they are what was sent: there, of the
    /// right size, and of the right bytes where that can be told. `None`: one isn't, and the
    /// item is only here from now on, said as a failure ([`Code::CopyMissing`],
    /// [`Code::CopyDiffers`]).
    fn objects_are_right(
        &self,
        both: &Both,
        set: &ArchiveSettings,
        bucket: &Arc<dyn Bucket>,
        stop: &AtomicBool,
    ) -> Result<Option<String>, JobError> {
        let Both { want, root, copy } = both;
        let mut by = None;
        for f in &copy.files {
            let key = object_key(&copy.key, &f.file);
            let one = if set.drop_needs_content_check {
                self.look_at(bucket, &key, &file_at(root, &f.file), f, stop)
            } else {
                // (By its size alone, as asked: how it was checked once sent stays said.)
                bucket.size(&key).map(|n| match n {
                    None => Found::NotThere,
                    Some(n) if n == f.size => Found::Same(copy.verified.clone()),
                    Some(_) => Found::Differs,
                })
            };
            let bad = match one.map_err(|e| JobError::of(&e))? {
                Found::Same(how) => {
                    by = Some(checked_by(by, how));
                    continue;
                }
                Found::SameSize => {
                    by = Some(BY_SIZE.to_owned());
                    continue;
                }
                Found::NotThere => {
                    Code::CopyMissing.why("its copy isn't in the bucket any more: sent again")
                }
                Found::Differs => Code::CopyDiffers
                    .why("its copy in the bucket isn't what was sent any more: sent again"),
            };
            {
                let mut ix = self.index.lock_ok();
                let same = |e: &Entry| e.copy.as_ref().is_some_and(|c| c.key == copy.key);
                if ix.get(&want.id).is_some_and(same) {
                    ix.forget_copy(&want.id);
                    ix.note("changed", &want.id);
                    self.saved(&ix);
                }
            }
            self.archive
                .jobs
                .lock_ok()
                .has_failed(&want.id, What::Archive, bad.clone());
            self.tell_failed(&want.id, What::Archive, &bad);
            return Ok(None);
        }
        let by = by.unwrap_or_else(|| BY_SIZE.to_owned());
        if set.drop_needs_content_check && by == BY_SIZE {
            return Err(JobError::Fail(unverified()));
        }
        Ok(Some(by))
    }

    /// The object `key` against `f`, whose file is at `at`, as [`Bucket::check`] tells it.
    fn look_at(
        &self,
        bucket: &Arc<dyn Bucket>,
        key: &str,
        at: &Path,
        f: &ArchivedFile,
        stop: &AtomicBool,
    ) -> io::Result<Found> {
        let go_on = || !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed);
        let sent = Sent {
            from: at,
            size: f.size,
            sha256: &f.sha256,
        };
        bucket.check(key, &sent, &go_on)
    }

    /// The file of `both` removed, its files being `seen` a moment ago and its objects checked
    /// (`verified`: how): its entry marked, the index written, then the file removed, all with
    /// what may want the file held still. When the index can't be written the item stays in
    /// both places.
    fn drop_file(
        &self,
        both: &Both,
        seen: &[ArchivedFile],
        verified: String,
    ) -> Result<(), JobError> {
        let Both { want, root, copy } = both;
        self.held_still(|busy| {
            let mut ix = self.index.lock_ok();
            let now = ix.get(&want.id).filter(|e| {
                e.id == want.id
                    && e.path == want.path
                    && e.copy.as_ref().is_some_and(|c| c.key == copy.key)
            });
            let as_seen = seen.iter().all(|f| ix.as_kept(&file_at(root, &f.file), f));
            let Some(was) = now.filter(|_| as_seen).cloned() else {
                return Err(JobError::failed(
                    "it changed while it was looked at: its file stays",
                ));
            };
            if let Some(why) = self.keeps_file(&ix, &was, busy) {
                return Err(JobError::Fail(why));
            }
            let at = idn_common::epoch::secs();
            let mut told = json!({"key": copy.key, "at": at});
            if want.kind == rec::KIND {
                told["files"] = json!(copy.files.len());
            }
            if let Some(e) = ix.items.get_mut(&want.id) {
                if let Some(c) = &mut e.copy {
                    c.verified = verified;
                    if want.kind == rec::KIND {
                        c.facts = facts_kept(root, &was);
                    }
                }
                e.only_in_cloud(at);
                e.rev += 1;
            }
            ix.tell("archived", &want.id, Some(told));
            if !self.saved_whether(&ix) {
                // (A write that failed may still have left the mark on the disk: the next
                // start then finds the file at its place, and the item in both.)
                let rev = was.rev + 1;
                if let Some(e) = ix.items.get_mut(&want.id) {
                    *e = Entry { rev, ..was };
                }
                ix.note("changed", &want.id);
                self.touched(&ix);
                return Err(JobError::failed(NOT_WRITTEN));
            }
            self.remove_files(&ix, &want.id, root, seen);
            Ok(())
        })
    }

    /// `files` of item `id` (its file or folder: `root`), whose bytes are known to be in the
    /// bucket and whose entry says so on the disk, removed. (Called with the index held, and
    /// what may want them held still.)
    fn remove_files(&self, ix: &index::Index, id: &str, root: &Path, files: &[ArchivedFile]) {
        for f in files {
            let at = file_at(root, &f.file);
            let p = at.clone();
            if let Err(e) = ix.reached(&[&at], move || std::fs::remove_file(p)) {
                let file = if f.file.is_empty() {
                    "its file"
                } else {
                    f.file.as_str()
                };
                idn_open_protocol::log::log(&format!(
                    "library: {id}: archived, {file} not removed: {e}"
                ));
            }
        }
    }

    /// Item `id` sent to `bucket`. An item's own file and a
    /// recording's sound files go the same way: each file's SHA-256 worked out, the item's
    /// key claimed ([`claim_key`](Self::claim_key)) and noted
    /// ([`note_sending`](Self::note_sending)), each sent under it and its object checked,
    /// then (all still as they were) the entry marked and written
    /// ([`mark_sent`](Self::mark_sent)), and only then, unless `keep`, the files removed. A
    /// refusal of the bucket takes back what this try sent; the bucket not answering leaves it
    /// for the next try.
    fn archive_to(
        &self,
        id: &str,
        keep: bool,
        bucket: &Arc<dyn Bucket>,
        stop: &AtomicBool,
    ) -> Result<(), JobError> {
        let fail = |m: &str| JobError::failed(m);
        if !self.archive.jobs.lock_ok().may_send() {
            return Err(rests());
        }
        let set = self.archive.set.lock_ok().clone().ok_or_else(no_bucket)?;
        let busy = self.busy();
        // (`root`: the item's file, or the recording's folder.)
        let (root, want) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or_else(|| fail("no such item"))?;
            let ask = if keep { Ask::Copy } else { Ask::Archive };
            if let Some(why) = self.archive_refusal(&ix, e, &busy, ask) {
                return Err(JobError::Fail(why));
            }
            let root = ix.full(&e.path).ok_or_else(|| fail("no such folder"))?;
            (root, e.clone())
        };
        // (Asked for now only to know that the bucket answers, before the files are read
        // through; asked again, and claimed, once they are.)
        self.free_key(&set, &want, &root, bucket.as_ref())?;
        let recording = want.kind == rec::KIND;
        let changed = |what: &str| {
            JobError::Fail(Code::Busy.why(format!(
                "its {what} changed since it was looked at: try again shortly"
            )))
        };
        let mut facts = Value::Null;
        if recording {
            let st = rec::stat(&root).map_err(JobError::failed)?;
            if st != (want.size, want.mtime) {
                return Err(changed("folder"));
            }
            // Its facts as they are with its tracks here: listed so while they are away.
            facts = facts_kept(&root, &want);
        }
        let mut files = Vec::new();
        for file in files_to_send(&root, recording) {
            let at = file_at(&root, &file);
            let m = std::fs::metadata(&at).map_err(|e| failed(&file, e))?;
            let (size, mtime) = (m.len(), index::mtime_of(&m));
            // An item's file as the index has it: its size and time, then its bytes.
            if !recording && (size, mtime) != (want.size, want.mtime) {
                return Err(changed("file"));
            }
            let sha256 = index::sha256_of_until(&at, crate::server::HASH_RATE, stop)
                .map_err(|e| failed(&file, e))?;
            if !recording
                && want
                    .sha256
                    .as_deref()
                    .is_none_or(|s| !s.eq_ignore_ascii_case(&sha256))
            {
                return Err(fail("its file isn't what the index has (another SHA-256)"));
            }
            files.push(ArchivedFile {
                file,
                size,
                mtime,
                sha256,
            });
        }
        if files.is_empty() {
            return Err(fail("a recording with no sound files in its folder"));
        }
        let begun = self.archive.jobs.lock_ok().sending.get(&want.id).cloned();
        let key = self.claim_key(&set, &want, &root, bucket.as_ref())?;
        let place = set.place();
        // (Read now and sent first: a marker set while hours of sound are read or sent is no
        // change to what goes.)
        let small = if recording {
            small_now(&root, stop)?
        } else {
            Vec::new()
        };
        let all: Vec<ArchivedFile> = small.iter().chain(&files).cloned().collect();
        self.note_sending(&want.id, &key, &all, &place)?;
        let to = SendTo {
            key: &key,
            bucket,
            place: &place,
            begun: begun.as_ref() == Some(&key),
            over: false,
        };
        let verified = self.send(&want.id, &root, &all, &to, stop)?;
        let to = Archived {
            key: key.clone(),
            files,
            small,
            facts,
            verified,
            ..Default::default()
        };
        // (All under the index, with what may want the file held still: a look at the folder
        // meanwhile keeps the item as it was.)
        let marked = self.held_still(|busy| self.mark_sent(&want, &root, to, keep, &set, busy));
        match marked {
            Marked::Done => Ok(()),
            Marked::Kept(why) => Err(JobError::Fail(why)),
            Marked::NotWritten => Err(fail(NOT_WRITTEN)),
            Marked::Changed => {
                self.take_back(bucket, &key, &all, all.len(), &place);
                Err(JobError::Fail(Code::Busy.why(if keep {
                    "it changed while it was sent: not copied"
                } else {
                    "it changed while it was sent: not archived"
                })))
            }
        }
    }

    /// The entry of item `want` (its file or folder: `root`), whose files are in the bucket as
    /// `to` says, marked and written: in both places with `keep`, and also when its file is in
    /// use by now or its objects could be checked by their size alone; else archived, and its
    /// files removed.
    fn mark_sent(
        &self,
        want: &Entry,
        root: &Path,
        mut to: Archived,
        keep: bool,
        set: &ArchiveSettings,
        busy: &Busy,
    ) -> Marked {
        let recording = want.kind == rec::KIND;
        let mut ix = self.index.lock_ok();
        let same = ix.get(&want.id).filter(|e| {
            e.id == want.id
                && e.path == want.path
                && e.archived.is_none()
                && e.copy.is_none()
                && if recording {
                    e.kind == rec::KIND
                } else {
                    (e.size, e.mtime, &e.sha256) == (want.size, want.mtime, &want.sha256)
                }
        });
        let as_sent = to
            .files
            .iter()
            .all(|f| is_as_kept(&file_at(root, &f.file), f))
            && files_to_send(root, recording).len() == to.files.len();
        let Some(e) = same.filter(|_| as_sent).cloned() else {
            return Marked::Changed;
        };
        let why = if keep {
            None
        } else if set.drop_needs_content_check && to.verified == BY_SIZE {
            Some(unverified())
        } else {
            self.keeps_file(&ix, &e, busy)
        };
        let stays = keep || why.is_some();
        let (files, objects) = (to.files.clone(), objects_of(&to));
        let (key, place) = (to.key.clone(), set.place());
        to.at = idn_common::epoch::secs();
        let mut told = json!({"key": key, "at": to.at});
        if recording {
            told["files"] = json!(files.len());
        }
        if stays {
            told["verified"] = json!(to.verified);
            to.disk = ix.disk_of_item(&want.path, recording);
        } else if !recording {
            // (Said by its entry.)
            to.files.clear();
        }
        if let Some(e) = ix.items.get_mut(&want.id) {
            *(if stays { &mut e.copy } else { &mut e.archived }) = Some(to);
            e.rev += 1;
        }
        let kind = if stays { "copied" } else { "archived" };
        ix.tell(kind, &want.id, Some(told));
        // (Noted no more in the same write.)
        for k in &objects {
            ix.sent(k.clone(), place.clone());
        }
        if !self.saved_whether(&ix) {
            // (The files stay. The objects too for now, noted to be deleted once the index is
            // written: a write that failed may still have left the mark on the disk.)
            if stays {
                if let Some(e) = ix.items.get_mut(&want.id) {
                    e.copy = None;
                }
                ix.note("changed", &want.id);
            } else {
                ix.back_from_archive(&want.id, want.mtime);
            }
            for k in objects {
                ix.note_sending(k, place.clone(), &want.id);
            }
            self.touched(&ix);
            return Marked::NotWritten;
        }
        if !stays {
            self.remove_files(&ix, &want.id, root, &files);
        }
        why.map_or(Marked::Done, Marked::Kept)
    }

    /// `files` of item `id` (its file or folder: `root`) sent one after the other as `to` says,
    /// the progress told over all of them, each one's object looked at: how they were
    /// checked. A refusal takes back what was sent ([`take_back`](Self::take_back)); a job that
    /// makes way for restores leaves it, and doesn't send again what is there whole.
    fn send(
        &self,
        id: &str,
        root: &Path,
        files: &[ArchivedFile],
        to: &SendTo<'_>,
        stop: &AtomicBool,
    ) -> Result<String, JobError> {
        let SendTo {
            key, bucket, place, ..
        } = *to;
        // (How many of the first `n` are deleted again.)
        let undone = |n: usize| if to.over { 0 } else { n };
        let mut by = None;
        let rested = || self.archive.jobs.lock_ok().up.paused;
        let go_on = || !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed);
        let total: u64 = files.iter().map(|f| f.size).sum();
        let mut told = Instant::now();
        let mut before = 0u64;
        for (i, f) in files.iter().enumerate() {
            let k = object_key(key, &f.file);
            let at = file_at(root, &f.file);
            let with = PutAs {
                modified: None,
                content_type: object_type(&at.to_string_lossy()),
                // (Its hash kept by the store; what was sent before a stop gone on from.)
                check: true,
                ..Default::default()
            };
            // (Sent before the job waited or made way.)
            let there = if to.begun {
                self.look_at(bucket, &k, &at, f, stop)
                    .ok()
                    .filter(|x| matches!(x, Found::Same(_) | Found::SameSize))
            } else {
                None
            };
            let sent = if there.is_some() {
                self.progress(Way::Up, id, before + f.size, total, &mut told);
                Ok(())
            } else {
                bucket.send(&k, &at, with, &go_on, &mut |done, _| {
                    self.progress(Way::Up, id, before + done, total, &mut told);
                    true
                })
            };
            if sent.is_err() && rested() {
                return Err(rests());
            }
            if let Err(e) = sent {
                let e = JobError::of(&e);
                if matches!(e, JobError::Fail(_)) {
                    self.take_back(bucket, key, files, undone(i), place);
                }
                return Err(e);
            }
            let of = |why: &str| {
                if f.file.is_empty() {
                    why.to_owned()
                } else {
                    format!("{why} ({})", f.file)
                }
            };
            let found = match there {
                Some(found) => Ok(found),
                None => self.look_at(bucket, &k, &at, f, stop),
            };
            if found.is_err() && rested() {
                return Err(rests());
            }
            let bad = match found {
                Ok(Found::Same(how)) => {
                    by = Some(checked_by(by, how));
                    None
                }
                Ok(Found::SameSize) => {
                    by = Some(BY_SIZE.to_owned());
                    None
                }
                Ok(Found::NotThere) => {
                    Some(Code::CopyMissing.why(of("the bucket doesn't have what was sent")))
                }
                Ok(Found::Differs) => {
                    Some(Code::CopyDiffers.why(of("the bucket holds something else than was sent")))
                }
                Err(e) => match JobError::of(&e) {
                    JobError::Fail(why) => Some(why),
                    e => return Err(e),
                },
            };
            if let Some(why) = bad {
                self.take_back(bucket, key, files, undone(i + 1), place);
                return Err(JobError::Fail(why));
            }
            before += f.size;
        }
        Ok(by.unwrap_or_else(|| BY_SIZE.to_owned()))
    }

    /// The key item `want` is archived under ([`free_key`](Self::free_key)), claimed for
    /// its job: called just before its first byte is sent.
    pub(super) fn claim_key(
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
        let files = files_to_send(file, recording);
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
            let mut taken = false;
            for f in &files {
                match bucket.size(&object_key(&key, f)) {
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

    /// [`restore_from_cloud`](Self::restore_from_cloud) as the settings say.
    #[cfg(test)]
    pub(crate) fn restore_one(&self, id: &str, stop: &AtomicBool) -> Result<(), JobError> {
        self.restore_from_cloud(id, None, stop)
    }

    /// Brings archived item `id` back now (on the archive's thread), its own file and a
    /// recording's sound files the same way: each fetched beside the library (carried on
    /// from an earlier try), its size and SHA-256 checked, then all put at their places with
    /// their times (a recording's file already there as it was kept is left, and not fetched: an
    /// earlier try put it there). For places on another disk they are copied beside them first,
    /// with the index let go: only renamed while it is held. A recording whose
    /// folder is gone, or has no manifest, gets its small files back too
    /// ([`Archived::small`]; one that is there is newer, and left). With `keep`
    /// (`None`: as [`ArchiveSettings::keep_copy_on_restore`] says) the item is in both places
    /// from then on; else it is no longer archived, and its objects are deleted when they are
    /// this library's to delete ([`index::Index::may_delete_object`]).
    pub(crate) fn restore_from_cloud(
        &self,
        id: &str,
        keep: Option<bool>,
        stop: &AtomicBool,
    ) -> Result<(), JobError> {
        let fail = |m: &str| JobError::failed(m);
        let set = self.archive.set.lock_ok().clone().ok_or_else(no_bucket)?;
        let bucket = self.archive.reader.bucket().ok_or_else(no_bucket)?;
        let keep = keep.unwrap_or(set.keep_copy_on_restore);
        let (want, a, to, elsewhere) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or_else(|| fail("no such item"))?;
            let a = e.archived.clone().ok_or_else(|| fail("not archived"))?;
            let to = ix.full(&e.path).ok_or_else(|| fail("no such folder"))?;
            let disk = ix.disk_of_item(&e.path, e.kind == rec::KIND);
            let elsewhere = disk
                .filter(|d| !d.folder.is_empty())
                .map(|d| self.dir.join(d.folder));
            (e.clone(), a, to, elsewhere)
        };
        let recording = !a.files.is_empty();
        let files = if recording {
            let mut files = a.files.clone();
            if !rec::is_recording(&to) {
                // (Without it the folder is no recording: its tracks would be items of their
                // own, and the recording gone with its objects.)
                if !a.small.iter().any(|f| f.file == rec::SESSION) {
                    return Err(fail(
                        "its manifest is neither in its folder nor in the bucket: left there",
                    ));
                }
                let small = a.small.iter().filter(|f| !to.join(&f.file).exists());
                files.extend(small.cloned());
            }
            files
        } else {
            // (No SHA-256: not known.)
            vec![ArchivedFile {
                file: String::new(),
                size: want.size,
                mtime: want.mtime,
                sha256: want.sha256.clone().unwrap_or_default(),
            }]
        };
        let tmp_root = self
            .dir
            .join(META_DIR)
            .join(ARCHIVE_DIR)
            .join("restore")
            .join(&want.id);
        let name = want.path.rsplit('/').next().unwrap_or(&want.path);
        let tmp_of = |f: &ArchivedFile| {
            tmp_root.join(if f.file.is_empty() {
                name
            } else {
                f.file.as_str()
            })
        };
        // (Less what an earlier try has put at its place. Only a recording's file is known there,
        // by its size and time, in the recording's own folder.)
        let fetched: Vec<ArchivedFile> = files
            .iter()
            .filter(|f| !(recording && is_as_kept(&file_at(&to, &f.file), f)))
            .cloned()
            .collect();
        // (Asked first, less what an earlier try has fetched.)
        let have = |f: &ArchivedFile| {
            let whole = tmp_of(f);
            let mut part = whole.clone().into_os_string();
            part.push(".part");
            [whole, PathBuf::from(part)]
                .iter()
                .filter_map(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .max()
                .unwrap_or(0)
        };
        let owed = fetched.iter().map(|f| f.size.saturating_sub(have(f))).sum();
        self.fits(owed)
            .map_err(|e| JobError::Fail(Code::NoRoom.why(e)))?;
        // (They are fetched on the library's own disk: one mounted in it takes them after.)
        if let Some(at) = elsewhere {
            let need: u64 = files
                .iter()
                .filter(|f| !is_as_kept(&file_at(&to, &f.file), f))
                .map(|f| f.size)
                .sum();
            if let Some(free) = idn_open_protocol::diag::short_of_room(&at, need, KEEP_FREE) {
                return Err(JobError::Fail(Code::NoRoom.why(format_args!(
                    "no room: {} MB free on the disk at {}, {} MB needed (and {} GB kept free)",
                    free / 1_000_000,
                    at.display(),
                    need / 1_000_000,
                    KEEP_FREE / 1_000_000_000
                ))));
            }
        }
        self.fetch_back(&want.id, &a.key, &fetched, &tmp_of, &bucket, stop)?;
        // The item as it is now, its place, and the files not at their places yet. (Moved since
        // it was asked for: its place now.)
        let to_put = |ix: &index::Index| -> Result<(Entry, PathBuf, Vec<ArchivedFile>), JobError> {
            let now = ix.get(&want.id).cloned();
            let now = now.filter(|e| e.archived.as_ref().is_some_and(|x| x.key == a.key));
            let now = now.ok_or_else(|| {
                fail(if recording {
                    "it changed meanwhile (deleted)"
                } else {
                    "it changed meanwhile (moved back, deleted)"
                })
            })?;
            let root = ix.full(&now.path).ok_or_else(|| fail("no such folder"))?;
            // Every place looked at first: one taken by another file stops it all. (Only a
            // recording's file, in the recording's own folder, is known by its size and time.)
            let mut left = Vec::new();
            for f in &files {
                let place = file_at(&root, &f.file);
                if ix.seen(&place).map_err(JobError::failed)?.is_none() {
                    // (At its place when the others were fetched.)
                    if !tmp_of(f).is_file() {
                        return Err(failed(
                            &f.file,
                            "it went from its place meanwhile: try again",
                        ));
                    }
                    left.push(f.clone());
                    continue;
                }
                if (recording && ix.as_kept(&place, f)) || a.small.contains(f) {
                    continue;
                }
                let place = if recording {
                    format!("the place of {} in the recording's folder", f.file)
                } else {
                    "its place in the folder".to_owned()
                };
                return Err(JobError::failed(format_args!(
                    "a file is at {place} now: move that away first"
                )));
            }
            Ok((now, root, left))
        };
        // Those whose place is on another disk copied beside it, with the index let go. (Copied
        // with it held, a long recording held up every request to the library until it was
        // done.)
        let (copied_to, far) = {
            let ix = self.index.lock_ok();
            let (_, root, left) = to_put(&ix)?;
            let mut far = Vec::new();
            for f in &left {
                let (tmp, place) = (tmp_of(f), file_at(&root, &f.file));
                let Some(d) = place.parent() else { continue };
                ix.make_folder(d).map_err(JobError::failed)?;
                if ix.other_disk(&tmp, d) {
                    far.push((f.file.clone(), tmp, place));
                }
            }
            (root, far)
        };
        let beside = Beside::made(&far, stop)?;
        let mut ix = self.index.lock_ok();
        let (now, root, left) = to_put(&ix)?;
        if !far.is_empty() && root != copied_to {
            return Err(fail("it was moved meanwhile: try again"));
        }
        // (In their order: a recording's manifest last.)
        for f in &left {
            let place = file_at(&root, &f.file);
            if let Some(d) = place.parent() {
                ix.make_folder(d).map_err(JobError::failed)?;
            }
            let put = if let Some(copy) = beside.of(&place) {
                let (from, to) = (copy.clone(), place.clone());
                ix.reached(&[copy, &place], move || {
                    crate::merge::put_in_place(&from, &to)
                })
            } else {
                let tmp = tmp_of(f);
                let (from, to, stop) = (tmp.clone(), place.clone(), ix.stop.clone());
                ix.reached(&[&tmp, &place], move || {
                    crate::merge::move_file_until(&from, &to, &stop)
                })
            };
            put.map_err(|e| not_put(&f.file, e, stop))?;
        }
        // (Its bytes were read before they were put at its place.)
        let kept = keep && ix.back_as_both(&now.id, now.mtime);
        let ours = !kept
            && now
                .archived
                .as_ref()
                .is_some_and(|x| ix.may_delete_object(x, &now.id));
        if !kept {
            ix.back_from_archive(&now.id, now.mtime);
        }
        // The objects no longer needed are noted in the same write: a stop before they are
        // deleted, or a bucket that doesn't take a delete now, leaves them for later.
        if ours {
            for k in objects_of(&a) {
                ix.note_unneeded(k, Some(set.place()));
            }
        }
        let written = self.saved_whether(&ix);
        drop(ix);
        let _ = std::fs::remove_dir_all(&tmp_root);
        for k in objects_of(&a) {
            self.archive.reader.forget(&k);
        }
        // (The index not written: its files still say the item is archived.)
        if ours && written {
            let gone: Vec<String> = objects_of(&a)
                .into_iter()
                .filter(|k| bucket.remove(k).is_ok())
                .collect();
            if !gone.is_empty() {
                let mut ix = self.index.lock_ok();
                for k in gone {
                    ix.sent(k, set.place());
                }
                self.saved(&ix);
            }
        }
        Ok(())
    }

    /// `files` of item `id`, archived under `key`, fetched each to where `tmp_of` says one
    /// after the other, the progress told over all of them; each checked (its size and
    /// SHA-256) and given its time.
    fn fetch_back(
        &self,
        id: &str,
        key: &str,
        files: &[ArchivedFile],
        tmp_of: &dyn Fn(&ArchivedFile) -> PathBuf,
        bucket: &Arc<dyn Bucket>,
        stop: &AtomicBool,
    ) -> Result<(), JobError> {
        let go_on = || !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed);
        let stopped = || JobError::Fail(Code::Cancelled.why("stopped"));
        let right = |p: &Path, f: &ArchivedFile| -> io::Result<bool> {
            Ok(std::fs::metadata(p)?.len() == f.size
                && (f.sha256.is_empty()
                    || index::sha256_of_until(p, 0, stop)?.eq_ignore_ascii_case(&f.sha256)))
        };
        let total: u64 = files.iter().map(|f| f.size).sum();
        let mut told = Instant::now();
        let mut before = 0u64;
        for f in files {
            let tmp = tmp_of(f);
            if let Some(d) = tmp.parent() {
                std::fs::create_dir_all(d).map_err(|e| JobError::of_fetch(&e))?;
            }
            // Fetched whole by an earlier try: only checked again, and fetched anew when it
            // isn't right (or nothing says that it is).
            let had = !f.sha256.is_empty() && right(&tmp, f).unwrap_or(false);
            if stop.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            let (whose, of) = if f.file.is_empty() {
                ("item", String::new())
            } else {
                ("recording", format!(" of {}", f.file))
            };
            if !had {
                let from = object_key(key, &f.file);
                let got = bucket.bring(&from, &tmp, &go_on, &mut |done, _| {
                    self.progress(Way::Down, id, before + done, total, &mut told);
                    true
                });
                match got {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(JobError::Fail(
                            Code::CopyMissing
                                .why(format!("its archived copy{of} isn't in the bucket")),
                        ));
                    }
                    Err(e) => {
                        if crate::archive::no_room(&e) {
                            // (What was fetched goes too: the disk needs the room.)
                            let mut part = tmp.clone().into_os_string();
                            part.push(".part");
                            let _ = std::fs::remove_file(PathBuf::from(part));
                        }
                        return Err(JobError::of_fetch(&e));
                    }
                }
                if stop.load(Ordering::Relaxed) {
                    return Err(stopped());
                }
                if !right(&tmp, f).map_err(|e| failed(&f.file, e))? {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(JobError::Fail(Code::CopyDiffers.why(format!(
                        "the archived copy{of} isn't the {whose}'s (size or SHA-256): left in the bucket"
                    ))));
                }
            }
            // Its time as it was: the next look at the folder finds the item as it is kept.
            if let Ok(h) = std::fs::File::options().write(true).open(&tmp) {
                let _ = h.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(f.mtime));
            }
            before += f.size;
            if had || !f.file.is_empty() {
                self.progress(Way::Down, id, before, total, &mut told);
            }
        }
        Ok(())
    }
}
