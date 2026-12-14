//! The nightly copy ([`Backup`]): some folders ([`Job`]) copied to a remote ([`Plan`]) in
//! the hours they may be ([`Plan::from_hour`]–[`Plan::to_hour`], local time), at the speed
//! they may take ([`Plan::limit`]), one after the other, each once a night.
//!
//! In the remote, under the plan's folder: `JOB/current/…` the files as they are here,
//! under their real names (readable without IDN), and `JOB/removed/YYYY-MM-DD/…` the
//! files that were deleted or replaced here that night, kept [`Plan::keep_days`] days.
//! After the first night only new and changed files are sent. A copy still going at the
//! end of its hours is stopped and goes on the next night where it was.

use crate::{Rclone, Remote};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// How often a running copy is looked at.
const LOOK: Duration = Duration::from_secs(5);
/// How long the runner rests between looks at the clock.
const REST: Duration = Duration::from_secs(20);
/// After rclone failed to start: tried again after this long.
const START_AGAIN: Duration = Duration::from_secs(300);

/// A folder to copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// Its name, its folder's name in the remote: `site`, `library`, `recordings`.
    pub name: String,
    /// The folder here.
    pub source: PathBuf,
    /// What in it isn't copied, as rclone's filter rules (`.library/trash/**`).
    pub exclude: Vec<String>,
}

/// Where and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub remote: Remote,
    /// The folder in the remote everything goes under ("" its top).
    pub folder: String,
    pub jobs: Vec<Job>,
    /// Local hours it may run: from (0–23) to (0–23, not included); the same: all day.
    pub from_hour: u8,
    pub to_hour: u8,
    /// The most it may send a second, as rclone writes it (`5M`); empty: no limit.
    pub limit: String,
    /// Days files deleted or replaced here are kept in the remote's `removed`.
    pub keep_days: u32,
}

impl Plan {
    /// Where and when, as sent to a machine ([`crate::LINK_CLOUD`]), the sign-in with it
    /// (not the jobs: each machine has its own).
    pub fn to_json(&self) -> Value {
        json!({"remote": self.remote.to_json(), "folder": self.folder,
            "from_hour": self.from_hour, "to_hour": self.to_hour, "limit": self.limit,
            "keep_days": self.keep_days})
    }

    /// From [`Plan::to_json`]'s form, with no jobs.
    pub fn from_json(v: &Value) -> Result<Plan, String> {
        let hour = |k: &str, d: u8| -> Result<u8, String> {
            match v[k].as_u64() {
                None => Ok(d),
                Some(h) if h < 24 => Ok(h as u8),
                Some(_) => Err(format!("{k}: 0 to 23")),
            }
        };
        let keep_days = v["keep_days"].as_u64().unwrap_or(30);
        if !(1..=3650).contains(&keep_days) {
            return Err("keep_days: 1 to 3650".into());
        }
        let limit = v["limit"].as_str().unwrap_or("").trim().to_owned();
        if !limit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':'))
        {
            return Err("limit: as rclone writes it (5M, 500k), or empty".into());
        }
        Ok(Plan {
            remote: Remote::from_json(&v["remote"])?,
            folder: v["folder"].as_str().unwrap_or("").trim().to_owned(),
            jobs: Vec::new(),
            from_hour: hour("from_hour", 1)?,
            to_hour: hour("to_hour", 5)?,
            limit,
            keep_days: keep_days as u32,
        })
    }
}

impl Default for Plan {
    fn default() -> Self {
        Plan {
            remote: Remote::Folder {
                path: String::new(),
            },
            folder: String::new(),
            jobs: Vec::new(),
            from_hour: 1,
            to_hour: 5,
            limit: String::new(),
            keep_days: 30,
        }
    }
}

/// How one folder's copy is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobState {
    pub name: String,
    pub running: bool,
    /// The last whole copy (Unix seconds; 0 none yet).
    pub last_ok: u64,
    /// Why the last one failed or stopped ("" it didn't).
    pub last_error: String,
    /// The copy running now, or the last: bytes and files sent.
    pub bytes: u64,
    pub files: u64,
    /// The night it was last done (`YYYY-MM-DD` of the hours' start).
    done_night: String,
}

#[derive(Debug, Default)]
struct State {
    jobs: Vec<JobState>,
    /// rclone isn't there or won't start: why.
    program: String,
    run_now: bool,
}

/// The nightly copy, running on its own thread until dropped.
pub struct Backup {
    state: Arc<(Mutex<State>, Condvar)>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Backup {
    /// Starts copying by `plan`, rclone's files in `work`.
    pub fn start(work: PathBuf, plan: Plan) -> Backup {
        let state = Arc::new((
            Mutex::new(State {
                jobs: plan
                    .jobs
                    .iter()
                    .map(|j| JobState {
                        name: j.name.clone(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (state, stop) = (state.clone(), stop.clone());
            std::thread::Builder::new()
                .name("idn-backup".into())
                .spawn(move || run(&work, &plan, &state, &stop))
                .ok()
        };
        Backup {
            state,
            stop,
            thread,
        }
    }

    /// Copies now, outside its hours too (once).
    pub fn run_now(&self) {
        self.state.0.lock_ok().run_now = true;
        self.state.1.notify_all();
    }

    /// How it is doing: `{"program", "jobs": [{"name", "running", "last_ok",
    /// "last_error", "bytes", "files"}]}`.
    pub fn status(&self) -> Value {
        let st = self.state.0.lock_ok();
        json!({
            "program": st.program,
            "jobs": st.jobs.iter().map(|j| json!({"name": j.name, "running": j.running,
                "last_ok": j.last_ok, "last_error": j.last_error, "bytes": j.bytes,
                "files": j.files})).collect::<Vec<_>>(),
        })
    }
}

impl Drop for Backup {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.state.1.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The night now belongs to, if now is in the hours `from`–`to`: the date the hours
/// began (`YYYY-MM-DD`).
fn night(from: u8, to: u8, now: &idn_open_protocol::localtime::LocalTime) -> Option<String> {
    let h = now.hour;
    let date = |t: &idn_open_protocol::localtime::LocalTime| {
        format!("{:04}-{:02}-{:02}", t.year, t.month, t.day)
    };
    if from == to {
        return Some(date(now));
    }
    if from < to {
        return (from..to).contains(&h).then(|| date(now));
    }
    // (Hours across midnight: after midnight, the night began yesterday.)
    if h >= from {
        Some(date(now))
    } else if h < to {
        let (y, m, d) = day_before(now.year, now.month, now.day);
        Some(format!("{y:04}-{m:02}-{d:02}"))
    } else {
        None
    }
}

/// The date before `y-m-d`.
fn day_before(y: i32, m: u8, d: u8) -> (i32, u8, u8) {
    if d > 1 {
        return (y, m, d - 1);
    }
    let (y, m) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let last = match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (y, m, last)
}

fn run(
    work: &std::path::Path,
    plan: &Plan,
    state: &Arc<(Mutex<State>, Condvar)>,
    stop: &AtomicBool,
) {
    let mut rclone: Option<Rclone> = None;
    let mut failed_at: Option<std::time::Instant> = None;
    // A "now" under way: its own round of the jobs.
    let mut now_round: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        let now = idn_open_protocol::localtime::now();
        let run_now = state.0.lock_ok().run_now;
        if run_now && now_round.is_none() {
            now_round = Some(format!("now-{}", idn_common::epoch::secs()));
        }
        let tonight = night(plan.from_hour, plan.to_hour, &now);
        let key = now_round.clone().or(tonight).unwrap_or_default();
        let due: Option<usize> = (!key.is_empty())
            .then(|| {
                let st = state.0.lock_ok();
                (0..plan.jobs.len()).find(|i| st.jobs[*i].done_night != key)
            })
            .flatten();
        let Some(i) = due else {
            // Nothing to do: rclone let go of until the next night.
            state.0.lock_ok().run_now = false;
            now_round = None;
            if let Some(r) = rclone.take() {
                r.stop();
            }
            rest(state, REST);
            continue;
        };
        if rclone.is_none() {
            if failed_at.is_some_and(|t| t.elapsed() < START_AGAIN) {
                rest(state, REST);
                continue;
            }
            match Rclone::start(&work.join("rclone")) {
                Ok(r) => {
                    let rate = if plan.limit.trim().is_empty() {
                        "off".to_owned()
                    } else {
                        plan.limit.trim().to_owned()
                    };
                    if let Err(e) = r.call("core/bwlimit", &json!({ "rate": rate })) {
                        idn_open_protocol::log::log(&format!("backup: speed limit: {e}"));
                    }
                    state.0.lock_ok().program.clear();
                    rclone = Some(r);
                    failed_at = None;
                }
                Err(e) => {
                    state.0.lock_ok().program = e.to_string();
                    idn_open_protocol::log::log(&format!("backup: {e}"));
                    failed_at = Some(std::time::Instant::now());
                    continue;
                }
            }
        }
        let Some(r) = rclone.as_ref() else { continue };
        let job = &plan.jobs[i];
        let date = format!("{:04}-{:02}-{:02}", now.year, now.month, now.day);
        let result = copy(r, plan, job, &date, state, i, stop, now_round.is_some());
        let mut st = state.0.lock_ok();
        let js = &mut st.jobs[i];
        js.running = false;
        match result {
            Ok(()) => {
                js.last_ok = idn_common::epoch::secs();
                js.last_error.clear();
                js.done_night = key.clone();
            }
            Err(e) => {
                js.last_error = e.to_string();
                // (Stopped at the end of its hours: goes on the next night. Failed: not
                // tried again tonight.)
                js.done_night = key.clone();
                idn_open_protocol::log::log(&format!("backup: {}: {e}", job.name));
            }
        }
        drop(st);
        if !r.running() {
            // (rclone stopped under it: started afresh for the next.)
            rclone = None;
        } else if result_is_ok_for_prune(&state.0.lock_ok().jobs[i]) {
            prune(r, plan, job);
        }
    }
    if let Some(r) = rclone.take() {
        r.stop();
    }
}

fn result_is_ok_for_prune(js: &JobState) -> bool {
    js.last_error.is_empty()
}

/// Waits `d`, or until woken (a "now", the stop).
fn rest(state: &Arc<(Mutex<State>, Condvar)>, d: Duration) {
    let st = state.0.lock_ok();
    if st.run_now {
        return;
    }
    let _ = state.1.wait_timeout(st, d);
}

/// One folder copied, until done, failed, stopped or out of its hours.
#[allow(clippy::too_many_arguments)]
fn copy(
    r: &Rclone,
    plan: &Plan,
    job: &Job,
    date: &str,
    state: &Arc<(Mutex<State>, Condvar)>,
    i: usize,
    stop: &AtomicBool,
    run_now: bool,
) -> std::io::Result<()> {
    if !job.source.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} isn't there", job.source.display()),
        ));
    }
    let base = |s: &str| {
        let f = plan.folder.trim_matches('/');
        if f.is_empty() {
            format!("{}/{s}", job.name)
        } else {
            format!("{f}/{}/{s}", job.name)
        }
    };
    let started = r.call(
        "sync/sync",
        &json!({
            "srcFs": job.source.to_string_lossy(),
            "dstFs": plan.remote.fs(&base("current")),
            "_async": true,
            "_config": {"BackupDir": plan.remote.fs(&base(&format!("removed/{date}")))},
            "_filter": {"ExcludeRule": job.exclude},
        }),
    )?;
    let id = started["jobid"]
        .as_u64()
        .ok_or_else(|| std::io::Error::other(format!("rclone didn't start the copy: {started}")))?;
    {
        let mut st = state.0.lock_ok();
        let js = &mut st.jobs[i];
        js.running = true;
        js.bytes = 0;
        js.files = 0;
    }
    loop {
        std::thread::sleep(LOOK);
        let s = r.call("job/status", &json!({ "jobid": id }))?;
        if let Ok(stats) = r.call(
            "core/stats",
            &json!({"group": format!("job/{id}"), "short": true}),
        ) {
            let mut st = state.0.lock_ok();
            st.jobs[i].bytes = stats["bytes"].as_u64().unwrap_or(0);
            st.jobs[i].files = stats["transfers"].as_u64().unwrap_or(0);
        }
        if s["finished"] == true {
            return if s["success"] == true {
                Ok(())
            } else {
                Err(std::io::Error::other(
                    s["error"].as_str().unwrap_or("failed").to_owned(),
                ))
            };
        }
        let out_of_hours = !run_now
            && night(
                plan.from_hour,
                plan.to_hour,
                &idn_open_protocol::localtime::now(),
            )
            .is_none();
        if stop.load(Ordering::Relaxed) || out_of_hours {
            let _ = r.call("job/stop", &json!({ "jobid": id }));
            return Err(std::io::Error::other(if out_of_hours {
                "stopped at the end of its hours: goes on the next night"
            } else {
                "stopped"
            }));
        }
    }
}

/// `removed` nights older than the plan's days deleted from the remote.
fn prune(r: &Rclone, plan: &Plan, job: &Job) {
    let f = plan.folder.trim_matches('/');
    let removed = if f.is_empty() {
        format!("{}/removed", job.name)
    } else {
        format!("{f}/{}/removed", job.name)
    };
    let Ok(l) = r.call(
        "operations/list",
        &json!({"fs": plan.remote.fs(&removed), "remote": "", "opt": {"dirsOnly": true}}),
    ) else {
        return;
    };
    let keep = idn_common::epoch::secs().saturating_sub(u64::from(plan.keep_days) * 86_400);
    for d in l["list"].as_array().into_iter().flatten() {
        let Some(name) = d["Name"].as_str() else {
            continue;
        };
        if days_since_1970(name).is_some_and(|day| day * 86_400 < keep) {
            let _ = r.call(
                "operations/purge",
                &json!({"fs": plan.remote.fs(&format!("{removed}/{name}")), "remote": ""}),
            );
        }
    }
}

/// `YYYY-MM-DD` as days since 1970-01-01.
fn days_since_1970(s: &str) -> Option<u64> {
    let mut p = s.splitn(3, '-');
    let y: i64 = p.next()?.parse().ok()?;
    let m: i64 = p.next()?.parse().ok()?;
    let d: i64 = p.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || s.len() != 10 {
        return None;
    }
    // (Civil date to days: the proleptic Gregorian calendar.)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    u64::try_from(era * 146_097 + doe - 719_468).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::localtime::LocalTime;

    fn at(day: u8, hour: u8) -> LocalTime {
        LocalTime {
            year: 2026,
            month: 12,
            day,
            hour,
            minute: 0,
            second: 0,
            weekday: 0,
        }
    }

    #[test]
    fn its_hours() {
        assert_eq!(night(1, 5, &at(14, 0)), None);
        assert_eq!(night(1, 5, &at(14, 1)).as_deref(), Some("2026-12-14"));
        assert_eq!(night(1, 5, &at(14, 5)), None);
        // Across midnight: one night from 22 to 4.
        assert_eq!(night(22, 4, &at(14, 23)).as_deref(), Some("2026-12-14"));
        assert_eq!(night(22, 4, &at(15, 3)).as_deref(), Some("2026-12-14"));
        assert_eq!(day_before(2027, 1, 1), (2026, 12, 31));
        assert_eq!(day_before(2028, 3, 1), (2028, 2, 29));
        assert_eq!(night(22, 4, &at(15, 12)), None);
        assert!(night(0, 0, &at(15, 12)).is_some());
    }

    #[test]
    fn dates_as_days() {
        assert_eq!(days_since_1970("1970-01-01"), Some(0));
        assert_eq!(days_since_1970("2026-12-14"), Some(20_801));
        assert_eq!(days_since_1970("2026-13-14"), None);
        assert_eq!(days_since_1970("later"), None);
    }
}
