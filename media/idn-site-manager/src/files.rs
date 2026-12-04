//! The Site Manager's one store and its state folder's files (idn-store.md §ST.6): on
//! Postgres the store keeps the folder's files too, so after the Site Manager's own writes
//! there (users, keys, templates, presets, settings) what changed is sent at once; the
//! store's sync every 30 seconds catches what libraries write on their own. Nothing on
//! redb, where the folder is the store.
//!
//! A folder's store is registered while its Site Manager runs ([`register`], ended by
//! [`unregister`]); a write in a folder with none (a test's panel, `--setup`) sends nothing.

use idn_common::sync::LockOk as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The running Site Managers' folders and their stores.
static STORES: Mutex<Vec<(PathBuf, idn_store::Store)>> = Mutex::new(Vec::new());

/// `dir`'s store, while its Site Manager runs.
pub(crate) fn register(dir: &Path, store: &idn_store::Store) {
    let mut s = STORES.lock_ok();
    s.retain(|(d, _)| d != dir);
    s.push((dir.to_owned(), store.clone()));
}

/// `dir`'s store let go (its Site Manager stopping: the database closes with its last
/// handle).
pub(crate) fn unregister(dir: &Path) {
    STORES.lock_ok().retain(|(d, _)| d != dir);
}

/// `dir`'s store, while its Site Manager runs.
pub(crate) fn store_of(dir: &Path) -> Option<idn_store::Store> {
    STORES
        .lock_ok()
        .iter()
        .find(|(d, _)| d == dir)
        .map(|(_, s)| s.clone())
}

/// Voice's stores (by Voice's folder) while Voice runs: a site backup copies an open one
/// consistently.
static VOICE_STORES: Mutex<Vec<(PathBuf, idn_store::Store)>> = Mutex::new(Vec::new());

/// Voice's store kept for backups while this is held (dropped: let go).
pub(crate) struct VoiceStoreKept(PathBuf);

impl Drop for VoiceStoreKept {
    fn drop(&mut self) {
        VOICE_STORES.lock_ok().retain(|(d, _)| d != &self.0);
    }
}

/// Voice's store in folder `dir`, kept while the guard is held.
pub(crate) fn keep_voice_store(dir: &Path, store: &idn_store::Store) -> VoiceStoreKept {
    let mut s = VOICE_STORES.lock_ok();
    s.retain(|(d, _)| d != dir);
    s.push((dir.to_owned(), store.clone()));
    VoiceStoreKept(dir.to_owned())
}

/// Voice's store in folder `dir`, while Voice runs.
pub(crate) fn voice_store_of(dir: &Path) -> Option<idn_store::Store> {
    VOICE_STORES
        .lock_ok()
        .iter()
        .find(|(d, _)| d == dir)
        .map(|(_, s)| s.clone())
}

/// After a write of the Site Manager's own in `dir`: what changed in the folder sent to
/// its store. A failure is logged; the sync every 30 seconds tries again. Never inside a
/// write transaction of that store.
pub(crate) fn changed(dir: &Path) {
    if let Some(s) = store_of(dir)
        && let Err(e) = s.files_sync(dir)
    {
        idn_open_protocol::log::log(&format!("site manager: store: files: {e}"));
    }
}
