//! The switcher's folder: every file of what it keeps between runs is written and read
//! here. One write at a time, each file whole or not at all, for this account only where
//! it can hold a secret. A save that fails is said and stays among the problems until that
//! file is saved again. A file that is there but can't be read is never saved over
//! ([`HELD_FILES`], [`READ_FILES`]). What the state shows of the files is read once, and
//! again after a write: nothing but the switcher writes them while it runs.

use super::*;
use idn_common::code::Code;
use idn_common::fsutil::{Saved, disk_of, read_saved};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicU64, Ordering};

/// The files that never hold a secret, left as readable as the folder has them. Any other
/// is for this account only (inputs' and titles' addresses hold passwords, a show's cues
/// and the destinations stream keys).
const OPEN_FILES: &[&str] = &[
    SCREENS_FILE,
    MONITOR_FILE,
    CHROMA_FILE,
    MIXING_FILE,
    CLOCK_FILE,
    DELAY_MEMORY_FILE,
    NETWORK_FILE,
    RECORDINGS_FILE,
    TIMERS_FILE,
    super::format::FORMAT_FILE,
    SETUP_CURRENT,
    SETUP_LOADING,
];

/// The files read at the start and held in memory from then on ([`SETTING_FILES`] too). One
/// that couldn't be read then is not saved, as what is in memory never was what it holds: it
/// is a problem until it is taken ([`Service::keep_unread_tried`]), or a setup takes its
/// place.
const HELD_FILES: &[&str] = &[
    SOURCES_FILE,
    GLOBALS_FILE,
    SCENES_FILE,
    MIXES_FILE,
    MULTIVIEW_FILE,
    TIMERS_FILE,
    SHOW_FILE,
    SCREENS_FILE,
    MONITOR_FILE,
    CHROMA_FILE,
    MIXING_FILE,
    CLOCK_FILE,
    DELAY_MEMORY_FILE,
    NETWORK_FILE,
    RECORDINGS_FILE,
    super::kept_program::PROGRAM_FILE,
];

/// The files read again at each use and before each change: a change is refused while one
/// can't be read.
const READ_FILES: &[&str] = &[
    SHOWS_FILE,
    TEMPLATES_FILE,
    super::destinations::DESTINATIONS_FILE,
];

fn held(name: &str) -> bool {
    HELD_FILES.contains(&name) || SETTING_FILES.contains(&name)
}

/// What a file that couldn't be read at the start says of itself.
fn again(why: &str) -> String {
    format!("{why}; it is tried again, and taken once it can be read")
}

/// How many folders deep the disk mounted nearest above `dir`, or at it, is: more than before
/// when a disk came at or under where one was, less when one went. 1: none is told.
fn mounted_at(dir: &Path) -> usize {
    let at = dir
        .ancestors()
        .find(|p| idn_common::fsutil::is_mount_point(p));
    at.map_or(1, |p| p.components().count() + 1)
}

/// A service's folder and the files in it, each by its name (`setups/NAME.json` a setup).
pub(super) struct Store {
    dir: PathBuf,
    /// The disk the folder was on at the start ([`disk_of`]; `None`: not known).
    disk: Mutex<Option<u64>>,
    /// How deep the disk mounted nearest above the folder (or at it) was then
    /// ([`mounted_at`]).
    mounted: Mutex<usize>,
    /// Held while something kept is looked at and written: an older look never goes over a
    /// newer one. (Taken after the show's lock, never before it.)
    one: Mutex<()>,
    /// The files whose last save failed, and why.
    unsaved: Mutex<BTreeMap<String, String>>,
    /// The files there that couldn't be read, and why: not written.
    unread: Mutex<BTreeMap<String, String>>,
    /// Those of them this run doesn't take, though they can be read
    /// ([`leave_alone`](Self::leave_alone)).
    left: Mutex<BTreeSet<String>>,
    /// The held files whose content was read, and those written, by this run.
    read: Mutex<BTreeSet<String>>,
    written: Mutex<BTreeSet<String>>,
    /// What the state shows of the files ([`shown`](Self::shown)).
    shown: Mutex<BTreeMap<&'static str, Arc<Value>>>,
    /// The service's count of changes: the clients hear of a problem that comes or goes.
    changed: Arc<AtomicU64>,
    /// The files whose write fails, for the tests: one file's own failure, the one before it
    /// still there to be read.
    #[cfg(test)]
    pub(super) refused: Mutex<std::collections::BTreeSet<String>>,
}

/// The one save under way: what is kept is looked at and written while this is held.
pub(super) struct Saving<'a> {
    store: &'a Store,
    _one: MutexGuard<'a, ()>,
}

impl Store {
    pub(super) fn new(dir: PathBuf, changed: Arc<AtomicU64>) -> Store {
        Store {
            disk: Mutex::new(disk_of(&dir)),
            mounted: Mutex::new(mounted_at(&dir)),
            dir,
            one: Mutex::new(()),
            unsaved: Mutex::default(),
            unread: Mutex::default(),
            left: Mutex::default(),
            read: Mutex::default(),
            written: Mutex::default(),
            shown: Mutex::default(),
            changed,
            #[cfg(test)]
            refused: Mutex::default(),
        }
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        name.split('/').fold(self.dir.clone(), |d, n| d.join(n))
    }

    /// Waits for the save under way, and holds the next ones up until this is dropped.
    pub(super) fn saving(&self) -> Saving<'_> {
        Saving {
            store: self,
            _one: self.one.lock_ok(),
        }
    }

    /// [`Saving::write`] of what the caller holds still itself.
    pub(super) fn write(&self, name: &str, v: &Value) -> Result<(), String> {
        self.saving().write(name, v)
    }

    /// [`Saving::keep`] of what the caller holds still itself.
    pub(super) fn keep(&self, name: &str, v: &Value) -> bool {
        self.saving().keep(name, v)
    }

    /// Removes the file `name`.
    pub(super) fn remove(&self, name: &str) -> io::Result<()> {
        let _saving = self.saving();
        let gone = std::fs::remove_file(self.path(name));
        self.forget(name);
        gone
    }

    /// The file `name` as saved: `None` when there is none, or (said in the log, the file
    /// set aside) when it can't be read or parsed as `T`.
    pub(super) fn load<T: serde::de::DeserializeOwned>(&self, name: &str) -> Option<T> {
        if held(name) || READ_FILES.contains(&name) {
            return self.read(name).ok().flatten();
        }
        load_state(&self.path(name))
    }

    /// One of [`HELD_FILES`] or [`READ_FILES`] as saved: `None` when there is none. The error
    /// (said in the log, once): it was damaged, and is set aside; or it can't be read now, and
    /// isn't written until it is.
    pub(super) fn read<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
    ) -> Result<Option<T>, String> {
        let path = self.path(name);
        let say = |why: &str| idn_open_protocol::log::log(&format!("switcher: {why}"));
        let read = match read_saved(&path, |b| serde_json::from_slice(b).ok()) {
            Saved::Unread(why) => {
                if idn_common::log::file_trouble(&path, Some(&why)) {
                    say(&why);
                }
                let why = match held(name) {
                    true => again(&why),
                    false => why,
                };
                let was = self.unread.lock_ok().insert(name.to_owned(), why.clone());
                if was.as_ref() != Some(&why) {
                    self.changed.fetch_add(1, Ordering::Relaxed);
                }
                return Err(why);
            }
            Saved::Read(t) => {
                if t.is_some() && held(name) && !self.written.lock_ok().contains(name) {
                    self.read.lock_ok().insert(name.to_owned());
                }
                Ok(t)
            }
            Saved::Damaged(why) => {
                say(&why);
                Err(why)
            }
        };
        idn_common::log::file_trouble(&path, None);
        // (A held one stays unread: what is in memory isn't what it holds.)
        if !held(name) && self.unread.lock_ok().remove(name).is_some() {
            self.changed.fetch_add(1, Ordering::Relaxed);
        }
        read
    }

    /// Whether `name` may be changed: refused with why it couldn't be read.
    pub(super) fn known(&self, name: &str) -> Result<(), String> {
        match self.unread.lock_ok().get(name) {
            Some(why) => Err(why.clone()),
            None => Ok(()),
        }
    }

    /// `name` holds more than what was read of it, and no copy of it could be made (`why`):
    /// it isn't written in this run.
    pub(super) fn leave_alone(&self, name: &str, why: String) {
        self.left.lock_ok().insert(name.to_owned());
        self.unread.lock_ok().insert(name.to_owned(), why);
        self.changed.fetch_add(1, Ordering::Relaxed);
    }

    /// The held files that couldn't be read and are still to be taken, and why.
    pub(super) fn to_take(&self) -> Vec<(String, String)> {
        let left = self.left.lock_ok().clone();
        let unread = self.unread.lock_ok();
        let all = unread.iter().filter(|(n, _)| held(n) && !left.contains(*n));
        all.map(|(n, why)| (n.clone(), why.clone())).collect()
    }

    /// The folder's disk came after the start (it wasn't mounted then): when nothing was ever
    /// read from the folder, the held files there now are those to be taken, and saves go to
    /// that disk from then on. (With something read, the folder was moved under a running
    /// switcher: [`same_disk`](Self::same_disk) refuses to save.)
    pub(super) fn note_late_disk(&self) {
        if !self.read.lock_ok().is_empty() {
            return;
        }
        // (Looked at with nothing held: a share may take its time.)
        let was = *self.disk.lock_ok();
        let Some(now) = disk_of(&self.dir).filter(|now| Some(*now) != was) else {
            return;
        };
        // (A disk that went away leaves the folder on the one above it, mounted less deep:
        // that one didn't come, and a save there would lie beneath the disk once it is back.)
        let deep = mounted_at(&self.dir);
        if deep <= *self.mounted.lock_ok() {
            return;
        }
        // (No save meanwhile: it would go over what is found.)
        let _saving = self.saving();
        let mut disk = self.disk.lock_ok();
        if *disk != was {
            return;
        }
        {
            let mut unread = self.unread.lock_ok();
            for name in HELD_FILES.iter().chain(SETTING_FILES) {
                if self.is_there(name) {
                    let why = "it came with its disk after the switcher had started";
                    unread.insert((*name).to_owned(), again(why));
                }
            }
        }
        *disk = Some(now);
        *self.mounted.lock_ok() = deep;
        self.shown.lock_ok().clear();
        self.changed.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether something has the place of `name`, readable or not.
    fn is_there(&self, name: &str) -> bool {
        std::fs::symlink_metadata(self.path(name))
            .map_or_else(|e| e.kind() != io::ErrorKind::NotFound, |_| true)
    }

    /// Whether the folder is on the disk its files are read from and saved to. (Gone with
    /// its disk, its files would seem to be removed.)
    pub(super) fn on_its_disk(&self) -> bool {
        let was = *self.disk.lock_ok();
        disk_of(&self.dir) == was
    }

    /// Whether what `name` holds was changed in this run (saved, or to be saved).
    pub(super) fn touched(&self, name: &str) -> bool {
        self.unsaved.lock_ok().contains_key(name) || self.written.lock_ok().contains(name)
    }

    /// `name`, which couldn't be read, is taken: it is written again from now on.
    pub(super) fn is_taken(&self, name: &str) {
        if self.left.lock_ok().contains(name) {
            return;
        }
        self.read.lock_ok().insert(name.to_owned());
        self.unread.lock_ok().remove(name);
        self.forget(name);
        self.changed.fetch_add(1, Ordering::Relaxed);
    }

    /// Why the last save of `name` failed, if it did.
    pub(super) fn why_unsaved(&self, name: &str) -> Option<String> {
        self.unsaved.lock_ok().get(name).cloned()
    }

    /// The files whose last save failed and that may be written.
    pub(super) fn to_save_again(&self) -> Vec<String> {
        let unread = self.unread.lock_ok().clone();
        let unsaved = self.unsaved.lock_ok();
        let names = unsaved.keys().filter(|n| !unread.contains_key(*n));
        names.cloned().collect()
    }

    /// Refused when the folder is on another disk than at the start: what is there now was
    /// never read, and a save would go over it. (The disk was mounted after the start: the
    /// setup on it was replaced by the few settings of an empty switcher. One that came to a
    /// folder nothing was read from is looked at first: [`note_late_disk`](Self::note_late_disk).)
    fn same_disk(&self) -> io::Result<()> {
        let now = disk_of(&self.dir);
        let mut disk = self.disk.lock_ok();
        match (*disk, now) {
            (Some(was), Some(now)) if was != now => Err(Code::Busy.io(
                "the switcher's folder is on another disk than when it started: it is read, and \
                 saved in, once the switcher starts again",
            )),
            (None, Some(_))
                if self.read.lock_ok().is_empty()
                    && HELD_FILES
                        .iter()
                        .chain(SETTING_FILES)
                        .any(|f| self.is_there(f)) =>
            {
                Err(Code::Busy.io(
                    "the switcher's folder came after the start: what is saved there is read \
                     first",
                ))
            }
            // (Not there at the start, or not known: made by this save.)
            (None, Some(now)) => {
                *disk = Some(now);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Whether `text`, a command's error, says that a file can't be read ([`Code::Busy`]).
    pub(super) fn says_unread(&self, text: &str) -> bool {
        self.unread
            .lock_ok()
            .values()
            .any(|why| text.contains(why.as_str()))
    }

    /// Before a setup takes the place of what is here: its files that couldn't be read at the
    /// start copied aside, to be written from now on; refused while one still can't be read.
    pub(super) fn make_way(&self) -> Result<(), String> {
        for name in SETUP_FILES {
            self.known(name).or_else(|why| {
                match idn_common::fsutil::copy_aside(&self.path(name)) {
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return Err(why),
                }
                self.unread.lock_ok().remove(*name);
                Ok(())
            })?;
        }
        Ok(())
    }

    /// [`load`](Self::load), of any JSON.
    pub(super) fn value(&self, name: &str) -> Option<Value> {
        self.load(name)
    }

    /// [`load`](Self::load), of a file that holds a list.
    pub(super) fn list(&self, name: &str) -> Option<Vec<Value>> {
        self.load(name)
    }

    /// What the state shows of `name` (a file, or the setups' folder), as `read` made it
    /// the first time, and does again once that was written. `read` takes nothing else
    /// from here.
    pub(super) fn shown(
        &self,
        name: &'static str,
        read: impl FnOnce(&Store) -> Value,
    ) -> Arc<Value> {
        // (Held while it is read: a write meanwhile lets go of it after.)
        let mut shown = self.shown.lock_ok();
        if let Some(v) = shown.get(name) {
            return v.clone();
        }
        let v = Arc::new(read(self));
        // (One that can't be read is read again the next time.)
        if self.known(name).is_ok() {
            shown.insert(name, v.clone());
        }
        v
    }

    /// Lets go of what the state shows of `name` (of the setups' folder, for a setup).
    pub(super) fn forget(&self, name: &str) {
        let of = name.split('/').next().unwrap_or(name);
        self.shown.lock_ok().remove(of);
    }

    /// The files that couldn't be saved, or aren't as they couldn't be read, as problems
    /// (§S.37).
    pub(super) fn problems(&self) -> Vec<Value> {
        let unread = self.unread.lock_ok().clone();
        let mut all = self.unsaved.lock_ok().clone();
        all.extend(unread.clone());
        all.iter()
            .map(|(file, e)| match unread.contains_key(file) {
                true => problems::state_not_read(file, e),
                false => problems::state_not_saved(file, e),
            })
            .collect()
    }

    fn put(&self, name: &str, data: &[u8]) -> io::Result<()> {
        self.known(name).map_err(|why| Code::Busy.io(why))?;
        self.same_disk()?;
        #[cfg(test)]
        if self.refused.lock_ok().contains(name) {
            return Err(Code::NoRoom.io("no room for it"));
        }
        let path = self.path(name);
        // Whole or not at all: written in place, a crash mid-write lost the inputs.
        if OPEN_FILES.contains(&name) {
            idn_common::fsutil::write_atomic(&path, data)?;
        } else {
            idn_common::fsutil::write_private(&path, data)?;
        }
        self.forget(name);
        self.written.lock_ok().insert(name.to_owned());
        if self.unsaved.lock_ok().remove(name).is_some() {
            idn_open_protocol::log::log(&format!("switcher: {name} is saved again"));
            self.changed.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Notes that `name` couldn't be saved; said in the log once, until it is saved again.
    fn not_saved(&self, name: &str, e: String) {
        let was = self.unsaved.lock_ok().insert(name.to_owned(), e.clone());
        if was.is_none() {
            idn_open_protocol::log::log(&format!(
                "switcher: {name} couldn't be saved: {e} (what is kept there is out of date)"
            ));
        }
        if was.as_ref() != Some(&e) {
            self.changed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Saving<'_> {
    /// Writes `name`, for a caller that answers why it couldn't and then changes nothing.
    pub(super) fn write_bytes(&self, name: &str, data: &[u8]) -> io::Result<()> {
        self.store.put(name, data)
    }

    /// [`write_bytes`](Self::write_bytes), of JSON.
    pub(super) fn write(&self, name: &str, v: &Value) -> Result<(), String> {
        self.write_bytes(name, v.to_string().as_bytes())
            .map_err(|e| format!("saving {name}: {e}"))
    }

    /// Writes `name`, for what has changed already: a failure is said and is a problem
    /// until the file is saved. Whether it was written.
    pub(super) fn keep_bytes(&self, name: &str, data: &[u8]) -> bool {
        match self.store.put(name, data) {
            Ok(()) => true,
            Err(e) => {
                self.store.not_saved(name, e.to_string());
                false
            }
        }
    }

    /// [`keep_bytes`](Self::keep_bytes), of JSON.
    pub(super) fn keep(&self, name: &str, v: &Value) -> bool {
        self.keep_bytes(name, v.to_string().as_bytes())
    }
}

/// A saved file read back as `T`: `None` when there is none, or (said in the log, the
/// file set aside, so the next save can't write over it) when it can't be read.
pub(super) fn load_state<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    idn_common::fsutil::load_json(path).unwrap_or_else(|e| {
        idn_open_protocol::log::log(&format!("switcher: {e}"));
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> Store {
        Store::new(dir.to_path_buf(), Arc::default())
    }

    /// A save that fails is one problem, however often it is tried, and none once the file
    /// is saved, by whichever way.
    #[test]
    fn a_failed_save_is_a_problem_until_the_next_works() {
        let dir = idn_common::testing::TempDir::new("switcher-store-fails");
        let s = store(&dir);
        // (A folder in the file's place, not empty: nothing can take its name.)
        for name in [CLOCK_FILE, SCENES_FILE] {
            std::fs::create_dir_all(dir.join(name).join("in-the-way")).unwrap();
            assert!(!s.keep(name, &json!([])));
            assert!(!s.keep(name, &json!([1])));
        }
        let files = |s: &Store| -> Vec<Value> {
            s.problems()
                .iter()
                .map(|p| {
                    assert_eq!(p["problem"], "state_not_saved");
                    assert!(!p["error"].as_str().unwrap().is_empty());
                    p["file"].clone()
                })
                .collect()
        };
        assert_eq!(files(&s), [CLOCK_FILE, SCENES_FILE]);
        assert!(s.changed.load(Ordering::Relaxed) >= 2);
        // One that is answered is no problem of its own.
        assert!(s.write(SHOWS_FILE, &json!({})).is_ok());
        std::fs::remove_dir_all(dir.join(CLOCK_FILE)).unwrap();
        std::fs::remove_dir_all(dir.join(SCENES_FILE)).unwrap();
        assert!(s.keep(CLOCK_FILE, &json!([])));
        assert_eq!(files(&s), [SCENES_FILE]);
        assert!(s.write(SCENES_FILE, &json!([])).is_ok());
        assert!(s.problems().is_empty());
        assert_eq!(s.list(SCENES_FILE), Some(Vec::new()));
    }

    /// A file that can't be read (a folder in its place) is not saved over. One held in
    /// memory is a problem, and not saved even once it can be read, until it is taken or a
    /// setup takes its place (what it held copied aside); one read at each use is changed
    /// again as soon as it can be.
    #[test]
    fn a_file_that_cant_be_read_is_not_saved_over() {
        let dir = idn_common::testing::TempDir::new("switcher-store-unread");
        let s = store(&dir);
        let (scenes, shows) = (dir.join(SCENES_FILE), dir.join(SHOWS_FILE));
        for file in [&scenes, &shows] {
            std::fs::create_dir(file).unwrap();
        }
        assert_eq!((s.list(SCENES_FILE), s.value(SHOWS_FILE)), (None, None));
        assert!(!s.keep(SCENES_FILE, &json!([])));
        let e = s.write(SHOWS_FILE, &json!({})).unwrap_err();
        assert!(s.says_unread(&e) && !s.says_unread("no show \"A\""), "{e}");
        assert_eq!(s.problems().len(), 2);
        assert!(s.make_way().is_err());
        assert!(scenes.is_dir() && shows.is_dir());

        for (file, text) in [(&scenes, "[1]"), (&shows, r#"{"A": 1}"#)] {
            std::fs::remove_dir(file).unwrap();
            std::fs::write(file, text).unwrap();
        }
        assert_eq!(s.value(SHOWS_FILE), Some(json!({"A": 1})));
        s.write(SHOWS_FILE, &json!({"A": 1, "B": 2})).unwrap();
        assert!(!s.keep(SCENES_FILE, &json!([])));
        assert_eq!(s.list(SCENES_FILE), Some(vec![json!(1)]));
        assert!(
            !s.keep(SCENES_FILE, &json!([])),
            "memory isn't what it holds"
        );
        s.make_way().unwrap();
        assert_eq!(idn_common::fsutil::set_aside_copies(&scenes).len(), 1);
        assert!(s.keep(SCENES_FILE, &json!([2])));
        assert!(s.problems().is_empty());
    }

    /// The disk of a folder nothing was read from came later: its files are to be taken, not
    /// written over, and are written once they are; the other files are at once.
    #[test]
    fn files_that_come_with_their_disk_are_to_be_taken() {
        let dir = idn_common::testing::TempDir::new("switcher-store-late-disk");
        let s = store(&dir);
        if s.disk.lock_ok().is_none() {
            return idn_common::testing::skip("a system that numbers its disks", "none here");
        }
        assert_eq!(s.list(SCENES_FILE), None);
        assert!(s.keep(CLOCK_FILE, &json!([1])));
        *s.disk.lock_ok() = Some(u64::MAX);
        std::fs::write(dir.join(SCENES_FILE), "[1]").unwrap();
        std::fs::remove_file(dir.join(CLOCK_FILE)).unwrap();
        assert!(!s.keep(SCENES_FILE, &json!([])));
        let names = || -> Vec<String> { s.to_take().into_iter().map(|t| t.0).collect() };
        // The disk went, and the folder is on the one above it: that one didn't come.
        *s.mounted.lock_ok() = usize::MAX;
        s.note_late_disk();
        assert!(names().is_empty() && !s.keep(CLOCK_FILE, &json!([2])));
        *s.mounted.lock_ok() = 0;
        s.note_late_disk();
        assert_eq!(names(), [SCENES_FILE]);
        assert!(!s.keep(SCENES_FILE, &json!([])));
        assert!(s.keep(CLOCK_FILE, &json!([2])));
        assert!(s.touched(SCENES_FILE) && s.touched(CLOCK_FILE) && !s.touched(SHOW_FILE));
        s.is_taken(SCENES_FILE);
        assert!(names().is_empty());
        assert!(s.keep(SCENES_FILE, &json!([1, 2])));
        // With something read, another disk is not saved on.
        *s.disk.lock_ok() = Some(u64::MAX);
        s.note_late_disk();
        assert!(!s.keep(SCENES_FILE, &json!([])));
    }

    /// A folder that is on another disk than at the start isn't saved in; the files that
    /// couldn't be saved are those to save again, but for one that isn't to be written.
    #[cfg(unix)]
    #[test]
    fn a_folder_on_another_disk_is_not_saved_in() {
        let dir = idn_common::testing::TempDir::new("switcher-store-disk");
        let s = store(&dir);
        assert!(s.keep(CLOCK_FILE, &json!([1])));
        let disk = s.disk.lock_ok().replace(u64::MAX);
        assert!(!s.keep(CLOCK_FILE, &json!([2])));
        assert!(s.why_unsaved(CLOCK_FILE).unwrap().contains("another disk"));
        assert!(!s.keep(SHOW_FILE, &json!({})));
        *s.disk.lock_ok() = disk;
        assert_eq!(s.list(CLOCK_FILE), Some(vec![json!(1)]));
        s.leave_alone(SHOW_FILE, "no copy".into());
        assert_eq!(s.to_save_again(), [CLOCK_FILE]);
        assert!(s.keep(CLOCK_FILE, &json!([2])));
        assert!(s.to_save_again().is_empty());
        assert!(!s.keep(SHOW_FILE, &json!({})));
    }

    /// What the state shows is read once, and again after a write or a removal.
    #[test]
    fn what_is_shown_is_read_again_after_a_write() {
        let dir = idn_common::testing::TempDir::new("switcher-store-shown");
        let s = store(&dir);
        let reads = std::cell::Cell::new(0);
        let shown = |name: &'static str| {
            let read = |s: &Store| {
                reads.set(reads.get() + 1);
                s.value(name).unwrap_or(Value::Null)
            };
            s.shown(name, read)
        };
        assert!(shown(SHOWS_FILE).is_null() && shown(SHOWS_FILE).is_null());
        assert_eq!(reads.get(), 1);
        s.write(SHOWS_FILE, &json!({"a": 1})).unwrap();
        assert_eq!(*shown(SHOWS_FILE), json!({"a": 1}));
        assert_eq!(*shown(SHOWS_FILE), json!({"a": 1}));
        assert_eq!(reads.get(), 2);
        s.remove(SHOWS_FILE).unwrap();
        assert!(shown(SHOWS_FILE).is_null());
        // A setup's file is of the setups' folder.
        let list = || s.shown(SETUPS_DIR, |s| json!(s.path(SETUPS_DIR).exists()));
        assert_eq!(*list(), false);
        s.write("setups/A.json", &json!({})).unwrap();
        assert_eq!(*list(), true);
    }

    /// A file that can hold a secret is this account's only.
    #[cfg(unix)]
    #[test]
    fn files_with_secrets_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = idn_common::testing::TempDir::new("switcher-store-private");
        let s = store(&dir);
        for name in SETUP_FILES.iter().copied().chain([
            SHOWS_FILE,
            TEMPLATES_FILE,
            PCO_FILE,
            super::super::destinations::DESTINATIONS_FILE,
            super::super::after_crash::RUNNING_FILE,
            "setups/A.json",
        ]) {
            assert!(s.keep(name, &json!({})));
            let mode = std::fs::metadata(s.path(name)).unwrap().permissions();
            let private = mode.mode() & 0o077 == 0;
            assert!(private || OPEN_FILES.contains(&name), "{name}");
        }
    }
}
