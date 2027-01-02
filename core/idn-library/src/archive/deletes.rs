//! The archive's objects that no item needs any more deleted, each in the location it is in.

use super::jobs::LEFT_KEPT;
use super::location::LocationBucket;
use super::{ARCHIVE_DIR, Archive, ArchiveSettings, Bucket, said, unreachable};
use crate::META_DIR;
use crate::index::{ObjectPlace, Unneeded, is_object_of, objects_of};
use crate::server::LibraryServer;
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Trouble, sign_in_refused, trouble};
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// A place the archive isn't kept in any more, while objects there wait to be deleted.
pub(super) struct Elsewhere {
    /// `None`: no storage locations to look for it in.
    bucket: Option<Arc<LocationBucket>>,
    /// It didn't answer: not asked again until then.
    next: Option<Instant>,
}

/// How a storage location where objects wait to be deleted does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owing {
    /// It answers.
    Answers,
    /// It isn't in the machine's list of storage locations.
    NotListed,
    /// It is in the list, and doesn't answer.
    OutOfReach,
    /// It refuses the sign-in (said by the location, [`idn_storage::Storage::removal_failed`]).
    Refuses,
}

impl Owing {
    /// By the error a call of a location in the list ended with.
    pub(super) fn of(e: &io::Error) -> Owing {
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
    pub(super) fn line(self, was: Option<Owing>, id: &str, n: usize) -> Option<String> {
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

impl Archive {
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

    /// The places it was kept in before no longer in use by it (until objects there are to
    /// be deleted again).
    pub(super) fn leave_elsewhere(&self) {
        let all = std::mem::take(&mut *self.elsewhere.lock_ok());
        for b in all.into_values().filter_map(|e| e.bucket) {
            b.halt();
        }
    }
}

impl LibraryServer {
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

    /// The objects noted as needed no more ([`Unneeded`]) deleted, each where it is:
    /// in `bucket`, which is at `now`, or in the location it was put in before the archive's
    /// was changed. Whether `bucket` answered; `false` too, with nothing deleted, while the
    /// index isn't written: its files may still name what it notes.
    pub(super) fn delete_unneeded(
        &self,
        set: &ArchiveSettings,
        now: &ObjectPlace,
        bucket: &dyn Bucket,
    ) -> bool {
        let mut at: BTreeMap<ObjectPlace, Vec<Unneeded>> = BTreeMap::new();
        {
            let ix = self.index.lock_ok();
            // (Looked at with the index held: a write may have failed since the caller looked.)
            if self.index_unsaved() {
                return false;
            }
            for u in ix.unneeded.values() {
                if let Some(place) = &u.place {
                    at.entry(place.clone()).or_default().push(u.clone());
                }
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
    /// noted once it is gone, or given up on after `tries` refusals. One being sent now, or
    /// whose item's file isn't to be seen now, is left noted; one sent for an item not known
    /// here is left in the bucket: it may be the only copy. The index not written any more: the
    /// rest left noted. The error: the bucket didn't answer (the rest still noted).
    fn delete_objects(
        &self,
        bucket: &dyn Bucket,
        objects: &[Unneeded],
        tries: u32,
    ) -> io::Result<()> {
        for u in objects {
            let sending = {
                let j = self.archive.jobs.lock_ok();
                j.sending.values().any(|k| is_object_of(&u.key, k))
            };
            if sending {
                continue;
            }
            let keep = {
                let ix = self.index.lock_ok();
                // (Since `objects` were listed an item may have been archived under this one,
                // and that be what the files say still.)
                if self.index_unsaved() {
                    return Ok(());
                }
                match u.item.as_ref().map(|id| ix.has_its_bytes(id)) {
                    _ if ix.holds_object(&u.key, "") => true,
                    Some(None) => continue,
                    Some(Some(has)) => !has,
                    None => false,
                }
            };
            if !keep {
                // (And what is there of it in parts, not a whole object yet.)
                bucket.forget_put(&u.key);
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

    /// What no job goes on with cleared, once nothing has come to it for [`LEFT_KEPT`]: what a
    /// program that ended in the middle of an upload left of it in the bucket, and what was
    /// fetched of an item whose restore never ended. Of an item that isn't archived any more
    /// it goes at once.
    pub(super) fn clear_left(&self, set: &ArchiveSettings) {
        if let Some(bucket) = self.archive.reader.bucket() {
            let name = self.name.lock_ok().clone();
            let before = idn_common::epoch::secs().saturating_sub(LEFT_KEPT.as_secs());
            let stop = || self.work.stop.load(Ordering::Relaxed);
            if let Err(e) = bucket.clear_unfinished(&set.library_folder(&name), before, &stop) {
                idn_open_protocol::log::log(&format!(
                    "library: what uploads cut short left in the bucket was not looked for: {}",
                    said(&e)
                ));
            }
        }
        let dir = self.dir.join(META_DIR).join(ARCHIVE_DIR).join("restore");
        for d in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let id = d.file_name().to_string_lossy().into_owned();
            let archived = self.is_archived(&id);
            let aged = |m: io::Result<std::fs::Metadata>| {
                m.and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= LEFT_KEPT)
            };
            let old = aged(d.metadata())
                && std::fs::read_dir(d.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .all(|f| aged(f.metadata()));
            if !archived || old {
                self.forget_fetched(&id);
            }
        }
    }

    /// What was fetched of item `id` to bring it back let go of, unless a restore of it waits
    /// or is under way.
    pub(super) fn forget_fetched(&self, id: &str) {
        let j = self.archive.jobs.lock_ok();
        let down = &j.down;
        if down.running.iter().chain(&down.queue).any(|q| q.id == id) {
            return;
        }
        // (With the jobs held: none begins meanwhile.)
        let dir = self.dir.join(META_DIR).join(ARCHIVE_DIR).join("restore");
        let _ = std::fs::remove_dir_all(dir.join(id));
    }

    /// The archived items in the trash past its days let go of, then every object that is
    /// needed no more deleted ([`delete_unneeded`](Self::delete_unneeded)); up to the first
    /// the bucket doesn't answer.
    pub(crate) fn delete_due(&self) {
        let Some((set, bucket)) = self.archive.in_use() else {
            return;
        };
        // (The index not written: its files may still name objects it says are needed no more,
        // and are what the next start goes by.)
        if self.index_unsaved() || !self.let_go_of_trash_due(&set) {
            return;
        }
        if self.delete_unneeded(&set, &set.place(), bucket.as_ref()) {
            self.archive.owing.lock_ok().remove(&set.place());
        }
    }

    /// The archived items in the trash past its days taken out of it, and their objects (a
    /// recording's each) noted to be deleted, in one write of the index: from then on the item
    /// can't be restored, and nothing in the bucket is touched before. (An object was deleted
    /// while its item could still be restored from the trash: listed, with no bytes anywhere.)
    /// An object that isn't this library's to delete
    /// ([`crate::index::Index::may_delete_object`]) is left, and its item leaves the trash all
    /// the same. `false`: the index couldn't be written, and they are in the trash still.
    fn let_go_of_trash_due(&self, set: &ArchiveSettings) -> bool {
        let mut ix = self.index.lock_ok();
        let due = ix.archived_trash_due();
        if due.is_empty() {
            return true;
        }
        let place = set.place();
        let was = ix.unneeded.clone();
        let mut left = Vec::new();
        for (id, a) in due {
            let ours = ix.may_delete_object(&a, &id);
            let Some(t) = ix.trash.remove(&id) else {
                continue;
            };
            if ours {
                for key in objects_of(&a) {
                    ix.note_unneeded(key, Some(place.clone()));
                }
            }
            left.push((id, t));
        }
        if !self.saved_whether(&ix) {
            ix.unneeded = was;
            ix.trash.extend(left);
            return false;
        }
        for (id, t) in left {
            // (A recording's small files went into the trash with it.)
            ix.removed_for_good(&ix.trashed_at(&t.entry.path, &id));
        }
        true
    }
}
