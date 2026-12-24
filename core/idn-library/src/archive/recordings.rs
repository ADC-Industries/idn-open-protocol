//! Recordings in the archive: a recording's sound files (its tracks, and any other sound
//! in its folder) go to the bucket, each under the recording's key as
//! `LIBRARY/PATH (ID-RANDOM)/FILE`, checked as an item's file is; what stays in its folder
//! (its manifest, markers, waveforms, edit lists, mix versions, thumbnail) keeps it listed
//! and drawn, with its facts as they were when it was archived. Never one in use.

use super::{ARCHIVE_DIR, ArchiveSettings, Bucket, Busy, JobError, Pace, object_type, said};
use crate::META_DIR;
use crate::index::{self, Archived, ArchivedFile, Entry};
use crate::recording as rec;
use crate::server::LibraryServer;
use idn_common::sync::LockOk as _;
use idn_rclone::place::PutAs;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The files of the recording in `dir` that go to the bucket when it is archived: its
/// sound files, by their path in it, with their bytes.
pub(crate) fn sound_files(dir: &Path) -> Vec<(String, u64)> {
    rec::files(dir)
        .into_iter()
        .filter(|(f, _)| {
            crate::filekinds::kind_by_name(f.rsplit('/').next().unwrap_or(f)) == "sound"
        })
        .collect()
}

impl LibraryServer {
    /// Why recording `id` (its folder `dir`) is in use now (`None`: it isn't): being made
    /// or fetched, an edit list of it open (on this machine, or held by another), or its
    /// files read within `idle` (a machine following it, a mix of it being exported).
    pub(crate) fn recording_in_use(
        &self,
        id: &str,
        dir: &Path,
        busy: &Busy,
        idle: Duration,
    ) -> Option<String> {
        if dir.join(rec::LOCK).is_file() {
            return Some(if rec::growing(dir) {
                "being recorded (stop the recording first)".into()
            } else if rec::whole_seconds(dir).is_some() {
                "being fetched (a copy of it coming in)".into()
            } else {
                "left unfinished by its desk (put right shortly): try again then".into()
            });
        }
        if let Some(by) = busy.edits.get(id) {
            return Some(format!("an edit list of it is open on {by}"));
        }
        if !rec::locked(dir).is_empty() {
            return Some("an edit list of it is open on this machine".into());
        }
        // (The mark a mirror keeps for the desk on its machine of a list open elsewhere.)
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let f = e.file_name().to_string_lossy().into_owned();
            if rec::edit_held(&f) {
                let name = &f[rec::EDIT_PREFIX.len()..f.len() - rec::EDIT_HELD_SUFFIX.len()];
                if let Some(by) = rec::held_by(dir, name) {
                    return Some(format!("an edit list of it is open on {by}"));
                }
            }
        }
        if let Some(ago) = self.archive.read_ago(id)
            && ago < idle
        {
            return Some(format!(
                "its files were read {} s ago (followed, played, or a mix of it being exported): archived once unread for {} min",
                ago.as_secs(),
                idle.as_secs().div_ceil(60)
            ));
        }
        None
    }

    /// Recording `want` (its folder `dir`) archived now (on the archive's thread): its
    /// sound files' SHA-256s worked out, its key claimed ([`LibraryServer::claim_key`]),
    /// each sent under it and its size checked, then (all still as they were, the recording
    /// still not in use) the entry marked with them and its facts, and the files removed. A refusal of the bucket takes back what this
    /// try sent; the bucket not answering leaves it for the next try.
    pub(crate) fn archive_recording(
        &self,
        set: &ArchiveSettings,
        want: &Entry,
        dir: &Path,
        bucket: &Arc<dyn Bucket>,
        stop: &AtomicBool,
    ) -> Result<(), JobError> {
        let fail = |m: String| JobError::Fail(m);
        match rec::stat(dir) {
            Ok(st) if st == (want.size, want.mtime) => {}
            Ok(_) => {
                return Err(fail(
                    "its folder changed since it was looked at: try again shortly".into(),
                ));
            }
            Err(e) => return Err(fail(e.to_string())),
        }
        // Its facts as they are with its tracks here: listed so while they are away.
        let mut facts = rec::listing(dir, want.size, want.mtime);
        if let Some(o) = facts.as_object_mut() {
            o.remove("growing");
        }
        let mut files = Vec::new();
        for (file, _) in sound_files(dir) {
            let path = dir.join(&file);
            let m = std::fs::metadata(&path).map_err(|e| fail(format!("{file}: {e}")))?;
            let sha = index::sha256_of_until(&path, crate::server::HASH_RATE, stop)
                .map_err(|e| fail(format!("{file}: {e}")))?;
            files.push(ArchivedFile {
                size: m.len(),
                mtime: index::mtime_of(&m),
                sha256: sha,
                file,
            });
        }
        if files.is_empty() {
            return Err(fail("a recording with no sound files in its folder".into()));
        }
        let total: u64 = files.iter().map(|f| f.size).sum();
        let key = &self.claim_key(set, want, dir, bucket.as_ref())?;
        // Sent one after the other, the progress over all of them.
        let go_on = || !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed);
        let mut told = Instant::now();
        let mut before = 0u64;
        for (i, f) in files.iter().enumerate() {
            let k = format!("{key}/{}", f.file);
            let with = PutAs {
                modified: None,
                content_type: object_type(&f.file),
                ..Default::default()
            };
            let mut pace = Pace::sending(bucket.as_ref());
            let sent = bucket.put(&k, &dir.join(&f.file), with, &mut |done, _| {
                self.progress(
                    "archive_progress",
                    &want.id,
                    before + done,
                    total,
                    &mut told,
                );
                pace.keep(done, &go_on)
            });
            if let Err(e) = sent {
                let e = JobError::of(&e);
                if matches!(e, JobError::Fail(_)) {
                    take_back(bucket, key, &files[..i]);
                }
                return Err(e);
            }
            match bucket.size(&k) {
                Ok(Some(n)) if n == f.size => {}
                Ok(_) => {
                    take_back(bucket, key, &files[..=i]);
                    return Err(fail(format!(
                        "the bucket holds another size than was sent ({})",
                        f.file
                    )));
                }
                Err(e) => return Err(JobError::of(&e)),
            }
            before += f.size;
        }
        // The entry marked, then the files removed (both under the index: a look at the
        // folder meanwhile keeps the item as it was).
        let mut ix = self.index.lock_ok();
        let same = ix
            .get(&want.id)
            .is_some_and(|e| e.archived.is_none() && e.path == want.path && e.kind == rec::KIND);
        let still = files.iter().all(|f| {
            std::fs::metadata(dir.join(&f.file))
                .is_ok_and(|m| (m.len(), index::mtime_of(&m)) == (f.size, f.mtime))
        });
        let free = !dir.join(rec::LOCK).is_file() && rec::locked(dir).is_empty();
        if !same || !still || !free {
            drop(ix);
            take_back(bucket, key, &files);
            return Err(fail(
                "it changed or was opened while it was sent: not archived".into(),
            ));
        }
        let at = idn_common::epoch::secs();
        let n = files.len();
        for f in &files {
            if let Err(e) = std::fs::remove_file(dir.join(&f.file)) {
                idn_open_protocol::log::log(&format!(
                    "library: {}: archived, {} not removed: {e}",
                    want.id, f.file
                ));
            }
        }
        if let Some(e) = ix.items.get_mut(&want.id) {
            e.archived = Some(Archived {
                at,
                key: key.to_owned(),
                files,
                facts,
                from_copy: false,
            });
            e.rev += 1;
        }
        ix.tell(
            "archived",
            &want.id,
            Some(json!({"key": key, "at": at, "files": n})),
        );
        self.saved(&ix);
        Ok(())
    }

    /// Archived recording `want` brought back now (on the archive's thread): each of its
    /// files fetched beside the library (carried on from an earlier try), its size and
    /// SHA-256 checked, then all put back into its folder with their times (one already
    /// there as it was kept is left), the entry no longer archived, the objects deleted
    /// when they are this library's to delete ([`index::Index::may_delete_object`]).
    pub(crate) fn restore_recording(
        &self,
        want: &Entry,
        set: &ArchiveSettings,
        bucket: &Arc<dyn Bucket>,
        stop: &AtomicBool,
    ) -> Result<(), JobError> {
        let fail = |m: String| JobError::Fail(m);
        let a = want
            .archived
            .clone()
            .ok_or_else(|| fail("not archived".into()))?;
        let total: u64 = a.files.iter().map(|f| f.size).sum();
        let tmp_root = self
            .dir
            .join(META_DIR)
            .join(ARCHIVE_DIR)
            .join("restore")
            .join(&want.id);
        let go_on = || !stop.load(Ordering::Relaxed) && !self.work.stop.load(Ordering::Relaxed);
        let mut told = Instant::now();
        let mut before = 0u64;
        let sha_ok = |p: &Path, f: &ArchivedFile| {
            std::fs::metadata(p).is_ok_and(|m| m.len() == f.size)
                && index::sha256_of_until(p, 0, stop)
                    .is_ok_and(|h| h.eq_ignore_ascii_case(&f.sha256))
        };
        for f in &a.files {
            let tmp = tmp_root.join(&f.file);
            std::fs::create_dir_all(tmp.parent().unwrap_or(&tmp_root))
                .map_err(|e| fail(e.to_string()))?;
            // (Fetched whole by an earlier try: only checked again.)
            let fetched = std::fs::metadata(&tmp).is_ok_and(|m| m.len() == f.size);
            if !fetched {
                let mut pace = Pace::fetching(bucket.as_ref(), &tmp);
                let got = bucket.fetch(&format!("{}/{}", a.key, f.file), &tmp, &mut |done, _| {
                    self.progress(
                        "restore_progress",
                        &want.id,
                        before + done,
                        total,
                        &mut told,
                    );
                    pace.keep(done, &go_on)
                });
                match got {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(fail(format!(
                            "its archived copy of {} isn't in the bucket",
                            f.file
                        )));
                    }
                    Err(e) => return Err(JobError::of(&e)),
                }
            }
            if stop.load(Ordering::Relaxed) {
                return Err(fail("stopped".into()));
            }
            if !sha_ok(&tmp, f) {
                let _ = std::fs::remove_file(&tmp);
                return Err(fail(format!(
                    "the archived copy of {} isn't the recording's (size or SHA-256): left in the bucket",
                    f.file
                )));
            }
            // Its time as it was: the next look at the folder finds the recording as kept.
            if let Ok(h) = std::fs::File::options().write(true).open(&tmp) {
                let _ = h.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(f.mtime));
            }
            before += f.size;
            self.progress("restore_progress", &want.id, before, total, &mut told);
        }
        let mut ix = self.index.lock_ok();
        let Some(now) = ix
            .get(&want.id)
            .cloned()
            .filter(|e| e.archived.as_ref().is_some_and(|x| x.key == a.key))
        else {
            return Err(fail("it changed meanwhile (deleted)".into()));
        };
        let dir = ix
            .full(&now.path)
            .ok_or_else(|| fail("no such folder".into()))?;
        // Every place looked at first: one taken by another file stops it all.
        let kept = |f: &ArchivedFile| {
            std::fs::metadata(dir.join(&f.file))
                .is_ok_and(|m| (m.len(), index::mtime_of(&m)) == (f.size, f.mtime))
        };
        if let Some(f) = a
            .files
            .iter()
            .find(|f| dir.join(&f.file).exists() && !kept(f))
        {
            return Err(fail(format!(
                "a file is at the place of {} in the recording's folder now: move that away first",
                f.file
            )));
        }
        for f in &a.files {
            let place = dir.join(&f.file);
            if place.exists() {
                continue;
            }
            if let Some(d) = place.parent() {
                std::fs::create_dir_all(d).map_err(|e| fail(e.to_string()))?;
            }
            crate::merge::move_file(&tmp_root.join(&f.file), &place)
                .map_err(|e| fail(format!("{}: {e}", f.file)))?;
        }
        let ours = now
            .archived
            .as_ref()
            .is_some_and(|x| ix.may_delete_object(x, &now.id));
        if let Some(e) = ix.items.get_mut(&now.id) {
            e.archived = None;
            e.rev += 1;
            // (Read now: the rule leaves it for its days again.)
            e.used = idn_common::epoch::secs();
        }
        ix.tell("restored", &now.id, None);
        self.saved(&ix);
        drop(ix);
        let _ = std::fs::remove_dir_all(&tmp_root);
        // The objects are no longer needed: deleted, or noted to be deleted when the bucket
        // doesn't take one now.
        let mut left = Vec::new();
        for f in &a.files {
            let k = format!("{}/{}", a.key, f.file);
            self.archive.reader.forget(&k);
            if ours && bucket.remove(&k).is_err() {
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
}

/// The objects of `files` under `key` deleted again (a recording not archived after
/// all): what fails is left (said in the log).
fn take_back(bucket: &Arc<dyn Bucket>, key: &str, files: &[ArchivedFile]) {
    for f in files {
        let k = format!("{key}/{}", f.file);
        if let Err(e) = bucket.remove(&k) {
            idn_open_protocol::log::log(&format!(
                "library: {k}: sent for a recording not archived, not deleted from the bucket: {}",
                said(&e)
            ));
        }
    }
}
