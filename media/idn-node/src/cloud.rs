//! This machine's part of the site's backup to the cloud (idn-site-manager.md §SM.8.2):
//! the plan its Site Manager sends ([`idn_cloud::LINK_CLOUD`]), kept in the Node's state
//! folder ([`PLAN_FILE`], its sign-in sealed with this machine's key,
//! [`idn_cloud::Sealed`]), and the copy it makes of what this machine holds: the media
//! library (the media folder) and recordings (the switcher's and the desk's folders),
//! each only when there.

use idn_cloud::{Backup, Job, Plan, Sealed};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The plan's file in the Node's state folder.
pub const PLAN_FILE: &str = "cloud-backup.json";

/// The copy running, with what it was started from.
static RUNNING: Mutex<Option<(String, Backup)>> = Mutex::new(None);
/// The Node runs as the system's service (its media folder is the service's).
static SERVICE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
            name: "library".into(),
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
                    exclude: vec!["*.part".into(), "*.tmp".into()],
                });
            }
        }
    }
    jobs
}

/// The plan as kept: `(plan, library, recordings)`, `None` when there is none or its
/// sign-in can't be opened here.
fn saved(state: &Path) -> Option<(Plan, bool, bool)> {
    let v: Value = idn_common::fsutil::load_json(&state.join(PLAN_FILE)).ok()??;
    let plain = Sealed::new(state)
        .ok()?
        .open(v["sealed"].as_str()?)
        .map_err(|e| idn_open_protocol::log::log(&format!("cloud backup: {e}")))
        .ok()?;
    let plan = Plan::from_json(&serde_json::from_slice(&plain).ok()?).ok()?;
    Some((
        plan,
        v["library"].as_bool().unwrap_or(true),
        v["recordings"].as_bool().unwrap_or(true),
    ))
}

/// The copy made to follow the kept plan (started, changed or stopped); cheap when
/// nothing changed.
pub fn follow(state: &Path) {
    let service = SERVICE.load(std::sync::atomic::Ordering::Relaxed);
    let want = saved(state).map(|(mut p, library, recordings)| {
        p.jobs = jobs(state, service, library, recordings);
        p
    });
    let key = want
        .as_ref()
        .map(|p| format!("{:?}", (p.to_json(), &p.jobs)))
        .unwrap_or_default();
    let mut r = RUNNING.lock_ok();
    if r.as_ref().map(|(k, _)| k.as_str()) == Some(key.as_str()) {
        return;
    }
    // (The old one stopped first: one rclone at a time in its folder.)
    *r = None;
    *r = want
        .filter(|p| !p.jobs.is_empty())
        .map(|p| (key, Backup::start(state.join("cloud"), p)));
}

/// How the copy is doing (none: `null`).
pub fn status() -> Value {
    RUNNING
        .lock_ok()
        .as_ref()
        .map_or(Value::Null, |(_, b)| b.status())
}

/// The Site Manager's [`idn_cloud::LINK_CLOUD`] item: the plan kept (or dropped) and
/// followed, a copy now, or only asked how it is doing. The answer: the status.
pub fn handle(state: &Path, body: &[u8]) -> Result<Value, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| format!("not JSON: {e}"))?;
    if v["now"] == true {
        follow(state);
        if let Some((_, b)) = RUNNING.lock_ok().as_ref() {
            b.run_now();
        }
    } else if v.get("plan").is_some() {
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
                "recordings": v["recordings"] != false});
            // (Unchanged: not written again.)
            let same = saved(state).is_some_and(|(p, l, r)| {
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
    Ok(json!({ "backup": status() }))
}
