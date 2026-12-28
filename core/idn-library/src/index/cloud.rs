//! Where the items' bytes are ([`crate::archive`]): only here (`local`), here and in the
//! library's bucket (`both`, [`Entry::copy`]), or only in the bucket (`cloud`,
//! [`Entry::archived`]); and how many are where, kept as they change.
//!
//! A copy counts only while the item's file is the one that was sent: its size, time and
//! SHA-256 (a recording: its sound files). Every way an item gets other bytes goes through
//! [`Index::put`] or the look at the folder, and both take a copy of other bytes from it in the
//! same step: the item is `local` again and the copy kept as a version of it for the trash's days
//! ([`Index::keep_old_copy`]). A file that has only another time is read first
//! ([`Entry::copy_waits`]).

use super::*;
use idn_common::code::{Code, Refusal};
use idn_rclone::walk::device_of;

/// An item's bytes only in the library's folder.
pub(crate) const LOCAL: &str = "local";
/// In the library's folder and in its bucket, the same bytes.
pub(crate) const BOTH: &str = "both";
/// Only in the bucket.
pub(crate) const CLOUD: &str = "cloud";
/// [`Archived::verified`] when only the object's size was checked.
pub(crate) const BY_SIZE: &str = "size";

/// The disk a folder of the library is on, as [`Index::disk_of`] tells it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OnDisk {
    /// The folder in the library that disk is mounted at; "": the library's own disk.
    pub folder: String,
    /// The device it is, where it isn't the library's own (whose number may be another at the
    /// next start; that it is the library's is known by the index files on it).
    pub device: u64,
}

/// Object file `file` of an item kept under `key` is ("": the item's own).
pub(crate) fn object_key(key: &str, file: &str) -> String {
    if file.is_empty() {
        key.to_owned()
    } else {
        format!("{key}/{file}")
    }
}

/// The objects of an item kept as `a` says: its own, or each of a recording's (its small
/// files' too, [`Archived::small`]).
pub(crate) fn objects_of(a: &Archived) -> Vec<String> {
    if a.files.is_empty() {
        vec![a.key.clone()]
    } else {
        a.files
            .iter()
            .chain(&a.small)
            .map(|f| object_key(&a.key, &f.file))
            .collect()
    }
}

/// Whether the file at `at` has the size and time `f` is kept with.
pub(crate) fn is_as_kept(at: &Path, f: &ArchivedFile) -> bool {
    std::fs::metadata(at).is_ok_and(|m| (m.len(), mtime_of(&m)) == (f.size, f.mtime))
}

/// How the sound files of a recording's folder are to its copy's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SoundNow {
    /// The same.
    Same,
    /// Some are gone, the others as they were sent.
    Fewer,
    /// Others, or changed since.
    Changed,
}

impl Entry {
    /// Where its bytes are: [`LOCAL`], [`BOTH`] or [`CLOUD`].
    pub(crate) fn cloud_state(&self) -> &'static str {
        if self.archived.is_some() {
            CLOUD
        } else if self.copy.is_some() {
            BOTH
        } else {
            LOCAL
        }
    }

    /// How its object was checked, `None` with none ([`Archived::verified`]).
    pub(crate) fn cloud_verified(&self) -> Option<&str> {
        let a = self.archived.as_ref().or(self.copy.as_ref())?;
        Some(if a.verified.is_empty() {
            BY_SIZE
        } else {
            &a.verified
        })
    }

    /// Whether its copy, if it has one, is of the bytes it has by its record: not told by its
    /// file's time while that file is still to be read. (A recording's can't be told so: its
    /// files are looked at.)
    pub(super) fn copy_is_its_own(&self) -> bool {
        let Some(a) = &self.copy else {
            return true;
        };
        if self.kind == crate::recording::KIND {
            return a.files.iter().all(|f| !f.file.is_empty());
        }
        matches!(&a.files[..], [f] if f.file.is_empty()
            && f.size == self.size
            && (f.mtime == self.mtime || self.unsettled)
            && self.sha256.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(&f.sha256)))
    }

    /// Whether its file has another time than the one that was sent, its size the same, and is
    /// still to be read to say whether its copy is of its bytes.
    pub(super) fn copy_waits(&self) -> bool {
        self.unsettled
            && self.kind != crate::recording::KIND
            && self.copy_is_its_own()
            && self
                .copy
                .as_ref()
                .is_some_and(|a| a.files.iter().any(|f| f.mtime != self.mtime))
    }

    /// Its file, read to have the bytes it had, has another time now: its copy is of that
    /// file.
    pub(super) fn copy_at_its_time(&mut self) {
        if let Some(a) = &mut self.copy
            && let [f] = &mut a.files[..]
            && f.file.is_empty()
            && f.size == self.size
            && self
                .sha256
                .as_ref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&f.sha256))
        {
            f.mtime = self.mtime;
        }
    }

    /// The copy it is known by from now on made its only bytes: it is archived since `at`.
    pub(crate) fn only_in_cloud(&mut self, at: u64) -> bool {
        let Some(mut a) = self.copy.take() else {
            return false;
        };
        a.at = at;
        a.disk = None;
        // (An item's own file is said by its entry.)
        a.files.retain(|f| !f.file.is_empty());
        self.archived = Some(a);
        true
    }
}

impl Archived {
    /// Those of an item archived as this says, whose file is the item's own `f` again (or a
    /// recording's files), as its copy.
    pub(crate) fn into_copy(mut self, own: Option<ArchivedFile>) -> Archived {
        if self.files.is_empty() {
            self.files.extend(own);
        }
        self
    }

    /// The bytes of its file, or of a recording's sound files; `size`: the item's own.
    pub(crate) fn bytes(&self, size: u64) -> u64 {
        if self.files.is_empty() {
            size
        } else {
            self.files.iter().map(|f| f.size).sum()
        }
    }
}

/// Items and their bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Count {
    pub(crate) items: u64,
    pub(crate) bytes: u64,
}

impl Count {
    pub(crate) fn to_json(self) -> Value {
        json!({"items": self.items, "bytes": self.bytes})
    }
}

/// How many items are where, and what could be dropped here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Totals {
    pub(crate) local: Count,
    pub(crate) both: Count,
    pub(crate) cloud: Count,
    /// The bytes here of the items in both places that aren't pinned: those whose copy was
    /// checked by its content, and by its size alone.
    pub(crate) checked: u64,
    pub(crate) by_size: u64,
}

/// One item as [`Totals`] has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counted {
    state: &'static str,
    bytes: u64,
    pinned: bool,
    by_size: bool,
}

impl Counted {
    fn of(e: &Entry) -> Counted {
        let a = e.archived.as_ref().or(e.copy.as_ref());
        Counted {
            state: e.cloud_state(),
            bytes: a.map_or(e.size, |a| a.bytes(e.size)),
            pinned: e.pinned,
            by_size: e.cloud_verified() == Some(BY_SIZE),
        }
    }

    /// The bytes its drop would free, unless it may not be dropped as it is kept.
    fn droppable(&self, checked_only: bool) -> u64 {
        if self.state == BOTH && !self.pinned && !(checked_only && self.by_size) {
            self.bytes
        } else {
            0
        }
    }
}

impl Totals {
    fn change(&mut self, c: &Counted, by: fn(&mut u64, u64)) {
        let n = match c.state {
            CLOUD => &mut self.cloud,
            BOTH => &mut self.both,
            _ => &mut self.local,
        };
        by(&mut n.items, 1);
        by(&mut n.bytes, c.bytes);
        if c.droppable(false) > 0 {
            by(
                if c.by_size {
                    &mut self.by_size
                } else {
                    &mut self.checked
                },
                c.bytes,
            );
        }
    }
}

impl Index {
    /// Item `id` counted as it is now ([`Index::totals`]): after every change to it. (Each
    /// change told on the feed does, and so do [`put`](Self::put) and [`take`](Self::take).)
    pub(crate) fn recount(&mut self, id: &str) {
        let now = self.items.get(id).map(Counted::of);
        let was = match now {
            Some(n) => self.counted.insert(id.to_owned(), n),
            None => self.counted.remove(id),
        };
        if was == now {
            return;
        }
        if let Some(c) = was {
            self.totals.change(&c, |n, x| *n = n.saturating_sub(x));
        }
        if let Some(c) = now {
            self.totals.change(&c, |n, x| *n += x);
        }
    }

    /// The bytes dropping item `id` here would free by how it is kept (`checked_only`: only
    /// where its copy was checked by its content).
    pub(crate) fn droppable(&self, id: &str, checked_only: bool) -> u64 {
        self.counted
            .get(id)
            .map_or(0, |c| c.droppable(checked_only))
    }

    /// The disk folder `folder` of the library is on now (that of the nearest folder above it
    /// that is there, when it isn't); `None`: not to be told. A disk mounted at a folder in the
    /// library and gone again leaves that folder there, empty: what is missing in it then isn't
    /// deleted. (A folder mounted elsewhere through a link isn't looked into at all.)
    pub(crate) fn disk_of(&self, folder: &str) -> Option<OnDisk> {
        let device = |folder: &str| -> io::Result<Option<u64>> {
            let at = if folder.is_empty() {
                self.dir.clone()
            } else {
                self.dir.join(folder)
            };
            let m = std::fs::metadata(at)?;
            if m.is_dir() {
                Ok(device_of(&m))
            } else {
                Err(io::ErrorKind::NotADirectory.into())
            }
        };
        let up = |f: &str| f.rsplit_once('/').map_or("", |(u, _)| u).to_owned();
        if folder.starts_with('@') {
            return None;
        }
        let own = device("").ok()?;
        let mut at = folder.to_owned();
        let dev = loop {
            match device(&at) {
                Ok(d) => break d,
                Err(e) if e.kind() == io::ErrorKind::NotFound && !at.is_empty() => at = up(&at),
                Err(_) => return None,
            }
        };
        if dev == own {
            return Some(OnDisk::default());
        }
        while !at.is_empty() && device(&up(&at)).ok()? == dev {
            at = up(&at);
        }
        Some(OnDisk {
            folder: at,
            device: dev?,
        })
    }

    /// The disk the item at library path `path` has its bytes on now: a recording's own
    /// folder's, else that of the folder it is in.
    pub(crate) fn disk_of_item(&self, path: &str, recording: bool) -> Option<OnDisk> {
        self.disk_of(if recording {
            path
        } else {
            path.rsplit_once('/').map_or("", |(f, _)| f)
        })
    }

    /// Refused while the disk that `e`, an item in both places, had its file on isn't at its
    /// folder: what is missing there says nothing of the file. (Not known which it was: `Ok`.)
    pub(crate) fn copys_disk_is_there(&self, e: &Entry) -> Result<(), Refusal> {
        let was = e.copy.as_ref().and_then(|a| a.disk.as_ref());
        let recording = e.kind == crate::recording::KIND;
        if was.is_none() || self.disk_of_item(&e.path, recording).as_ref() == was {
            return Ok(());
        }
        Err(Code::Busy.why("the disk its file is on isn't there now: its copy stays"))
    }

    /// The copy `a` of item `id`, which has other bytes now, kept as a version of it
    /// ([`Replaced::in_store`]): its objects stay in the bucket for the trash's days, and are
    /// deleted once the version is gone ([`purge_trash`](Self::purge_trash)). Nothing is ever
    /// sent over them: each upload has a key of its own.
    pub(crate) fn keep_old_copy(&mut self, a: &Archived, id: &str) {
        let Some(e) = self.items.get(id) else {
            return self.let_go_of_copy(a, id);
        };
        let mut was = e.to_json();
        was["size"] = json!(a.bytes(e.size));
        if let [f] = &a.files[..]
            && f.file.is_empty()
        {
            was["mtime"] = json!(f.mtime);
            was["sha256"] = json!(f.sha256);
        }
        if let Some(o) = was.as_object_mut() {
            // (Those say something of the file it has now.)
            for k in ["unsettled", "sha_here", "ends", "archived"] {
                o.remove(k);
            }
        }
        was["store"] = a.to_json();
        if let Some((location, folder)) = &self.archive_place {
            was["store"]["location"] = json!(location);
            was["store"]["folder"] = json!(folder);
        }
        self.keep_replaced("item", id, was, "");
    }

    /// The objects of `a`, a copy of item `id` that it needs no more, noted to be deleted:
    /// those that are this library's to delete ([`may_delete_object`](Self::may_delete_object)).
    pub(crate) fn let_go_of_copy(&mut self, a: &Archived, id: &str) {
        self.note_objects(a, id, None);
    }

    /// [`let_go_of_copy`](Self::let_go_of_copy); `item`: deleted only while that item has its
    /// bytes elsewhere ([`has_its_bytes`](Self::has_its_bytes)).
    fn note_objects(&mut self, a: &Archived, id: &str, item: Option<&str>) {
        if !self.may_delete_object(a, id) {
            return;
        }
        let place = self.archive_place.clone();
        for key in objects_of(a) {
            self.note_unneeded_of(key, place.clone(), item.map(str::to_owned));
        }
    }

    /// Item `id`'s copy taken from it when it is of other bytes than the item has now: the
    /// item is only here again, the copy kept as a version of it. Whether it was.
    pub(super) fn drop_stale_copy(&mut self, id: &str) -> bool {
        let Some(e) = self.items.get(id).filter(|e| e.copy.is_some()) else {
            return false;
        };
        let stale = !e.copy_is_its_own()
            || (e.kind == crate::recording::KIND && self.sound_now(e) == SoundNow::Changed);
        stale && self.copy_of_before(id)
    }

    /// Item `id`, whose file has other bytes than were sent, has no copy any more: what it had
    /// is kept as a version ([`keep_old_copy`](Self::keep_old_copy)). Whether it had one.
    pub(crate) fn copy_of_before(&mut self, id: &str) -> bool {
        let Some(a) = self.items.get_mut(id).and_then(|e| e.copy.take()) else {
            return false;
        };
        self.keep_old_copy(&a, id);
        self.recount(id);
        true
    }

    /// Archived item `id` in both places from now on: its file, read to have its bytes, is at
    /// its place with the time `mtime`, and its object is kept as its copy. Told as `restored`
    /// with `copy`. `false`: it isn't one that can be (nothing changed).
    pub(crate) fn back_as_both(&mut self, id: &str, mtime: u64) -> bool {
        let Some((path, recording)) = self
            .items
            .get(id)
            .map(|e| (e.path.clone(), e.kind == crate::recording::KIND))
        else {
            return false;
        };
        let disk = self.disk_of_item(&path, recording);
        let Some(e) = self.items.get_mut(id) else {
            return false;
        };
        let own = e.sha256.clone().map(|sha256| ArchivedFile {
            file: String::new(),
            size: e.size,
            mtime,
            sha256,
        });
        if own.is_none() && !recording {
            return false;
        }
        let Some(a) = e.archived.take() else {
            return false;
        };
        let mut a = a.into_copy(own.filter(|_| !recording));
        a.disk = disk;
        e.copy = Some(a);
        e.mtime = mtime;
        if !recording {
            (e.unsettled, e.sha_here) = (false, true);
        }
        e.rev += 1;
        // (Read now: the rule leaves it for its days again.)
        e.used = idn_common::epoch::secs();
        self.tell("restored", id, Some(json!({"copy": true})));
        true
    }

    /// Item `id` has no copy any more, its objects noted to be deleted. What the copy was.
    pub(crate) fn forget_copy(&mut self, id: &str) -> Option<Archived> {
        let a = self.items.get_mut(id)?.copy.take()?;
        self.let_go_of_copy(&a, id);
        self.recount(id);
        Some(a)
    }

    /// [`forget_copy`](Self::forget_copy) as someone asked, item `id`'s file just read and found
    /// good: its objects are deleted only while that file is still to be seen then.
    pub(crate) fn forget_copy_asked(&mut self, id: &str) -> Option<Archived> {
        let a = self.items.get_mut(id)?.copy.take()?;
        self.note_objects(&a, id, Some(id));
        self.recount(id);
        Some(a)
    }

    /// `e` as it is about to be an item: without a copy of other bytes. What it had then.
    pub(super) fn without_stale_copy(e: &mut Entry) -> Option<Archived> {
        if e.archived.is_none() && e.copy_is_its_own() {
            return None;
        }
        let a = e.copy.take()?;
        // (Archived under the same key: the object is still its own.)
        let its = e.archived.as_ref().is_some_and(|x| x.key == a.key);
        (!its).then_some(a)
    }

    /// The sound files of recording `e` against those of its copy.
    fn sound_now(&self, e: &Entry) -> SoundNow {
        let (Some(a), Some(dir)) = (&e.copy, self.full(&e.path)) else {
            return SoundNow::Same;
        };
        let here = crate::archive::sound_files(&dir);
        let same = here.iter().all(|(file, _)| {
            a.files
                .iter()
                .any(|f| f.file == *file && is_as_kept(&dir.join(file), f))
        });
        match (same, here.len() == a.files.len()) {
            (false, _) => SoundNow::Changed,
            (true, true) => SoundNow::Same,
            (true, false) => SoundNow::Fewer,
        }
    }

    /// Whether the file of `e`, an item in both places, is known to be gone: the folder it was
    /// in is on the disk it was on, and it isn't there. Not while that disk is away, nor when
    /// it isn't known which it was, nor while a restore may still bring it.
    pub(super) fn known_gone(&self, e: &Entry) -> bool {
        // (Nor of one in an indexed folder, whose disk is never known: not even looked at.)
        if self.restoring || e.path.starts_with('@') {
            return false;
        }
        let recording = e.kind == crate::recording::KIND;
        let was = e.copy.as_ref().and_then(|a| a.disk.as_ref());
        let there = |p: &Path| match p.symlink_metadata() {
            Ok(_) => Some(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        };
        let gone = if recording {
            self.sound_now(e) == SoundNow::Fewer
        } else {
            self.full(&e.path).is_some_and(|f| there(&f) == Some(false))
        };
        gone && was.is_some() && self.disk_of_item(&e.path, recording).as_ref() == was
    }

    /// `e`, an item that was in both places and whose file here is known to be gone, put among
    /// the items as one whose bytes are only in the bucket; told as `archived` with
    /// `file_gone`, and counted for the archive's status.
    pub(super) fn put_as_cloud(&mut self, mut e: Entry) {
        if !e.only_in_cloud(idn_common::epoch::secs()) {
            return self.put(e);
        }
        let bytes = e.archived.as_ref().map_or(0, |a| a.bytes(0));
        // (A recording is listed with its sound's bytes, as one archived.)
        e.size = e.size.max(bytes);
        let id = e.id.clone();
        let detail = e
            .archived
            .as_ref()
            .map(|a| json!({"key": a.key, "at": a.at, "file_gone": true}));
        e.rev += 1;
        self.put(e);
        self.tell("archived", &id, detail);
        self.files_gone += 1;
    }

    /// A restore into the library ended, whole or not: each item in both places whose file
    /// isn't here is one only in the bucket, those the restore was to bring back too. (A
    /// restore run again fetches the files that are still owed, and the item is in both places
    /// once more.) Whether any was.
    pub(crate) fn restore_over(&mut self) -> bool {
        if !std::mem::take(&mut self.restoring) || !self.folder_is_same() {
            return false;
        }
        let was = self.files_gone;
        let (away, kept): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.gone)
            .into_iter()
            .partition(|(e, _, back)| {
                // (One whose indexed folder doesn't answer may be there.)
                let gone = |f: PathBuf| matches!(self.seen(&f), Ok(None));
                *back && e.copy.is_some() && self.full(&e.path).is_some_and(gone)
            });
        self.gone = kept;
        for (e, ..) in away {
            self.let_go_of(e);
        }
        let ids: Vec<String> = self
            .items
            .values()
            .filter(|e| e.copy.is_some() && self.known_gone(e))
            .map(|e| e.id.clone())
            .collect();
        for id in ids {
            if let Some(e) = self.take(&id) {
                self.put_as_cloud(e);
            }
        }
        self.files_gone != was
    }

    /// Every item's objects this library's own from now on, to delete once it needs them no
    /// more, those of items taken from a copy of a library ([`Archived::from_copy`]) too:
    /// those here, in the trash, kept aside and kept as versions. How many that changed.
    pub(crate) fn take_over(&mut self) -> usize {
        let own = |e: &mut Entry| {
            let mut any = false;
            for a in [&mut e.archived, &mut e.copy].into_iter().flatten() {
                any |= std::mem::take(&mut a.from_copy);
            }
            any
        };
        let mut ids = Vec::new();
        for e in self.items.values_mut() {
            if own(e) {
                ids.push(e.id.clone());
            }
        }
        let trashed = self.trash.values_mut().map(|t| &mut t.entry);
        let aside = self.gone.iter_mut().map(|(e, ..)| e);
        let mut n = ids.len();
        for e in trashed.chain(aside) {
            n += usize::from(own(e));
        }
        for r in self.replaced.values_mut().filter(|r| r.in_store()) {
            let taken = r.was["store"]
                .as_object_mut()
                .and_then(|s| s.remove("from_copy"));
            n += usize::from(taken.is_some());
        }
        // (What is written of them is what changed.)
        for id in ids {
            self.note("changed", &id);
        }
        n
    }

    /// The recordings only in the bucket whose sound files are all in their folders again, by
    /// their names and sizes, and no others: to be read, with the index let go, before they
    /// are taken for in both places ([`sound_back`](Self::sound_back)).
    pub(crate) fn sound_there(&self) -> Vec<SoundBack> {
        self.items
            .values()
            .filter(|e| e.kind == crate::recording::KIND)
            .filter_map(|e| {
                let a = e.archived.as_ref().filter(|a| !a.files.is_empty())?;
                // (Its manifest gone with its folder: a restore puts that back.)
                let dir = self
                    .full(&e.path)
                    .filter(|d| crate::recording::is_recording(d))?;
                let now = |f: &ArchivedFile| {
                    let m = std::fs::metadata(dir.join(&f.file)).ok()?;
                    (m.is_file() && m.len() == f.size).then(|| ArchivedFile {
                        mtime: mtime_of(&m),
                        ..f.clone()
                    })
                };
                let files = a.files.iter().map(now).collect::<Option<Vec<_>>>()?;
                (crate::archive::sound_files(&dir).len() == files.len()).then(|| SoundBack {
                    id: e.id.clone(),
                    key: a.key.clone(),
                    dir,
                    files,
                })
            })
            .collect()
    }

    /// The sound of recording `x`, read to have the bytes in the bucket, is in its folder
    /// again: in both places. `false`: it or its files changed since.
    pub(crate) fn sound_back(&mut self, x: &SoundBack) -> bool {
        let there = x.files.iter().all(|f| is_as_kept(&x.dir.join(&f.file), f));
        let Some(e) = self.items.get_mut(&x.id) else {
            return false;
        };
        let mtime = e.mtime;
        let Some(a) = e.archived.as_mut().filter(|a| a.key == x.key && there) else {
            return false;
        };
        a.files.clone_from(&x.files);
        self.back_as_both(&x.id, mtime)
    }

    /// An item kept aside being let go of (`e`): one with a copy in the bucket is not lost with
    /// its file: among the items again, only in the bucket.
    pub(super) fn let_go_of(&mut self, mut e: Entry) {
        if e.copy.is_none() || self.known(&e.id) {
            return;
        }
        let path = match self.free_place_asked(&e.path) {
            Ok(Some(p)) => p,
            Ok(None) => return,
            // (Its indexed folder doesn't answer: kept aside still.)
            Err(_) => {
                self.gone.push_back((e, idn_common::epoch::secs(), false));
                return;
            }
        };
        e.path = path;
        self.put_as_cloud(e);
    }
}
