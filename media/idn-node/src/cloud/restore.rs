//! A restore from this machine's part of the site's backup, asked for by its Site Manager
//! (the `restore` of [`idn_cloud::LINK_CLOUD`], [`ask`]): a look at what a restore of one
//! of the folders this machine may copy would do, or the restore itself, one at a time, on
//! a thread of its own. Nothing is changed by a look.
//!
//! The item carries the plan it is to use, its sign-in with it (`"plan"`, as a plan to keep
//! is sent), held in memory until this one ends and never written: a new or wiped machine,
//! which holds nothing and so was sent no plan to keep, restores with it. Without one, the
//! kept plan is used.
//!
//! While a restore runs, the copy to the cloud is held (it would copy a folder half
//! restored): told to stop and waited for before the restore begins, not started again
//! until it ends ([`restoring`]). The last one that ended, look or restore, is kept in
//! memory and in [`LAST_FILE`], so it is still told after a restart ([`status`]).

use idn_cloud::restore::{self as engine, Ask, Host, Mode, Progress};
use idn_cloud::{Job, Plan};
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The last restore or look that ended, in the Node's state folder.
pub const LAST_FILE: &str = "cloud-restore.json";
/// The work folder of the one running (the backup program's files, when the remote needs
/// it), in the Node's state folder: removed at its end.
const WORK_DIR: &str = "cloud-restore.tmp";
/// How long a stop asked for by the Site Manager waits for the end, so its answer tells
/// it (one taking longer ends by itself, and a later answer tells it).
const ANSWER_WAIT: Duration = Duration::from_secs(2);
/// How often a restore waiting for the copy's end looks whether it was told to stop.
const HOLD_LOOK: Duration = Duration::from_millis(500);
/// Who a library is told changed its files.
const BY: &str = "cloud restore";

/// What one is: a look (no mode) or a restore, of which job, as of which day.
#[derive(Debug, Clone)]
struct What {
    job: String,
    /// `None`: a look.
    mode: Option<Mode>,
    as_of: Option<String>,
    /// When it began (Unix seconds).
    started: u64,
}

impl What {
    /// `{"do", "job", "mode", "as_of", "started"}`.
    fn to_json(&self) -> Value {
        let what = if self.mode.is_some() { "start" } else { "look" };
        json!({"do": what, "job": self.job, "mode": self.mode.map(Mode::name),
            "as_of": self.as_of, "started": self.started})
    }
}

/// The one running.
struct Running {
    what: What,
    /// Its number, from [`ROUND`]: a stop waits for this one's end.
    round: u64,
    stop: Arc<AtomicBool>,
    /// Whether it makes the copy follow the plan again at its end: not when what stopped
    /// it does so itself.
    again: Arc<AtomicBool>,
    /// It uses the plan that came with it, not the kept one ([`stop_kept`]).
    own_plan: bool,
    progress: Arc<Mutex<Progress>>,
}

/// One state folder's: the one running, the last that ended.
struct Slot {
    state: PathBuf,
    running: Option<Running>,
    /// One that ended, its copy being started again: its round, and what it was. Still
    /// said as running ([`status`]) and waited for ([`end`]) until the copy is there:
    /// a moment with no restore and no copy would read as a machine that copies nothing.
    settling: Option<(u64, Value)>,
    last: Option<Value>,
}

/// Every state folder's, and woken when one ends.
static SLOTS: (Mutex<Vec<Slot>>, Condvar) = (Mutex::new(Vec::new()), Condvar::new());
/// The number of the next one.
static ROUND: AtomicU64 = AtomicU64::new(1);

/// The slot of `state`, made (its last read from [`LAST_FILE`]) the first time.
fn slot_of<'a>(slots: &'a mut Vec<Slot>, state: &Path) -> &'a mut Slot {
    let i = match slots.iter().position(|s| s.state == state) {
        Some(i) => i,
        None => {
            let last = idn_common::fsutil::load_json::<Value>(&state.join(LAST_FILE))
                .ok()
                .flatten()
                .filter(Value::is_object);
            slots.push(Slot {
                state: state.to_owned(),
                running: None,
                settling: None,
                last,
            });
            slots.len() - 1
        }
    };
    &mut slots[i]
}

/// Now, in Unix seconds.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether `s` is a day written `YYYY-MM-DD`.
fn day_ok(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    // (Each part between the dashes, which are whole characters.)
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let part = &s[r];
        if part.bytes().all(|c| c.is_ascii_digit()) {
            part.parse().ok()
        } else {
            None
        }
    };
    let (Some(_), Some(month), Some(day)) = (num(0..4), num(5..7), num(8..10)) else {
        return false;
    };
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

/// Whether a restore (not a look) runs for the Node of `state`: its copy is held.
pub(super) fn restoring(state: &Path) -> bool {
    SLOTS
        .0
        .lock_ok()
        .iter()
        .any(|s| s.state == state && s.running.as_ref().is_some_and(|r| r.what.mode.is_some()))
}

/// How it is doing: `{"running": null | {"do", "job", "mode", "as_of", "started",
/// "bytes", "file"}, "last": null | {"do", "job", "mode", "as_of", "started", "ended",
/// "stopped", "error", "preview", "days", "done"}}`.
pub(super) fn status(state: &Path) -> Value {
    let mut slots = SLOTS.0.lock_ok();
    let slot = slot_of(&mut slots, state);
    let running = match (&slot.running, &slot.settling) {
        (Some(r), _) => {
            let mut v = r.what.to_json();
            let p = r.progress.lock_ok();
            v["bytes"] = json!(p.bytes);
            v["file"] = json!(p.file);
            v
        }
        (None, Some((_, was))) => was.clone(),
        (None, None) => Value::Null,
    };
    json!({"running": running, "last": slot.last.clone().unwrap_or(Value::Null)})
}

/// The one running for `state` told to stop, and waited for `most` at most; the copy not
/// followed again at its end (the caller does). Nothing when none runs.
pub(super) fn stop(state: &Path, most: Duration) {
    end(state, most, false);
}

/// [`stop`], for the one running with the kept plan: one that came with its own goes on.
pub(super) fn stop_kept(state: &Path, most: Duration) {
    let own = SLOTS
        .0
        .lock_ok()
        .iter()
        .any(|s| s.state == state && s.running.as_ref().is_some_and(|r| r.own_plan));
    if !own {
        stop(state, most);
    }
}

/// The Node of `state` starts: a work folder left by one its program ended under is
/// removed (the backup program's files, which may hold something of the sign-in).
pub(super) fn clear(state: &Path) {
    let slots = SLOTS.0.lock_ok();
    if !slots
        .iter()
        .any(|s| s.state == state && s.running.is_some())
    {
        let _ = std::fs::remove_dir_all(state.join(WORK_DIR));
    }
}

/// The one running for `state` told to stop, waited for `most` at most; `again`: the
/// copy follows the plan again at its end.
fn end(state: &Path, most: Duration, again: bool) {
    let (lock, woken) = &SLOTS;
    let slots = lock.lock_ok();
    let Some(round) = slots
        .iter()
        .find(|s| s.state == state)
        .and_then(|s| s.running.as_ref())
        .map(|r| {
            if !again {
                r.again.store(false, Ordering::Relaxed);
            }
            r.stop.store(true, Ordering::Relaxed);
            r.round
        })
    else {
        return;
    };
    let _ = woken
        .wait_timeout_while(slots, most, |slots| {
            slots.iter().any(|s| {
                s.state == state
                    && (s.running.as_ref().is_some_and(|r| r.round == round)
                        || s.settling.as_ref().is_some_and(|(r, _)| *r == round))
            })
        })
        .unwrap_or_else(std::sync::PoisonError::into_inner);
}

/// The `restore` of the Site Manager's item, for the Node of `state`: `{"do": "look",
/// "job", "as_of", "plan"}`, `{"do": "start", "job", "mode", "as_of", "plan"}` (begun on a
/// thread) or `{"do": "stop"}`. An error says why it was refused.
pub(super) fn ask(state: &Path, r: &Value) -> Result<(), String> {
    // (A stop needs no plan.)
    if r["do"] == "stop" {
        end(state, ANSWER_WAIT, true);
        return Ok(());
    }
    let service = super::SERVICE.load(Ordering::Relaxed);
    let kept = super::saved(state).map(|(p, _, _)| p);
    let jobs = super::all_jobs(state, service);
    ask_with(state, r, kept, &jobs, &crate::media::index_of)
}

/// [`ask`], with the plan kept, the folders this machine may copy (`jobs`) and what finds
/// the library of a media folder.
fn ask_with(
    state: &Path,
    r: &Value,
    kept: Option<Plan>,
    jobs: &[Job],
    library: &dyn Fn(&Path) -> Option<Arc<LibraryServer>>,
) -> Result<(), String> {
    let look = match r["do"].as_str() {
        Some("stop") => {
            end(state, ANSWER_WAIT, true);
            return Ok(());
        }
        Some("look") => true,
        Some("start") => false,
        _ => return Err("restore: \"do\" is look, start or stop".into()),
    };
    let name = r["job"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("restore: which folder (\"job\") is needed")?;
    let mode = if look {
        None
    } else {
        Some(
            r["mode"]
                .as_str()
                .and_then(Mode::from_name)
                .ok_or("restore: \"mode\" is merge or replace")?,
        )
    };
    let as_of = match &r["as_of"] {
        Value::Null => None,
        Value::String(s) if day_ok(s) => Some(s.clone()),
        _ => return Err("restore: \"as_of\" is a day written YYYY-MM-DD, or null".into()),
    };
    if super::ended(state) {
        return Err("this machine's Node is stopping".into());
    }
    let own_plan = r["plan"].is_object();
    let plan = if own_plan {
        Plan::from_json(&r["plan"]).map_err(|e| format!("restore: the plan: {e}"))?
    } else {
        kept.ok_or(
            "no backup plan is kept on this machine, and none came with the restore (if the \
             Site Manager can't open its sign-in, set the remote again there)",
        )?
    };
    let Some(job) = jobs.iter().find(|j| j.name == name) else {
        return Err(format!("{name}: not a folder this machine's backup copies"));
    };
    let lib = if job.name == idn_cloud::backup::LIBRARY_JOB {
        Some(library(&job.source).ok_or("the media library isn't open on this machine")?)
    } else {
        None
    };
    let mut exclude = job.exclude.clone();
    if let Some(l) = &lib {
        // (With the recordings being made, left as they are.)
        exclude.extend(engine::library_skips(l));
    }
    let ask = Ask {
        remote: plan.remote.clone(),
        base: plan.job_path(&job.name),
        target: job.source.clone(),
        exclude,
        mode: mode.unwrap_or(Mode::Merge),
        as_of: as_of.clone(),
        limit: plan.limit.clone(),
        owed: Some(engine::owed_file(state, &job.name)),
    };
    let what = What {
        job: job.name.clone(),
        mode,
        as_of,
        started: now(),
    };
    let mut slots = SLOTS.0.lock_ok();
    let slot = slot_of(&mut slots, state);
    if slot.running.is_some() {
        return Err("a restore, or a look at one, is already running on this machine".into());
    }
    let running = Running {
        what: what.clone(),
        round: ROUND.fetch_add(1, Ordering::Relaxed),
        stop: Arc::new(AtomicBool::new(false)),
        again: Arc::new(AtomicBool::new(true)),
        own_plan,
        progress: Arc::default(),
    };
    // (Begun under the lock: its first look at whether it runs waits for it to be noted.)
    let (at, round) = (state.to_owned(), running.round);
    let (stop, again, progress) = (
        running.stop.clone(),
        running.again.clone(),
        running.progress.clone(),
    );
    std::thread::Builder::new()
        .name("idn-cloud-restore".into())
        .spawn(move || {
            let last = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(&at, &what, &ask, lib.as_ref(), &stop, &progress)
            }))
            .unwrap_or_else(|_| {
                let mut v = ended_json(&what);
                v["error"] = json!("the restore ended on an internal error");
                v
            });
            finish(&at, round, last, &what, &again);
        })
        .map_err(|e| format!("restore: {e}"))?;
    slot.running = Some(running);
    Ok(())
}

/// What is said of one that ended, before its results: [`What::to_json`] with `"ended"`
/// now, not stopped, no error and nothing found.
fn ended_json(what: &What) -> Value {
    let mut v = what.to_json();
    v["ended"] = json!(now());
    v["stopped"] = json!(false);
    v["error"] = json!("");
    v["preview"] = Value::Null;
    v["days"] = json!([]);
    v["done"] = Value::Null;
    v
}

/// The copy of `state` held: the one told to stop by [`super::follow`] (which starts none
/// while a restore runs) waited for. `false` when `stop` was set first (the one still
/// ending kept for the copy's next start).
fn hold_copy(state: &Path, stop: &AtomicBool) -> bool {
    let mut left = {
        let mut r = super::RUNNING.lock_ok();
        if r.state.as_deref() == Some(state) {
            r.ending.take()
        } else {
            None
        }
    };
    while let Some(ending) = left {
        if stop.load(Ordering::Relaxed) {
            let mut r = super::RUNNING.lock_ok();
            if r.running.is_none() && r.ending.is_none() {
                r.ending = Some(ending);
            }
            return false;
        }
        left = ending.wait_for(HOLD_LOOK);
    }
    !stop.load(Ordering::Relaxed)
}

/// The look or restore `what` of `ask` for the Node of `state`: what is said of it at its
/// end.
fn work(
    state: &Path,
    what: &What,
    ask: &Ask,
    library: Option<&Arc<LibraryServer>>,
    stop: &AtomicBool,
    progress: &Mutex<Progress>,
) -> Value {
    let day = what.as_of.as_deref().unwrap_or("now");
    let mut out = ended_json(what);
    // (A restore holds the copy of a plan kept here.)
    let hold = what.mode.is_some() && state.join(super::PLAN_FILE).exists();
    let dir = state.join(WORK_DIR);
    let _ = std::fs::remove_dir_all(&dir);
    let result: std::io::Result<()> = match what.mode {
        None => {
            idn_open_protocol::log::log(&format!(
                "cloud restore: a look at {} (as of {day}) begun",
                what.job
            ));
            engine::look(&dir, ask, stop).map(|(preview, days)| {
                out["preview"] = preview.to_json();
                out["days"] = json!(days);
            })
        }
        Some(mode) => {
            idn_open_protocol::log::log(&format!(
                "cloud restore: {} ({}, as of {day}) begun",
                what.job,
                mode.name()
            ));
            if hold {
                super::follow(state);
            }
            if hold_copy(state, stop) {
                let plain;
                let in_library;
                let host: &dyn Host = match library {
                    Some(l) => {
                        in_library = engine::LibraryHost::new(l, BY);
                        &in_library
                    }
                    None => {
                        plain = engine::Plain::new(&ask.target);
                        &plain
                    }
                };
                let done = engine::run(&dir, ask, host, stop, &mut |p: &Progress| {
                    let mut at = progress.lock_ok();
                    at.bytes = p.bytes;
                    if at.file != p.file {
                        at.file.clone_from(&p.file);
                    }
                });
                // (The library looks at its folder again at the end: the host's.)
                done.map(|done| {
                    out["preview"] = done.preview.to_json();
                    out["stopped"] = json!(done.stopped);
                    out["done"] = done.to_json();
                })
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "stopped",
                ))
            }
        }
    };
    let _ = std::fs::remove_dir_all(&dir);
    let stopped = stop.load(Ordering::Relaxed) || out["stopped"] == true;
    out["stopped"] = json!(stopped);
    match result {
        Ok(()) => {}
        // (A stop isn't an error.)
        Err(_) if stopped => {}
        Err(e) => out["error"] = json!(ask.remote.hide(&e.to_string())),
    }
    out["ended"] = json!(now());
    out
}

/// The one numbered `round` of the Node of `state` ended, said as `last`: kept, said in
/// the log, and the copy followed again after a restore.
fn finish(state: &Path, round: u64, last: Value, what: &What, again: &AtomicBool) {
    let job = &what.job;
    let cut = if last["stopped"] == true {
        " (stopped)"
    } else {
        ""
    };
    let line = if last["error"] != "" {
        format!(
            "cloud restore: {job}: {}",
            last["error"].as_str().unwrap_or("")
        )
    } else if what.mode.is_none() {
        format!("cloud restore: the look at {job} ended{cut}")
    } else {
        let d = &last["done"];
        format!(
            "cloud restore: {job}: {} files fetched ({} bytes), {} put aside, {} not done{cut}",
            d["fetched"].as_u64().unwrap_or(0),
            d["bytes"].as_u64().unwrap_or(0),
            d["aside"].as_u64().unwrap_or(0),
            d["failed_count"].as_u64().unwrap_or(0),
        )
    };
    idn_open_protocol::log::log(&line);
    if let Err(e) =
        idn_common::fsutil::write_private(&state.join(LAST_FILE), last.to_string().as_bytes())
    {
        idn_open_protocol::log::log(&format!("cloud restore: {LAST_FILE}: {e}"));
    }
    // (The copy held for a restore starts again, unless the Node stopped. Only for a plan
    // kept here: there is no copy otherwise.)
    let follow = what.mode.is_some()
        && again.load(Ordering::Relaxed)
        && state.join(super::PLAN_FILE).exists();
    let (lock, woken) = &SLOTS;
    {
        let mut slots = lock.lock_ok();
        let slot = slot_of(&mut slots, state);
        if slot.running.as_ref().is_some_and(|r| r.round == round) {
            slot.running = None;
        }
        slot.last = Some(last);
        if follow {
            slot.settling = Some((round, what.to_json()));
        } else {
            woken.notify_all();
        }
    }
    if follow {
        super::follow(state);
        let mut slots = lock.lock_ok();
        let slot = slot_of(&mut slots, state);
        if slot.settling.as_ref().is_some_and(|(r, _)| *r == round) {
            slot.settling = None;
        }
        woken.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// 2030-01-02 00:00:00, in seconds.
    const JAN2: u64 = 21_916 * 86_400;
    /// The most a test waits for one to end.
    const WAIT: Duration = Duration::from_secs(60);

    fn put(dir: &Path, rel: &str, body: &[u8], modified: u64) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(modified))
            .unwrap();
    }

    fn read(dir: &Path, rel: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(rel)).ok()
    }

    /// A plan for the folder remote `dest`, copying the desk's recordings from `rec`.
    fn plan(dest: &Path, rec: &Path, limit: &str) -> Plan {
        let mut p = Plan::from_json(&json!({
            "remote": {"kind": "folder", "path": dest.to_string_lossy()},
            "folder": "IDN", "machine": "box", "limit": limit,
        }))
        .unwrap();
        p.jobs = vec![Job {
            name: "recordings-desk".into(),
            source: rec.to_owned(),
            exclude: vec!["*.part".into()],
        }];
        p
    }

    /// The desk's copy in `dest`: `a.txt` and `songs/b.txt` now, and an older
    /// `songs/b.txt` moved away by a run of 2030-01-04.
    fn a_copy(dest: &Path) {
        let base = dest.join("IDN/recordings-desk/box");
        put(&base, "current/a.txt", b"one", JAN2 - 10);
        put(&base, "current/songs/b.txt", b"two!!", JAN2 + 2 * 86_400);
        put(
            &base,
            "removed/2030-01-04/030405/songs/b.txt",
            b"2",
            JAN2 - 20,
        );
    }

    /// [`ask_with`], the folders this machine may copy those of the plan kept.
    fn asked(
        state: &Path,
        r: &Value,
        kept: Option<Plan>,
        library: &dyn Fn(&Path) -> Option<Arc<LibraryServer>>,
    ) -> Result<(), String> {
        let jobs = kept.as_ref().map(|p| p.jobs.clone()).unwrap_or_default();
        ask_with(state, r, kept, &jobs, library)
    }

    fn no_library(_: &Path) -> Option<Arc<LibraryServer>> {
        None
    }

    /// Waits until none runs for `state`: its status then.
    fn ended(state: &Path) -> Value {
        let end = Instant::now() + WAIT;
        loop {
            let s = status(state);
            if s["running"].is_null() {
                return s;
            }
            assert!(Instant::now() < end, "still running: {s}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_look_says_what_a_restore_would_do_and_is_kept() {
        let d = idn_common::testing::TempDir::new("idn-node-restore-look");
        let (state, dest, rec) = (d.join("state"), d.join("dest"), d.join("rec"));
        std::fs::create_dir_all(&state).unwrap();
        a_copy(&dest);
        put(&rec, "songs/b.txt", b"mine!", JAN2 + 9 * 86_400);
        let r = json!({"do": "look", "job": "recordings-desk", "as_of": null});
        asked(&state, &r, Some(plan(&dest, &rec, "")), &no_library).unwrap();
        let s = ended(&state);
        let last = &s["last"];
        assert_eq!(last["do"], "look");
        assert_eq!(last["job"], "recordings-desk");
        assert!(last["mode"].is_null() && last["as_of"].is_null());
        assert_eq!(
            (&last["stopped"], &last["error"]),
            (&json!(false), &json!(""))
        );
        assert_eq!(last["preview"]["missing"], 1);
        assert_eq!(last["preview"]["differing"], 1);
        assert_eq!(last["days"], json!(["2030-01-03"]));
        assert!(last["done"].is_null());
        assert!(last["ended"].as_u64() >= last["started"].as_u64());
        // Nothing changed here.
        assert_eq!(read(&rec, "a.txt"), None);
        assert_eq!(read(&rec, "songs/b.txt").as_deref(), Some("mine!"));
        assert!(!state.join(WORK_DIR).exists());
        // Still told after a restart.
        SLOTS.0.lock_ok().retain(|s| s.state != state);
        assert_eq!(status(&state)["last"], *last);
    }

    #[test]
    fn a_merge_as_of_a_day_brings_back_that_days_files() {
        let d = idn_common::testing::TempDir::new("idn-node-restore-merge");
        let (state, dest, rec) = (d.join("state"), d.join("dest"), d.join("rec"));
        std::fs::create_dir_all(&state).unwrap();
        a_copy(&dest);
        put(&rec, "songs/b.txt", b"mine!", JAN2 + 9 * 86_400);
        let r = json!({"do": "start", "job": "recordings-desk", "mode": "merge",
            "as_of": "2030-01-02"});
        asked(&state, &r, Some(plan(&dest, &rec, "")), &no_library).unwrap();
        let s = ended(&state);
        let last = &s["last"];
        assert_eq!(last["do"], "start");
        assert_eq!(last["mode"], "merge");
        assert_eq!(last["as_of"], "2030-01-02");
        assert_eq!(
            (&last["stopped"], &last["error"]),
            (&json!(false), &json!(""))
        );
        assert_eq!(last["days"], json!([]));
        assert_eq!(last["done"]["fetched"], 2);
        assert_eq!(last["done"]["beside_count"], 1);
        assert_eq!(last["preview"]["missing"], 1);
        assert_eq!(read(&rec, "a.txt").as_deref(), Some("one"));
        assert_eq!(read(&rec, "songs/b.txt").as_deref(), Some("mine!"));
        assert_eq!(read(&rec, "songs/b (2).txt").as_deref(), Some("2"));
        assert!(!state.join(WORK_DIR).exists());
        assert!(!restoring(&state));
        let kept: Value = idn_common::fsutil::load_json(&state.join(LAST_FILE))
            .unwrap()
            .unwrap();
        assert_eq!(kept, *last);
    }

    /// A machine that holds nothing and was sent no plan to keep restores with the one that
    /// comes with the restore: the folder made, the sign-in written nowhere.
    #[test]
    fn a_new_machine_restores_with_the_plan_it_is_handed() {
        let d = idn_common::testing::TempDir::new("idn-node-restore-new");
        let (state, dest, rec) = (d.join("state"), d.join("dest"), d.join("not/there/rec"));
        std::fs::create_dir_all(&state).unwrap();
        a_copy(&dest);
        let handed = plan(&dest, &rec, "");
        let look = json!({"do": "look", "job": "recordings-desk", "as_of": null,
            "plan": handed.to_json()});
        ask_with(&state, &look, None, &handed.jobs, &no_library).unwrap();
        let s = ended(&state);
        assert_eq!(s["last"]["error"], "", "{s}");
        assert_eq!(s["last"]["preview"]["missing"], 2);
        assert!(!rec.exists(), "a look makes nothing");
        let start = json!({"do": "start", "job": "recordings-desk", "mode": "merge",
            "as_of": null, "plan": handed.to_json()});
        ask_with(&state, &start, None, &handed.jobs, &no_library).unwrap();
        let s = ended(&state);
        assert_eq!(s["last"]["error"], "", "{s}");
        assert_eq!(read(&rec, "a.txt").as_deref(), Some("one"));
        assert_eq!(read(&rec, "songs/b.txt").as_deref(), Some("two!!"));
        // Neither kept as a plan nor in what is said of the restore.
        assert!(!state.join(crate::cloud::PLAN_FILE).exists());
        let place = dest.to_string_lossy().into_owned();
        for e in std::fs::read_dir(&state).unwrap() {
            let p = e.unwrap().path();
            let text = std::fs::read_to_string(&p).unwrap();
            assert!(!text.contains(&place), "{}: {text}", p.display());
        }
        assert!(!s.to_string().contains(&place), "{s}");
        // One that can't be read is refused.
        let bad = json!({"do": "look", "job": "recordings-desk", "plan": {"machine": ""}});
        let e = ask_with(&state, &bad, None, &handed.jobs, &no_library).unwrap_err();
        assert!(e.contains("the plan"), "{e}");
    }

    /// The Site Manager tells a machine that holds nothing yet, again and again, that there
    /// is no plan for it: a restore that came with its own goes on, and what it owes stays
    /// known; one with the kept plan ends with that plan.
    #[test]
    fn no_plan_to_keep_doesnt_end_a_restore_that_came_with_its_own() {
        let d = idn_common::testing::TempDir::new("idn-node-restore-no-plan");
        let (state, dest, rec) = (d.join("state"), d.join("dest"), d.join("rec"));
        std::fs::create_dir_all(&state).unwrap();
        // A file that takes the better part of an hour at the plan's speed.
        put(
            &dest.join("IDN/recordings-desk/box"),
            "current/big.bin",
            &vec![7u8; 256 << 10],
            JAN2,
        );
        let p = plan(&dest, &rec, "100B");
        let mut r = json!({"do": "start", "job": "recordings-desk", "mode": "merge",
            "as_of": null, "plan": p.to_json()});
        ask_with(&state, &r, None, &p.jobs, &no_library).unwrap();
        let owed = engine::owed_file(&state, "recordings-desk");
        let end = Instant::now() + WAIT;
        while !owed.exists() {
            assert!(Instant::now() < end, "what it owes is not kept");
            std::thread::sleep(Duration::from_millis(20));
        }
        let none = json!({"plan": null, "library": true, "recordings": true}).to_string();
        crate::cloud::handle(&state, none.as_bytes(), Some("site")).unwrap();
        assert!(restoring(&state));
        assert!(owed.exists());
        stop(&state, WAIT);
        assert!(!restoring(&state));
        // Stopped, and told so again: what is still owed stays known.
        crate::cloud::handle(&state, none.as_bytes(), Some("site")).unwrap();
        assert!(owed.exists());
        // With the kept plan: ended.
        r.as_object_mut().unwrap().remove("plan");
        ask_with(&state, &r, Some(p.clone()), &p.jobs, &no_library).unwrap();
        crate::cloud::handle(&state, none.as_bytes(), Some("site")).unwrap();
        assert!(!restoring(&state));
        crate::cloud::stop(&state);
    }

    #[test]
    fn what_cant_be_done_is_refused() {
        let d = idn_common::testing::TempDir::new("idn-node-restore-refused");
        let (state, dest, rec) = (d.join("state"), d.join("dest"), d.join("rec"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&rec).unwrap();
        a_copy(&dest);
        // No plan kept here.
        let e = ask(&state, &json!({"do": "look", "job": "recordings-desk"})).unwrap_err();
        assert!(e.contains("no backup plan"), "{e}");
        let p = || Some(plan(&dest, &rec, ""));
        let refused = |r: Value| asked(&state, &r, p(), &no_library).unwrap_err();
        let e = refused(json!({"do": "look", "job": "elsewhere"}));
        assert!(e.contains("elsewhere"), "{e}");
        refused(json!({"do": "look"}));
        refused(json!({"do": "go", "job": "recordings-desk"}));
        // A restore's mode is needed.
        refused(json!({"do": "start", "job": "recordings-desk"}));
        refused(json!({"do": "start", "job": "recordings-desk", "mode": "both"}));
        for day in [
            json!("2030-1-2"),
            json!("last week"),
            json!(20300102),
            json!("2030-13-01"),
        ] {
            refused(json!({"do": "look", "job": "recordings-desk", "as_of": day}));
        }
        // A library that isn't open.
        let mut with_library = plan(&dest, &rec, "");
        with_library.jobs.push(Job {
            name: idn_cloud::backup::LIBRARY_JOB.into(),
            source: d.join("media"),
            exclude: Vec::new(),
        });
        let r = json!({"do": "look", "job": idn_cloud::backup::LIBRARY_JOB});
        let e = asked(&state, &r, Some(with_library), &no_library).unwrap_err();
        assert!(e.contains("library"), "{e}");
        // None of it began anything; a stop with none running is no error.
        assert_eq!(status(&state), json!({"running": null, "last": null}));
        asked(&state, &json!({"do": "stop"}), p(), &no_library).unwrap();
        assert!(day_ok("2030-01-02"));
    }

    #[test]
    fn one_at_a_time_and_a_stop_ends_it() {
        let d = idn_common::testing::TempDir::new("idn-node-restore-stop");
        let (state, dest, rec) = (d.join("state"), d.join("dest"), d.join("rec"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&rec).unwrap();
        // A file that takes the better part of an hour at the plan's speed.
        put(
            &dest.join("IDN/recordings-desk/box"),
            "current/big.bin",
            &vec![7u8; 256 << 10],
            JAN2,
        );
        let p = || Some(plan(&dest, &rec, "100B"));
        let r = json!({"do": "start", "job": "recordings-desk", "mode": "replace",
            "as_of": null});
        asked(&state, &r, p(), &no_library).unwrap();
        let s = status(&state);
        assert_eq!(s["running"]["do"], "start");
        assert_eq!(s["running"]["mode"], "replace");
        assert!(restoring(&state));
        // Another, or a look, waits for its end.
        let e = asked(&state, &r, p(), &no_library).unwrap_err();
        assert!(e.contains("already running"), "{e}");
        let look = json!({"do": "look", "job": "recordings-desk"});
        assert!(asked(&state, &look, p(), &no_library).is_err());
        asked(&state, &json!({"do": "stop"}), p(), &no_library).unwrap();
        let s = ended(&state);
        let last = &s["last"];
        assert_eq!(last["stopped"], true);
        assert_eq!(last["error"], "");
        assert_eq!(last["mode"], "replace");
        assert!(!restoring(&state));
        // Whole files only.
        assert_eq!(std::fs::read_dir(&rec).unwrap().count(), 0);
        assert!(!state.join(WORK_DIR).exists());
        // Another may begin now.
        asked(&state, &look, p(), &no_library).unwrap();
        stop(&state, WAIT);
        assert!(status(&state)["running"].is_null());
    }
}
