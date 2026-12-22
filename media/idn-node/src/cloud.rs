//! This machine's part of the site's backup to the cloud (idn-site-manager.md §SM.8.2):
//! the plan its Site Manager sends ([`idn_cloud::LINK_CLOUD`]: with this machine's folder
//! in the remote, and a "now" with it), kept in the Node's state folder ([`PLAN_FILE`], its
//! sign-in sealed with this machine's key, [`idn_cloud::Sealed`]), and the copy it makes
//! of what this machine holds: the media library (the media folder, with its index as
//! readable JSON written beside it first) and recordings (the switcher's and the desk's
//! folders), each only when there. A change of the plan's speed alone is taken by the copy
//! running ([`idn_cloud::Speed`]), not started again.
//!
//! The plan is the site's, and so is its sign-in: it is deleted, and the copy stopped,
//! when the machine leaves its site ([`forget_plan`]), when another site becomes the
//! active one ([`site_changed`]) and when its site revokes it (looked at every
//! [`MEMBERSHIP_LOOK`] on a thread of its own, [`watch_membership`]). The Node stopping
//! stops them too ([`stop`]).
//!
//! The Site Manager may also ask for a restore from the copy ([`restore`]): a look at what
//! it would do, or the restore itself. While a restore runs, the copy is held. The plan
//! that comes with one, its sign-in with it, is used for that one and not kept: a machine
//! that holds nothing yet, sent no plan to keep, can restore all the same.

use idn_cloud::backup::Stopping;
use idn_cloud::{Backup, Job, Plan, Sealed, Speed};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

mod restore;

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
/// The plan's speed the copy runs at, with the state folder it is for: kept from one copy
/// to the next, so a change of it is taken by the copy running.
static SPEED: Mutex<Option<(PathBuf, Arc<Speed>)>> = Mutex::new(None);
/// The state folder the look every [`MEMBERSHIP_LOOK`] is for, while it runs.
static LOOKING: Mutex<Option<PathBuf>> = Mutex::new(None);
/// The look's round of starts: counted up (and the look woken) to end it ([`stop`]).
static LOOK_END: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());
/// How often the Node's membership of its site is looked at ([`watch_membership`]).
const MEMBERSHIP_LOOK: Duration = Duration::from_secs(60);

/// Whether the Node of `state` stopped.
fn ended(state: &Path) -> bool {
    ENDED.lock_ok().iter().any(|d| d == state)
}

/// The Node of `state` starts (again, perhaps, in the same process): its copy may run.
pub fn begin(state: &Path) {
    ENDED.lock_ok().retain(|d| d != state);
    restore::clear(state);
}

/// The Node of `state` stops: its copy and a restore told to stop (each waited for
/// [`STOP_WAIT`] at most), the look at its membership ended. Nothing is started again for
/// `state` until [`begin`].
pub fn stop(state: &Path) {
    {
        let mut e = ENDED.lock_ok();
        if !e.iter().any(|d| d == state) {
            e.push(state.to_owned());
        }
    }
    restore::stop(state, STOP_WAIT);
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
    let looked = {
        let mut l = LOOKING.lock_ok();
        if l.as_deref() == Some(state) {
            l.take()
        } else {
            None
        }
    };
    if looked.is_some() {
        *LOOK_END.0.lock_ok() += 1;
        LOOK_END.1.notify_all();
    }
}

/// The Node `core` (its state folder `state`) is looked at every [`MEMBERSHIP_LOOK`]: once
/// its site revoked it, the site's plan is deleted ([`forget_plan`]).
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
    let mut jobs = all_jobs(state, service);
    jobs.retain(|j| {
        let on = if j.name == idn_cloud::backup::LIBRARY_JOB {
            library
        } else {
            recordings
        };
        on && j.source.is_dir()
    });
    jobs
}

/// Every folder a machine may copy, there yet or not: what a restore can bring back here
/// (it makes the folder).
fn all_jobs(state: &Path, service: bool) -> Vec<Job> {
    let mut jobs = vec![Job {
        name: idn_cloud::backup::LIBRARY_JOB.into(),
        source: crate::media::media_dir(state, service),
        exclude: idn_cloud::LIBRARY_EXCLUDE
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    }];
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
        jobs.push(Job {
            name: name.into(),
            source: dir,
            // (A recording being made: copied once it is done.)
            // (And no desk's hold on an open edit list, nor what a restore put aside.)
            exclude: vec![
                "*.part".into(),
                "*.tmp".into(),
                "edit.*.lock".into(),
                "edit.*.held".into(),
                "edit.*.ask".into(),
                format!("/{}/**", idn_cloud::restore::REPLACED_DIR),
            ],
        });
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
/// nothing changed, and never waits for a copy being replaced. While a restore runs
/// there is none ([`restore`]: it follows again at its end).
pub fn follow(state: &Path) {
    if ended(state) {
        return;
    }
    watch(state);
    let service = SERVICE.load(std::sync::atomic::Ordering::Relaxed);
    let want = if restore::restoring(state) {
        None
    } else {
        saved(state).map(|(mut p, library, recordings)| {
            p.jobs = jobs(state, service, library, recordings);
            p
        })
    };
    // (A change of the speed alone is taken by the copy running: not started again.)
    let key = want
        .as_ref()
        .map(idn_cloud::backup::start_key)
        .unwrap_or_default();
    let speed = speed(state);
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
            let owed_in = state.to_owned();
            let b = Backup::start_sharing(
                before,
                state.join("cloud"),
                p,
                std::sync::Arc::new(move |j: &Job| {
                    // (What a restore here still owes stays as it is in the copy.)
                    let mut rules = idn_cloud::restore::owed_rules(&idn_cloud::restore::owed_file(
                        &owed_in, &j.name,
                    ));
                    if j.name != idn_cloud::backup::LIBRARY_JOB {
                        return rules;
                    }
                    idn_cloud::backup::put_readable_index(
                        &j.source,
                        idn_library::index::readable_index(&j.source),
                    );
                    // (Recordings being made: copied whole by a later run.)
                    rules.extend(idn_library::recording::growing_excludes(&j.source));
                    rules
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
/// and a restore stopped. A failure to delete it is logged; the next look tries again.
pub fn forget_plan(state: &Path) {
    restore::stop(state, STOP_WAIT);
    idn_cloud::restore::forget_owed(state);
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
/// what this machine holds that a plan copies ([`has`]), and how a restore is doing
/// (one asked for with `restore`, the plan it is to use with it: [`restore::ask`]). A plan
/// dropped ends a restore that uses the kept one, not one that came with its own.
/// `site`: the active site's id (the CA's fingerprint), kept with the plan: another
/// site's taking over deletes it ([`site_changed`]).
pub fn handle(state: &Path, body: &[u8], site: Option<&str>) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("not JSON: {e}"))?;
    if v.get("plan").is_some() {
        if v["plan"].is_null() {
            restore::stop_kept(state, STOP_WAIT);
            match std::fs::remove_file(state.join(PLAN_FILE)) {
                // (What a restore under way, or one stopped with no plan kept, still owes
                // stays known: the copy made once a plan comes mustn't take it for
                // deleted.)
                Ok(()) if !restore::restoring(state) => idn_cloud::restore::forget_owed(state),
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
    if let Some(r) = v.get("restore") {
        restore::ask(state, r)?;
    }
    Ok(json!({ "backup": status(), "has": has(state), "restore": restore::status(state) }))
}

/// What this machine holds that the site's plan copies, plan or not: files in its media
/// library, recordings' folders. The Site Manager sends the plan, and its sign-in, only
/// to a machine that holds one of them.
fn has(state: &Path) -> Value {
    let service = SERVICE.load(std::sync::atomic::Ordering::Relaxed);
    json!({
        "library": library_has_files(&crate::media::media_dir(state, service)),
        "recordings": !jobs(state, service, false, true).is_empty(),
    })
}

/// Whether the media folder `dir` holds anything but the library's own folder (an empty
/// one has nothing to copy).
fn library_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.file_name() != idn_library::META_DIR)))
}

/// The plan's speed the copy for `state` runs at (one made the first time, or for another
/// state folder).
fn speed(state: &Path) -> Arc<Speed> {
    let mut s = SPEED.lock_ok();
    match s.as_ref() {
        Some((at, speed)) if at == state => speed.clone(),
        _ => {
            let speed = Speed::new("");
            *s = Some((state.to_owned(), speed.clone()));
            speed
        }
    }
}

/// The look at the membership of the Node of `state` every [`MEMBERSHIP_LOOK`], on a
/// thread of its own, started the first time (one at a time; [`stop`] ends it).
fn watch(state: &Path) {
    let mut looking = LOOKING.lock_ok();
    if looking.is_some() {
        return;
    }
    let round = *LOOK_END.0.lock_ok();
    let at = state.to_owned();
    let started = std::thread::Builder::new()
        .name("idn-membership".into())
        .spawn(move || {
            loop {
                {
                    let g = LOOK_END.0.lock_ok();
                    let (g, _) = LOOK_END
                        .1
                        .wait_timeout_while(g, MEMBERSHIP_LOOK, |r| *r == round)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if *g != round {
                        return;
                    }
                }
                look(&at);
            }
        });
    if started.is_ok() {
        *looking = Some(state.to_owned());
    }
}

/// Every [`MEMBERSHIP_LOOK`]: the site's plan deleted once the site revoked this machine.
fn look(state: &Path) {
    if ended(state) {
        return;
    }
    if revoked(state) && state.join(PLAN_FILE).exists() {
        idn_open_protocol::log::log("cloud backup: the site revoked this machine: its copy stops");
        forget_plan(state);
    }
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

    /// A machine with none of the folders yet copies nothing, and can have each restored.
    #[test]
    fn a_folder_not_there_yet_can_be_restored() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-new");
        let names = |jobs: Vec<Job>| jobs.into_iter().map(|j| j.name).collect::<Vec<_>>();
        assert!(jobs(d.path(), false, true, false).is_empty());
        let all = names(all_jobs(d.path(), false));
        for job in [idn_cloud::backup::LIBRARY_JOB, "recordings-desk"] {
            assert!(all.iter().any(|n| n == job), "{job}: {all:?}");
        }
        std::fs::create_dir_all(d.join("media")).unwrap();
        assert_eq!(
            names(jobs(d.path(), false, true, false)),
            [idn_cloud::backup::LIBRARY_JOB]
        );
    }
}
