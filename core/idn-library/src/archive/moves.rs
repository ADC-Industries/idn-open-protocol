//! One job done: an item's files sent to the bucket and gone from the folder, or brought
//! back. An item's own file is moved as a recording's sound files are: a list of one file,
//! its path in the item "" and its object's key the item's.

use super::{ARCHIVE_DIR, ArchiveSettings, Bucket, JobError, object_type, recordings, said};
use crate::META_DIR;
use crate::index::{self, Archived, ArchivedFile, Entry, ObjectPlace};
use crate::recording as rec;
use crate::server::LibraryServer;
use idn_common::sync::LockOk as _;
use idn_rclone::place::PutAs;
use serde_json::{Value, json};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

/// File `file` of an item here, its file or folder at `root` ("": the item's own).
fn file_at(root: &Path, file: &str) -> PathBuf {
    if file.is_empty() {
        root.to_owned()
    } else {
        root.join(file)
    }
}

/// The object file `file` of an item archived under `key` is ("": the item's own).
fn object_key(key: &str, file: &str) -> String {
    if file.is_empty() {
        key.to_owned()
    } else {
        format!("{key}/{file}")
    }
}

/// The objects of an item archived as `a` says: its own, or each of a recording's.
pub(super) fn objects_of(a: &Archived) -> Vec<String> {
    if a.files.is_empty() {
        vec![a.key.clone()]
    } else {
        a.files
            .iter()
            .map(|f| object_key(&a.key, &f.file))
            .collect()
    }
}

/// Whether the file at `at` has the size and time `f` is kept with.
fn is_as_kept(at: &Path, f: &ArchivedFile) -> bool {
    std::fs::metadata(at).is_ok_and(|m| (m.len(), index::mtime_of(&m)) == (f.size, f.mtime))
}

/// A job that can't be done for file `file` of its item (named where it is one of a
/// recording's).
fn failed(file: &str, why: impl fmt::Display) -> JobError {
    JobError::Fail(if file.is_empty() {
        why.to_string()
    } else {
        format!("{file}: {why}")
    })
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
        Err(JobError::Fail(NOT_WRITTEN.into()))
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
            let done = if i < sent { bucket.remove(&k) } else { Ok(()) };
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
    /// marked, the index written, and the file removed. The key it was sent under is kept for
    /// the next try only when the bucket didn't answer.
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

    /// [`archive_one`](Self::archive_one)'s work, to `bucket`. An item's own file and a
    /// recording's sound files go the same way: each file's SHA-256 worked out, the item's
    /// key claimed ([`claim_key`](Self::claim_key)) and noted
    /// ([`note_sending`](Self::note_sending)), each sent under it and its size checked,
    /// then (all still as they were, a recording still not in use) the entry marked, a
    /// recording's with its files and its facts, the index written, and only then the files
    /// removed: when it can't be written, the item stays here and the job fails. A refusal of
    /// the bucket takes back what this try sent; the bucket not answering leaves it for the
    /// next try.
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
        // (`root`: the item's file, or the recording's folder.)
        let (root, want) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or_else(|| fail("no such item"))?;
            if let Some(why) = self.archive_refusal(&ix, e, &busy, None) {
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
            JobError::Fail(format!(
                "its {what} changed since it was looked at: try again shortly"
            ))
        };
        let mut facts = Value::Null;
        if recording {
            let st = rec::stat(&root).map_err(|e| JobError::Fail(e.to_string()))?;
            if st != (want.size, want.mtime) {
                return Err(changed("folder"));
            }
            // Its facts as they are with its tracks here: listed so while they are away.
            facts = rec::listing(&root, want.size, want.mtime);
            if let Some(o) = facts.as_object_mut() {
                o.remove("growing");
            }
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
        let key = self.claim_key(&set, &want, &root, bucket.as_ref())?;
        let place = set.place();
        self.note_sending(&want.id, &key, &files, &place)?;
        self.send(&want.id, &root, &key, &files, bucket, &place, stop)?;
        // The entry marked and written, then the files removed (all under the index: a look
        // at the folder meanwhile keeps the item as it was).
        let mut ix = self.index.lock_ok();
        let same = ix.get(&want.id).is_some_and(|e| {
            e.id == want.id
                && e.path == want.path
                && e.archived.is_none()
                && if recording {
                    e.kind == rec::KIND
                } else {
                    (e.size, e.mtime, &e.sha256) == (want.size, want.mtime, &want.sha256)
                }
        });
        let still = files
            .iter()
            .all(|f| is_as_kept(&file_at(&root, &f.file), f));
        let free = !recording || (!root.join(rec::LOCK).is_file() && rec::locked(&root).is_empty());
        if !same || !still || !free {
            drop(ix);
            self.take_back(bucket, &key, &files, files.len(), &place);
            return Err(fail(if recording {
                "it changed or was opened while it was sent: not archived"
            } else {
                "it changed while it was sent: not archived"
            }));
        }
        let at = idn_common::epoch::secs();
        let mut told = json!({"key": key, "at": at});
        if recording {
            told["files"] = json!(files.len());
        }
        if let Some(e) = ix.items.get_mut(&want.id) {
            e.archived = Some(Archived {
                at,
                key: key.clone(),
                files: if recording { files.clone() } else { Vec::new() },
                facts,
                from_copy: false,
            });
            e.rev += 1;
        }
        ix.tell("archived", &want.id, Some(told));
        // (Noted no more in the same write.)
        for f in &files {
            ix.sent(object_key(&key, &f.file), place.clone());
        }
        if !self.saved_whether(&ix) {
            // (The files stay. The objects too for now, noted to be deleted once the index is
            // written: a write that failed may still have left the mark on the disk.)
            ix.back_from_archive(&want.id, want.mtime);
            for f in &files {
                ix.note_sending(object_key(&key, &f.file), place.clone(), &want.id);
            }
            self.touched(&ix);
            return Err(fail(NOT_WRITTEN));
        }
        for f in &files {
            if let Err(e) = std::fs::remove_file(file_at(&root, &f.file)) {
                let file = if f.file.is_empty() {
                    "its file"
                } else {
                    f.file.as_str()
                };
                idn_open_protocol::log::log(&format!(
                    "library: {}: archived, {file} not removed: {e}",
                    want.id
                ));
            }
        }
        Ok(())
    }

    /// `files` of item `id` (its file or folder: `root`) sent under `key` one after the
    /// other, the progress told over all of them, each one's size in the bucket checked. A
    /// refusal takes back what was sent ([`take_back`](Self::take_back), `place`).
    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        id: &str,
        root: &Path,
        key: &str,
        files: &[ArchivedFile],
        bucket: &Arc<dyn Bucket>,
        place: &ObjectPlace,
        stop: &AtomicBool,
    ) -> Result<(), JobError> {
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
                ..Default::default()
            };
            let sent = bucket.send(&k, &at, with, &go_on, &mut |done, _| {
                self.progress("archive_progress", id, before + done, total, &mut told);
                true
            });
            if let Err(e) = sent {
                let e = JobError::of(&e);
                if matches!(e, JobError::Fail(_)) {
                    self.take_back(bucket, key, files, i, place);
                }
                return Err(e);
            }
            match bucket.size(&k) {
                Ok(Some(n)) if n == f.size => {}
                Ok(_) => {
                    self.take_back(bucket, key, files, i + 1, place);
                    let mut why = "the bucket holds another size than was sent".to_owned();
                    if !f.file.is_empty() {
                        why.push_str(&format!(" ({})", f.file));
                    }
                    return Err(JobError::Fail(why));
                }
                Err(e) => return Err(JobError::of(&e)),
            }
            before += f.size;
        }
        Ok(())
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

    /// Brings archived item `id` back now (on the archive's thread), its own file and a
    /// recording's sound files the same way: each fetched beside the library (carried on
    /// from an earlier try), its size and SHA-256 checked, then all put at their places with
    /// their times (a recording's file already there as it was kept is left), the entry no
    /// longer archived, the objects deleted when they are this library's to delete
    /// ([`index::Index::may_delete_object`]).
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
        let (want, a) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or_else(|| fail("no such item"))?;
            let a = e.archived.clone().ok_or_else(|| fail("not archived"))?;
            if ix.full(&e.path).is_none() {
                return Err(fail("no such folder"));
            }
            (e.clone(), a)
        };
        let recording = !a.files.is_empty();
        let files = if recording {
            a.files.clone()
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
        let owed = files.iter().map(|f| f.size.saturating_sub(have(f))).sum();
        self.fits(owed).map_err(JobError::Fail)?;
        self.fetch_back(&want.id, &a.key, &files, &tmp_of, &bucket, stop)?;
        let mut ix = self.index.lock_ok();
        let now = ix.get(&want.id).cloned();
        let Some(now) = now.filter(|e| e.archived.as_ref().is_some_and(|x| x.key == a.key)) else {
            return Err(fail(if recording {
                "it changed meanwhile (deleted)"
            } else {
                "it changed meanwhile (moved back, deleted)"
            }));
        };
        // (Moved since it was asked for: its place now.)
        let root = ix.full(&now.path).ok_or_else(|| fail("no such folder"))?;
        // Every place looked at first: one taken by another file stops it all. (Only a
        // recording's file, in the recording's own folder, is known by its size and time.)
        let here = |f: &ArchivedFile| recording && is_as_kept(&file_at(&root, &f.file), f);
        if let Some(f) = files
            .iter()
            .find(|f| file_at(&root, &f.file).exists() && !here(f))
        {
            let place = if recording {
                format!("the place of {} in the recording's folder", f.file)
            } else {
                "its place in the folder".to_owned()
            };
            return Err(JobError::Fail(format!(
                "a file is at {place} now: move that away first"
            )));
        }
        for f in &files {
            let place = file_at(&root, &f.file);
            if place.exists() {
                continue;
            }
            if let Some(d) = place.parent() {
                ix.make_folder(d)
                    .map_err(|e| JobError::Fail(e.to_string()))?;
            }
            crate::merge::move_file(&tmp_of(f), &place).map_err(|e| failed(&f.file, e))?;
        }
        let ours = now
            .archived
            .as_ref()
            .is_some_and(|x| ix.may_delete_object(x, &now.id));
        // (Its bytes were read before they were put at its place.)
        ix.back_from_archive(&now.id, now.mtime);
        let written = self.saved_whether(&ix);
        drop(ix);
        let _ = std::fs::remove_dir_all(&tmp_root);
        // The objects are no longer needed: deleted, or noted to be deleted when the bucket
        // doesn't take one now (it was given up on at the first try, and left there), or when
        // the index couldn't be written: its files still say the item is archived.
        let mut left = Vec::new();
        for k in objects_of(&a) {
            self.archive.reader.forget(&k);
            if ours && (!written || bucket.remove(&k).is_err()) {
                left.push(k);
            }
        }
        if !left.is_empty() {
            let mut ix = self.index.lock_ok();
            for k in left {
                ix.note_unneeded(k, Some(set.place()));
            }
            self.saved(&ix);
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
        let stopped = || JobError::Fail("stopped".into());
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
                std::fs::create_dir_all(d).map_err(|e| JobError::Fail(e.to_string()))?;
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
                    self.progress("restore_progress", id, before + done, total, &mut told);
                    true
                });
                match got {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(JobError::Fail(format!(
                            "its archived copy{of} isn't in the bucket"
                        )));
                    }
                    Err(e) => {
                        if crate::archive::no_room(&e) {
                            // (What was fetched goes too: the disk needs the room.)
                            let mut part = tmp.clone().into_os_string();
                            part.push(".part");
                            let _ = std::fs::remove_file(PathBuf::from(part));
                        }
                        return Err(JobError::of(&e));
                    }
                }
                if stop.load(Ordering::Relaxed) {
                    return Err(stopped());
                }
                if !right(&tmp, f).map_err(|e| failed(&f.file, e))? {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(JobError::Fail(format!(
                        "the archived copy{of} isn't the {whose}'s (size or SHA-256): left in the bucket"
                    )));
                }
            }
            // Its time as it was: the next look at the folder finds the item as it is kept.
            if let Ok(h) = std::fs::File::options().write(true).open(&tmp) {
                let _ = h.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(f.mtime));
            }
            before += f.size;
            if had || !f.file.is_empty() {
                self.progress("restore_progress", id, before, total, &mut told);
            }
        }
        Ok(())
    }
}
