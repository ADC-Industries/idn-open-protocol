//! The switcher's folder: every file of what it keeps between runs is written and read
//! here. One write at a time, each file whole or not at all, for this account only where
//! it can hold a secret. A save that fails is said and stays among the problems until that
//! file is saved again. What the state shows of the files is read once, and again after a
//! write: nothing but the switcher writes them while it runs.

use super::*;
use std::collections::BTreeMap;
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
    CLOCK_FILE,
    TIMERS_FILE,
    super::format::FORMAT_FILE,
    SETUP_CURRENT,
];

/// A service's folder and the files in it, each by its name (`setups/NAME.json` a setup).
pub(super) struct Store {
    dir: PathBuf,
    /// Held while something kept is looked at and written: an older look never goes over a
    /// newer one. (Taken after the show's lock, never before it.)
    one: Mutex<()>,
    /// The files whose last save failed, and why.
    unsaved: Mutex<BTreeMap<String, String>>,
    /// What the state shows of the files ([`shown`](Self::shown)).
    shown: Mutex<BTreeMap<&'static str, Arc<Value>>>,
    /// The service's count of changes: the clients hear of a problem that comes or goes.
    changed: Arc<AtomicU64>,
}

/// The one save under way: what is kept is looked at and written while this is held.
pub(super) struct Saving<'a> {
    store: &'a Store,
    _one: MutexGuard<'a, ()>,
}

impl Store {
    pub(super) fn new(dir: PathBuf, changed: Arc<AtomicU64>) -> Store {
        Store {
            dir,
            one: Mutex::new(()),
            unsaved: Mutex::default(),
            shown: Mutex::default(),
            changed,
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
        load_state(&self.path(name))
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
        shown
            .entry(name)
            .or_insert_with(|| Arc::new(read(self)))
            .clone()
    }

    /// Lets go of what the state shows of `name` (of the setups' folder, for a setup).
    pub(super) fn forget(&self, name: &str) {
        let of = name.split('/').next().unwrap_or(name);
        self.shown.lock_ok().remove(of);
    }

    /// The files that couldn't be saved, as problems (§S.37).
    pub(super) fn problems(&self) -> Vec<Value> {
        self.unsaved
            .lock_ok()
            .iter()
            .map(|(file, e)| problems::state_not_saved(file, e))
            .collect()
    }

    fn put(&self, name: &str, data: &[u8]) -> io::Result<()> {
        let path = self.path(name);
        // Whole or not at all: written in place, a crash mid-write lost the inputs.
        if OPEN_FILES.contains(&name) {
            idn_common::fsutil::write_atomic(&path, data)?;
        } else {
            idn_common::fsutil::write_private(&path, data)?;
        }
        self.forget(name);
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
            "setups/A.json",
        ]) {
            assert!(s.keep(name, &json!({})));
            let mode = std::fs::metadata(s.path(name)).unwrap().permissions();
            let private = mode.mode() & 0o077 == 0;
            assert!(private || OPEN_FILES.contains(&name), "{name}");
        }
    }
}
