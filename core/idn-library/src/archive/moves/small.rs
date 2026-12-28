//! A recording's small files (its manifest, markers, edit lists and mix versions) sent to the
//! bucket again after they changed, its sound being there: nothing of the sound is sent.
//!
//! What changed is told by the files alone: each is held against what the index says was sent
//! ([`Archived::small`]). So nothing is asked of whoever writes one (a desk writes in the folder
//! by itself), and what changed while the program was stopped is found at its next start.

use super::*;
use crate::archive::jobs::Job;
use std::collections::HashSet;

/// How the small files of a recording are now to what was sent of them.
#[derive(Debug, Default, PartialEq, Eq)]
struct SinceSent {
    /// Those that are new, or have another size or time.
    changed: Vec<String>,
    /// Those that were sent and are deleted here.
    gone: Vec<String>,
}

impl SinceSent {
    /// Of the recording in `dir`, `sent` having been sent.
    fn of(dir: &Path, sent: &[ArchivedFile]) -> SinceSent {
        let as_sent = |file: &str| {
            let was = sent.iter().find(|s| s.file == file);
            was.is_some_and(|s| is_as_kept(&dir.join(file), s))
        };
        let changed = rec::files(dir)
            .into_iter()
            .map(|(file, _)| file)
            .filter(|file| rec::kept_file(file) && !as_sent(file))
            .collect();
        let is_gone = |file: &str| {
            let look = dir.join(file).symlink_metadata();
            look.is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        };
        let gone = sent
            .iter()
            .map(|s| s.file.clone())
            .filter(|file| is_gone(file))
            .collect();
        SinceSent { changed, gone }
    }

    fn is_none(&self) -> bool {
        self.changed.is_empty() && self.gone.is_empty()
    }

    /// Whether those of the recording in `dir` that changed did so at least `after` ago. (A time
    /// yet to come says nothing. A file's time is in whole seconds: one written twice within one
    /// would be taken for sent.)
    fn settled(&self, dir: &Path, after: Duration) -> bool {
        let now = idn_common::epoch::secs();
        self.changed.iter().all(|file| {
            std::fs::metadata(dir.join(file)).is_ok_and(|m| {
                let at = index::mtime_of(&m);
                at > now || now - at >= after.as_secs()
            })
        })
    }
}

/// A recording whose sound is in the bucket, as its small files are looked at.
struct InBucket {
    dir: PathBuf,
    key: String,
    sent: Vec<ArchivedFile>,
}

impl LibraryServer {
    /// Recording `id`, when its sound is in the bucket and its small files may be sent there: its
    /// folder is here, whole, and its objects are this library's own
    /// ([`index::Index::may_delete_object`]). Not while a restore into the library may still
    /// bring some of them.
    fn in_bucket(&self, id: &str) -> Option<InBucket> {
        let ix = self.index.lock_ok();
        let e = ix.get(id).filter(|e| e.kind == rec::KIND)?;
        let a = e.archived.as_ref().or(e.copy.as_ref())?;
        if ix.restoring || !ix.may_delete_object(a, id) {
            return None;
        }
        let dir = ix.full(&e.path)?;
        let whole = rec::is_recording(&dir) && recordings::unfinished(&dir).is_none();
        whole.then(|| InBucket {
            dir,
            key: a.key.clone(),
            sent: a.small.clone(),
        })
    }

    /// The recordings in the bucket whose small files changed since they were sent, and have
    /// stayed as they are for [`ArchiveSettings::small_files_after`], queued to have them sent,
    /// ahead of the other uploads (they are small). Not those in `left`.
    pub(in crate::archive) fn queue_changed_small(
        &self,
        set: &ArchiveSettings,
        left: &HashSet<String>,
    ) {
        // (Their folders are looked at with the index let go.)
        let all: Vec<(String, PathBuf, Vec<ArchivedFile>)> = {
            let ix = self.index.lock_ok();
            ix.items()
                .filter(|e| e.kind == rec::KIND && !left.contains(&e.id))
                .filter_map(|e| {
                    let a = e.archived.as_ref().or(e.copy.as_ref())?;
                    let dir = ix.full(&e.path).filter(|_| !a.from_copy)?;
                    Some((e.id.clone(), dir, a.small.clone()))
                })
                .collect()
        };
        for (id, dir, sent) in all {
            if !rec::is_recording(&dir) {
                continue;
            }
            let since = SinceSent::of(&dir, &sent);
            if since.is_none()
                || !since.settled(&dir, set.small_files_after)
                || self.in_bucket(&id).is_none()
            {
                continue;
            }
            let mut j = self.archive.jobs.lock_ok();
            // (Asked for meanwhile: that job isn't put aside for this.)
            let lanes = [&j.up, &j.down];
            let has_job = lanes
                .iter()
                .any(|l| l.running.iter().chain(&l.queue).any(|q| q.id == id));
            if !has_job {
                let what = What::Small;
                // (A full queue: at the next look.)
                let _ = j.put(Job { id, what }, true, set.queue_max);
            }
        }
    }

    /// The small files of recording `id` that changed since they were sent, sent again now (on
    /// the archive's thread), each checked as the first time and then written down as sent; the
    /// copies of those deleted here deleted. Done already for a recording whose sound isn't in
    /// the bucket any more.
    pub(in crate::archive) fn send_small(
        &self,
        id: &str,
        stop: &AtomicBool,
    ) -> Result<(), JobError> {
        let r = self.small_to_bucket(id, stop);
        let mut j = self.archive.jobs.lock_ok();
        j.sending.remove(id);
        j.up.sends = false;
        r
    }

    fn small_to_bucket(&self, id: &str, stop: &AtomicBool) -> Result<(), JobError> {
        let bucket = self.archive.reader.bucket().ok_or_else(no_bucket)?;
        let set = self.archive.set.lock_ok().clone().ok_or_else(no_bucket)?;
        let Some(InBucket { dir, key, sent }) = self.in_bucket(id) else {
            return Ok(());
        };
        {
            let mut j = self.archive.jobs.lock_ok();
            if !j.may_send() {
                return Err(rests());
            }
            // (What is sent under it isn't deleted meanwhile.)
            j.sending.insert(id.to_owned(), key.clone());
        }
        let place = set.place();
        let since = SinceSent::of(&dir, &sent);
        // (Its disk gone since the first look: nothing in it was deleted.)
        if !since.gone.is_empty() && self.in_bucket(id).is_none() {
            return Ok(());
        }
        for file in since.changed {
            let f = small_file(&dir, file, stop)?;
            let was = sent.iter().find(|s| s.file == f.file);
            // (Only its time is another: nothing to send.)
            let same =
                was.is_some_and(|w| w.size == f.size && w.sha256.eq_ignore_ascii_case(&f.sha256));
            if !same {
                let to = SendTo {
                    key: &key,
                    bucket: &bucket,
                    place: &place,
                    begun: false,
                    over: was.is_some(),
                };
                let one = std::slice::from_ref(&f);
                self.note_sending(id, &key, one, &place)?;
                match self.send(id, &dir, one, &to, stop) {
                    Ok(_) => {}
                    // (Written again while it was sent: at the next look.)
                    Err(JobError::Fail(_))
                        if !stop.load(Ordering::Relaxed) && !is_as_kept(&dir.join(&f.file), &f) =>
                    {
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
            }
            let object = object_key(&key, &f.file);
            let known = self.small_is(id, &key, &f.file, Some(&f), &place)?;
            self.archive.reader.forget(&object);
            if !known {
                return Ok(());
            }
        }
        for file in since.gone {
            if stop.load(Ordering::Relaxed) {
                return Err(JobError::Fail(Code::Cancelled.why("stopped")));
            }
            let object = object_key(&key, &file);
            if let Err(e) = bucket.remove(&object) {
                let e = JobError::of(&e);
                if matches!(e, JobError::Wait(_)) {
                    return Err(e);
                }
                // (A store that keeps every version: left there, and no longer the recording's.)
                idn_open_protocol::log::log(&format!(
                    "library: {object}: deleted in its recording, not deleted from the bucket: {e}"
                ));
            }
            self.archive.reader.forget(&object);
            if !self.small_is(id, &key, &file, None, &place)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Small file `file` of recording `id`, whose files are under `key`, is in the bucket as `now`
    /// says (`None`: not any more), written down at once: what the index says of one is wrong for
    /// no longer than its own sending. `false`: the recording isn't kept there any more.
    fn small_is(
        &self,
        id: &str,
        key: &str,
        file: &str,
        now: Option<&ArchivedFile>,
        place: &ObjectPlace,
    ) -> Result<bool, JobError> {
        let mut ix = self.index.lock_ok();
        let Some(e) = ix.items.get_mut(id) else {
            return Ok(false);
        };
        let a = e.archived.as_mut().or(e.copy.as_mut());
        let Some(a) = a.filter(|a| a.key == key) else {
            return Ok(false);
        };
        a.small.retain(|s| s.file != file);
        a.small.extend(now.cloned());
        // (The manifest last, as they are put back.)
        a.small.sort_by_key(|s| s.file == rec::SESSION);
        ix.note("changed", id);
        ix.sent(object_key(key, file), place.clone());
        if self.saved_whether(&ix) {
            Ok(true)
        } else {
            Err(JobError::failed(NOT_WRITTEN))
        }
    }
}
