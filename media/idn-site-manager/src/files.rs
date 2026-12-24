//! The Site Manager's one store and its state folder's files (idn-store.md §ST.6): on
//! Postgres the store keeps the folder's files too, so after the Site Manager's own writes
//! there (users, keys, templates, presets, settings) what changed is sent at once; the
//! store's sync every 30 seconds catches what libraries write on their own, and a last one
//! at the stop ([`last`]) what was finished since. Nothing on
//! redb, where the folder is the store.
//!
//! A folder's store is registered while its Site Manager runs ([`register`], ended by
//! [`unregister`]; or [`keep_store`], ended when its guard is dropped); a write in a folder
//! with none (a test's panel, `--setup`) sends nothing.

use idn_common::sync::LockOk as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// A running Site Manager's folder, its store, the number its registration was given, and
/// the name its log lines start with (the link server's `Config::log_name`), when it has
/// one.
type Registered = (PathBuf, idn_store::Store, u64, Option<String>);

/// The running Site Managers' folders and their stores.
static STORES: Mutex<Vec<Registered>> = Mutex::new(Vec::new());

/// The number the next registration is given.
static NEXT: AtomicU64 = AtomicU64::new(1);

/// `dir`'s store, while its Site Manager runs; what goes wrong sending the folder's files
/// to it said after `log_name` when there is one. Returns the registration's number.
pub(crate) fn register(dir: &Path, store: &idn_store::Store, log_name: Option<String>) -> u64 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut s = STORES.lock_ok();
    s.retain(|(d, ..)| d != dir);
    s.push((dir.to_owned(), store.clone(), id, log_name));
    id
}

/// `dir`'s store let go (its Site Manager stopping: the database closes with its last
/// handle).
pub(crate) fn unregister(dir: &Path) {
    STORES.lock_ok().retain(|(d, ..)| d != dir);
}

/// A store registered for its folder while this is held ([`keep_store`]); dropped, let go.
/// Only that registration: one made since for the same folder (the Site Manager started
/// again while the one before is still being let go) stays.
pub(crate) struct StoreKept {
    dir: PathBuf,
    id: u64,
}

impl Drop for StoreKept {
    fn drop(&mut self) {
        STORES
            .lock_ok()
            .retain(|(d, _, id, _)| !(d == &self.dir && *id == self.id));
    }
}

/// `dir`'s store registered ([`register`], with `log_name`) until the guard is dropped.
pub(crate) fn keep_store(
    dir: &Path,
    store: &idn_store::Store,
    log_name: Option<String>,
) -> StoreKept {
    StoreKept {
        dir: dir.to_owned(),
        id: register(dir, store, log_name),
    }
}

/// `dir`'s store, while its Site Manager runs.
pub(crate) fn store_of(dir: &Path) -> Option<idn_store::Store> {
    registered(dir).map(|(s, _)| s)
}

/// `dir`'s store and the name its log lines start with, while its Site Manager runs.
fn registered(dir: &Path) -> Option<(idn_store::Store, Option<String>)> {
    STORES
        .lock_ok()
        .iter()
        .find(|(d, ..)| d == dir)
        .map(|(_, s, _, n)| (s.clone(), n.clone()))
}

/// Whether a Site Manager of this process runs on folder `dir` (its store registered),
/// however either path is spelled.
pub(crate) fn runs_in(dir: &Path) -> bool {
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
    let dirs: Vec<PathBuf> = STORES.lock_ok().iter().map(|(d, ..)| d.clone()).collect();
    let want = canonical(dir);
    dirs.iter().any(|d| canonical(d) == want)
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

/// The last of what changed in `dir` sent to its store at a stop, if one is registered,
/// once everything that writes there has finished
/// ([`idn_store::Store::files_sync_last`]): no file begun after `until`. A failure is
/// logged (after the name it was registered with, when it has one).
pub(crate) fn last(dir: &Path, until: std::time::Instant) {
    if let Some((s, name)) = registered(dir)
        && let Err(e) = s.files_sync_last(dir, until)
    {
        crate::link::server::log_as(name.as_deref(), &not_sent(&e));
    }
}

/// What the log says when a stop's last sync failed.
pub(crate) fn not_sent(why: &dyn std::fmt::Display) -> String {
    format!("site manager: stopping: the state folder's last changes not sent to the store: {why}")
}

/// After a write of the Site Manager's own in `dir`: what changed in the folder sent to
/// its store. A failure is logged (after the name it was registered with, when it has
/// one); the sync every 30 seconds tries again. Never inside a write transaction of that
/// store.
pub(crate) fn changed(dir: &Path) {
    if let Some((s, name)) = registered(dir)
        && let Err(e) = s.files_sync(dir)
    {
        crate::link::server::log_as(name.as_deref(), &format!("site manager: store: files: {e}"));
    }
}
