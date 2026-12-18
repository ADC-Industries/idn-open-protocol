//! This machine's part of the site's backup to the cloud (idn-site-manager.md §SM.8.2):
//! the plan its Site Manager sends ([`idn_cloud::LINK_CLOUD`]: with this machine's folder
//! in the remote, and a "now" with it), kept in the Node's state folder ([`PLAN_FILE`], its
//! sign-in sealed with this machine's key, [`idn_cloud::Sealed`]), and the copy it makes
//! of what this machine holds: the media library (the media folder, with its index as
//! readable JSON written beside it first) and recordings (the switcher's and the desk's
//! folders), each only when there.
//!
//! Also the library's sync of chosen sets through the plan's remote, in `<folder>/sync`
//! ([`SyncPlace`], kept to the plan by a [`SyncKeeper`] with an rclone of its own in the
//! state folder's `sync-rclone`, started only while the library syncs a set). The copy and
//! the sync share the plan's speed ([`SyncKeeper::speed`]): together within it, a change
//! of it taken by what they send as they run.
//!
//! The plan is the site's, and so is its sign-in: it is deleted, and the copy and the
//! sync stopped, when the machine leaves its site ([`forget_plan`]), when another site
//! becomes the active one ([`site_changed`]) and when its site revokes it (looked at
//! every [`SYNC_LOOK`], [`watch_membership`]). The Node stopping stops them too ([`stop`]).

use idn_cloud::backup::Stopping;
use idn_cloud::{Backup, Job, Plan, Sealed};
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

/// The plan's file in the Node's state folder.
pub const PLAN_FILE: &str = "cloud-backup.json";

/// The copy here.
struct CopyHere {
    /// The state folder it works for.
    state: Option<PathBuf>,
    /// The copy running, with what it was started from.
    running: Option<(String, Backup)>,
    /// The last copy told to stop with none started after it, still ending: the next
    /// start waits for it (one rclone at a time in its folder).
    ending: Option<Stopping>,
}

static RUNNING: Mutex<CopyHere> = Mutex::new(CopyHere {
    state: None,
    running: None,
    ending: None,
});
/// The Node runs as the system's service (its media folder is the service's).
static SERVICE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The state folders whose Node stopped ([`stop`]): nothing is started for them again
/// until it starts ([`begin`]).
static ENDED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// How long the Node's stop waits for its copy to end (a call to rclone under way may
/// take longer: the copy then ends by itself).
const STOP_WAIT: Duration = Duration::from_secs(5);
/// The Nodes whose site may revoke them, by state folder ([`watch_membership`]).
static MEMBERS: Mutex<Vec<(PathBuf, Weak<crate::server::NodeCore>)>> = Mutex::new(Vec::new());
/// The last plan that couldn't be opened, as said (its file's time and why): said once.
static SAID: Mutex<String> = Mutex::new(String::new());

/// Whether the Node of `state` stopped.
fn ended(state: &Path) -> bool {
    ENDED.lock_ok().iter().any(|d| d == state)
}

/// The Node of `state` starts (again, perhaps, in the same process): its copy and sync
/// may run.
pub fn begin(state: &Path) {
    ENDED.lock_ok().retain(|d| d != state);
}

/// The Node of `state` stops: its copy told to stop (waited for [`STOP_WAIT`] at most),
/// the library's sync place taken back and its rclone stopped, the look ended. Nothing is
/// started again for `state` until [`begin`].
pub fn stop(state: &Path) {
    {
        let mut e = ENDED.lock_ok();
        if !e.iter().any(|d| d == state) {
            e.push(state.to_owned());
        }
    }
    let stopping = {
        let mut r = RUNNING.lock_ok();
        if r.state.as_deref() == Some(state) {
            match r.running.take() {
                Some((_, b)) => Some(b.stop_soon()),
                None => r.ending.take(),
            }
        } else {
            None
        }
    };
    // (Waited for outside the lock the status takes; one still ending is kept for the
    // next start in its folder.)
    if let Some(left) = stopping.and_then(|s| s.wait_for(STOP_WAIT)) {
        let mut r = RUNNING.lock_ok();
        if r.running.is_none() && r.ending.is_none() {
            r.ending = Some(left);
        }
    }
    let keeper = {
        let mut k = SYNC.lock_ok();
        match k.as_ref() {
            Some((at, _)) if at == state => k.take().map(|(_, keeper)| keeper),
            _ => None,
        }
    };
    if let Some(keeper) = keeper {
        keeper.stop();
        SYNC_LOOKING.store(false, Ordering::Relaxed);
        *SYNC_END.0.lock_ok() += 1;
        SYNC_END.1.notify_all();
    }
}

/// The Node `core` (its state folder `state`) is looked at every [`SYNC_LOOK`]: once its
/// site revoked it, the site's plan is deleted ([`forget_plan`]).
pub fn watch_membership(state: &Path, core: &Arc<crate::server::NodeCore>) {
    let mut m = MEMBERS.lock_ok();
    m.retain(|(d, c)| d != state && c.strong_count() > 0);
    m.push((state.to_owned(), Arc::downgrade(core)));
}

/// Whether the site revoked the Node of `state`.
fn revoked(state: &Path) -> bool {
    let core = MEMBERS
        .lock_ok()
        .iter()
        .find(|(d, _)| d == state)
        .and_then(|(_, c)| c.upgrade());
    core.is_some_and(|c| c.dropped_by_site())
}

/// The Node runs as the system's service, or not: the copy follows its media folder.
pub fn set_service(state: &Path, on: bool) {
    SERVICE.store(on, std::sync::atomic::Ordering::Relaxed);
    follow(state);
}

/// The folders this machine copies for `library` and `recordings`, those that are here.
fn jobs(state: &Path, service: bool, library: bool, recordings: bool) -> Vec<Job> {
    let mut jobs = Vec::new();
    let media = crate::media::media_dir(state, service);
    if library && media.is_dir() {
        jobs.push(Job {
            name: idn_cloud::backup::LIBRARY_JOB.into(),
            source: media,
            exclude: idn_cloud::LIBRARY_EXCLUDE
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        });
    }
    if recordings {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        let mut found: Vec<(&str, PathBuf)> = Vec::new();
        if let Some(h) = home {
            found.push((
                "recordings-switcher",
                PathBuf::from(h).join("Videos").join("IDN Recordings"),
            ));
        }
        found.push((
            "recordings-desk",
            idn_common::paths::program_dir("mixer").join("recordings"),
        ));
        for (name, dir) in found {
            if dir.is_dir() {
                jobs.push(Job {
                    name: name.into(),
                    source: dir,
                    // (A recording being made: copied once it is done.)
                    // (And no desk's hold on an open edit list.)
                    exclude: vec![
                        "*.part".into(),
                        "*.tmp".into(),
                        "edit.*.lock".into(),
                        "edit.*.held".into(),
                        "edit.*.ask".into(),
                    ],
                });
            }
        }
    }
    jobs
}

/// The plan as kept: `(plan, library, recordings)`, `None` when there is none or its
/// sign-in can't be opened here (said once for each file: this is looked at every
/// minute).
fn saved(state: &Path) -> Option<(Plan, bool, bool)> {
    let path = state.join(PLAN_FILE);
    let v: Value = idn_common::fsutil::load_json(&path).ok()??;
    let plain = match Sealed::new(state).ok()?.open(v["sealed"].as_str()?) {
        Ok(p) => p,
        Err(e) => {
            let at = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            let why = format!("{at:?} {e}");
            let mut said = SAID.lock_ok();
            if *said != why {
                idn_open_protocol::log::log(&format!("cloud backup: {e}"));
                *said = why;
            }
            return None;
        }
    };
    let plan = Plan::from_json(&serde_json::from_slice(&plain).ok()?).ok()?;
    Some((
        plan,
        v["library"].as_bool().unwrap_or(true),
        v["recordings"].as_bool().unwrap_or(true),
    ))
}

/// The copy made to follow the kept plan (started, changed or stopped); cheap when
/// nothing changed, and never waits for a copy being replaced.
pub fn follow(state: &Path) {
    if ended(state) {
        return;
    }
    follow_sync(state);
    let service = SERVICE.load(std::sync::atomic::Ordering::Relaxed);
    let want = saved(state).map(|(mut p, library, recordings)| {
        p.jobs = jobs(state, service, library, recordings);
        p
    });
    // (A change of the speed alone is taken by the copy running: not started again.)
    let key = want
        .as_ref()
        .map(idn_cloud::backup::start_key)
        .unwrap_or_default();
    let speed = sync_speed(state);
    if let Some(p) = &want {
        speed.set_limit(&p.limit);
    }
    let mut r = RUNNING.lock_ok();
    if r.running.as_ref().map(|(k, _)| k.as_str()) == Some(key.as_str()) {
        return;
    }
    // (The old one told to stop, not waited for here, where the status waits for this
    // lock: the new one's own thread waits for its end, so one rclone at a time works in
    // its folder.)
    let before = match r.running.take() {
        Some((_, b)) => Some(b.stop_soon()),
        None => r.ending.take(),
    };
    r.state = Some(state.to_owned());
    match want.filter(|p| !p.jobs.is_empty()) {
        Some(p) => {
            let b = Backup::start_sharing(
                before,
                state.join("cloud"),
                p,
                std::sync::Arc::new(|j: &Job| {
                    if j.name != idn_cloud::backup::LIBRARY_JOB {
                        return Vec::new();
                    }
                    idn_cloud::backup::put_readable_index(
                        &j.source,
                        idn_library::index::readable_index(&j.source),
                    );
                    // (Recordings being made: copied whole by a later run.)
                    idn_library::recording::growing_excludes(&j.source)
                }),
                speed,
            );
            r.running = Some((key, b));
        }
        None => r.ending = before,
    }
}

/// How the copy is doing (none: `null`).
pub fn status() -> Value {
    RUNNING
        .lock_ok()
        .running
        .as_ref()
        .map_or(Value::Null, |(_, b)| b.status())
}

/// The site's plan deleted (the machine left the site, or the site revoked it): the copy
/// and the library's sync through the site's remote stopped. A failure to delete it is
/// logged; the next look tries again.
pub fn forget_plan(state: &Path) {
    match std::fs::remove_file(state.join(PLAN_FILE)) {
        Ok(()) => {
            idn_open_protocol::log::log("cloud backup: the site's plan deleted (out of the site)")
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => idn_open_protocol::log::log(&format!("cloud backup: {PLAN_FILE}: {e}")),
    }
    follow(state);
}

/// The active site changed (another, or none; its id `site`, the CA's fingerprint): a
/// plan kept for another site is deleted ([`forget_plan`]). The same site again (a new
/// certificate) keeps it.
pub fn site_changed(state: &Path, site: Option<&str>) {
    let Ok(Some(v)) = idn_common::fsutil::load_json::<Value>(&state.join(PLAN_FILE)) else {
        return;
    };
    if site.is_none() || v["site"].as_str() != site {
        forget_plan(state);
    }
}

/// The Site Manager's [`idn_cloud::LINK_CLOUD`] item: the plan kept (or dropped) and
/// followed, then a copy now when it says so (with the plan it came with: a machine that
/// had none yet copies too), or only asked how it is doing. The answer: the status, and
/// what this machine holds that a plan copies or syncs ([`has`]).
/// `site`: the active site's id (the CA's fingerprint), kept with the plan: another
/// site's taking over deletes it ([`site_changed`]).
pub fn handle(state: &Path, body: &[u8], site: Option<&str>) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("not JSON: {e}"))?;
    if v.get("plan").is_some() {
        if v["plan"].is_null() {
            match std::fs::remove_file(state.join(PLAN_FILE)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        } else {
            // (Checked before it is kept.)
            Plan::from_json(&v["plan"])?;
            let sealed = Sealed::new(state)
                .map_err(|e| e.to_string())?
                .seal(v["plan"].to_string().as_bytes());
            let keep = json!({"sealed": sealed, "library": v["library"] != false,
                "recordings": v["recordings"] != false, "site": site});
            // (Unchanged: not written again.)
            let kept_site = idn_common::fsutil::load_json::<Value>(&state.join(PLAN_FILE))
                .ok()
                .flatten()
                .is_some_and(|k| k["site"].as_str() == site);
            let same = kept_site
                && saved(state).is_some_and(|(p, l, r)| {
                    Plan::from_json(&v["plan"]).is_ok_and(|n| n == p)
                        && l == (v["library"] != false)
                        && r == (v["recordings"] != false)
                });
            if !same {
                idn_common::fsutil::write_private(
                    &state.join(PLAN_FILE),
                    keep.to_string().as_bytes(),
                )
                .map_err(|e| e.to_string())?;
            }
        }
        follow(state);
    }
    if v["now"] == true {
        follow(state);
        if let Some((_, b)) = RUNNING.lock_ok().running.as_ref() {
            b.run_now();
        }
    }
    Ok(json!({ "backup": status(), "has": has(state) }))
}

/// What this machine holds that the site's plan copies or syncs, plan or not: files in
/// its media library, recordings' folders, a library that syncs a set through the
/// plan's remote. The Site Manager sends the plan, and its sign-in, only to a machine
/// that holds one of them.
fn has(state: &Path) -> Value {
    let service = SERVICE.load(std::sync::atomic::Ordering::Relaxed);
    let library = LIBRARY.lock_ok().as_ref().and_then(Weak::upgrade);
    json!({
        "library": library_has_files(&crate::media::media_dir(state, service)),
        "recordings": !jobs(state, service, false, true).is_empty(),
        "sync": library.is_some_and(|l| l.syncs_anything()),
    })
}

/// Whether the media folder `dir` holds anything but the library's own folder (an empty
/// one has nothing to copy).
fn library_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.file_name() != idn_library::META_DIR)))
}

/// The library's sync through the site's remote: the place, and what keeps it to the
/// plan (the Site Manager's, for the library its host serves, too).
pub use idn_cloud::{SyncKeeper, SyncPlace};

/// The Node's library (the media folder's index) once opened: its chosen sets sync
/// through the plan's remote, in `<folder>/sync`.
static LIBRARY: Mutex<Option<Weak<LibraryServer>>> = Mutex::new(None);
/// Its sync place kept to the plan, with the state folder its rclone works in.
static SYNC: Mutex<Option<(PathBuf, Arc<SyncKeeper>)>> = Mutex::new(None);
/// The look every [`SYNC_LOOK`] started (once).
static SYNC_LOOKING: AtomicBool = AtomicBool::new(false);
/// The look's round of starts: counted up (and the look woken) to end it ([`stop`]).
static SYNC_END: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());
/// How often the sync place is made to follow the plan and the library (a set newly
/// synced is noticed within this).
const SYNC_LOOK: Duration = Duration::from_secs(60);

/// The media folder's library opened (`crate::media::Media::index`): its sync is given a
/// place in the site's remote while the plan has one and it syncs a set.
pub fn library_opened(library: &Arc<LibraryServer>) {
    *LIBRARY.lock_ok() = Some(Arc::downgrade(library));
}

/// The library's sync place made to follow the kept plan (given, changed or taken away,
/// its rclone with it, on a thread of its own: the caller doesn't wait for an rclone
/// start); the look every [`SYNC_LOOK`] started the first time.
fn follow_sync(state: &Path) {
    if ended(state) {
        return;
    }
    let keeper = {
        let mut k = SYNC.lock_ok();
        match k.as_ref() {
            Some((at, keeper)) if at == state => keeper.clone(),
            _ => {
                // (Another state folder: the old place taken away first.)
                if let Some((_, old)) = k.take() {
                    old.stop();
                }
                let n = Arc::new(SyncKeeper::new(
                    state.join(idn_cloud::sync_place::SYNC_WORK),
                ));
                *k = Some((state.to_owned(), n.clone()));
                n
            }
        }
    };
    let library = LIBRARY.lock_ok().as_ref().and_then(Weak::upgrade);
    let plan = saved(state).map(|(p, _, _)| p);
    keeper.follow_soon(plan.as_ref(), library.as_ref());
    if !SYNC_LOOKING.swap(true, Ordering::Relaxed) {
        let state = state.to_owned();
        let round = *SYNC_END.0.lock_ok();
        let started = std::thread::Builder::new()
            .name("idn-cloud-sync".into())
            .spawn(move || {
                loop {
                    {
                        let g = SYNC_END.0.lock_ok();
                        let (g, _) = SYNC_END
                            .1
                            .wait_timeout_while(g, SYNC_LOOK, |r| *r == round)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *g != round {
                            return;
                        }
                    }
                    look(&state);
                }
            });
        if started.is_err() {
            SYNC_LOOKING.store(false, Ordering::Relaxed);
        }
    }
}

/// The plan's speed the library's sync place here shares with the copy (the keeper's of
/// `state`; one of its own when there is none, the Node stopped).
fn sync_speed(state: &Path) -> Arc<idn_cloud::Speed> {
    match SYNC.lock_ok().as_ref() {
        Some((at, keeper)) if at == state => keeper.speed(),
        _ => idn_cloud::Speed::new(""),
    }
}

/// Every [`SYNC_LOOK`]: the site's plan deleted once the site revoked this machine, else
/// the library's sync place made to follow it (a set newly synced).
fn look(state: &Path) {
    if ended(state) {
        return;
    }
    if revoked(state) && state.join(PLAN_FILE).exists() {
        idn_open_protocol::log::log(
            "cloud backup: the site revoked this machine: its copy and sync stop",
        );
        forget_plan(state);
        return;
    }
    follow_sync(state);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_library_has_nothing_to_copy() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-has");
        let media = d.join("media");
        assert!(!library_has_files(&media), "no folder");
        std::fs::create_dir_all(media.join(idn_library::META_DIR)).unwrap();
        assert!(!library_has_files(&media), "only the library's own folder");
        std::fs::write(media.join("song.mp4"), b"x").unwrap();
        assert!(library_has_files(&media));
    }
}
