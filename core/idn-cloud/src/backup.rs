//! The nightly copy ([`Backup`]): some folders ([`Job`]) of one machine copied to a remote
//! ([`Plan`]) in the hours they may be ([`Plan::from_hour`]–[`Plan::to_hour`], local
//! time), at the speed they may take ([`Plan::limit`], shared with the other copies on the
//! same machine and changed as a copy runs: [`Speed`]), one after the other, each once a
//! night.
//!
//! In the remote, under the plan's folder, each job of each machine has a folder of its
//! own, `JOB/MACHINE` ([`Plan::machine`], made by [`machine_folder`]: the machine's name
//! and the start of its fingerprint), so machines never touch each other's copies, and two
//! jobs of one machine never share one ([`job_folders`]):
//! - `JOB/MACHINE/current/…`: the files as they are here, under their real names
//!   (readable without IDN);
//! - `JOB/MACHINE/removed/YYYY-MM-DD/HHMMSS/…`: the files deleted or replaced here by the
//!   run that began then, kept [`Plan::keep_days`] days. Each run has a folder of its own,
//!   so a file removed twice in one day keeps both copies.
//!
//! After the first night only new and changed files are sent. A copy still going at the
//! end of its hours is stopped and goes on the next night where it was (a file cut off
//! mid-way is sent again whole: one too large for the hours at the speed it takes is
//! said in the job's `warning`); the next night it goes after the others, so one large
//! job doesn't keep the rest from running. Before the first job of a round the remote is
//! looked at once: a refused sign-in is each job's error, as rclone says it, and no job
//! starts. A copy that fails
//! (rclone ended under it, the remote unreachable) is tried again while its hours last:
//! [`RETRY_FIRST`] later, the wait doubling up to [`RETRY_MOST`]; a copy asked for now
//! ([`Backup::run_now`]) is tried again once. A "now" or [`Backup::wake`] tries at once
//! what waits (rclone that wouldn't start, a copy to try again).
//!
//! A run is held back (it fails, and the copy stays whole as it was) when the folder here
//! has no files while its copy has some, or, with a copy of [`HOLD_BACK_MIN_FILES`] files
//! or more, has none of those or lost more than [`Plan::hold_back_percent`] of them since:
//! a disk that isn't mounted leaves an empty folder in its place. A file
//! whose name a copy can't keep is passed over, the others copied, and named in the
//! job's `warning`.
//!
//! A folder and an S3 store are copied to by this crate's own code ([`crate::own`]: no
//! rclone program is started or needed); every other kind of remote through rclone. What
//! either leaves in the remote is the same, so a copy begun by one is carried on by the
//! other.

use crate::own;
use crate::speed::Member;
use crate::{Rclone, Remote, Speed};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often a running copy is looked at.
const LOOK: Duration = Duration::from_secs(5);
/// How soon a stop is seen while a copy runs (the wait between looks is cut into these).
const STOP_STEP: Duration = Duration::from_millis(100);
/// How long the runner rests between looks at the clock.
const REST: Duration = Duration::from_secs(20);
/// After rclone failed to start: tried again after this long (or at a "now").
const START_AGAIN: Duration = Duration::from_secs(300);
/// A failed copy is tried again this long after its first failure…
pub const RETRY_FIRST: Duration = Duration::from_secs(60);
/// …the wait doubling after each, to at most this.
pub const RETRY_MOST: Duration = Duration::from_secs(15 * 60);
/// How many times a copy asked for now is tried again after failing.
const NOW_RETRIES: u32 = 1;
/// The share of a copy's files (percent) that may be gone here at once before a run is
/// held back, unless the plan says another ([`Plan::hold_back_percent`]).
pub const HOLD_BACK_PERCENT: u32 = 50;
/// A copy of fewer files than this is held back only when the folder here has no files at
/// all: in a folder of one or two files, each replaced under a new name, all of them are
/// gone at every run.
pub const HOLD_BACK_MIN_FILES: usize = 10;
/// Files passed over that a job's warning names, at most (the others are counted).
const NAMED_MOST: usize = 5;
/// The longest a machine's name is kept in its folder's name.
const NAME_MOST: usize = 60;

/// The job copying a media library: its readable index is written before each run
/// ([`put_readable_index`]), and the recordings being made in it are left out of that
/// run.
pub const LIBRARY_JOB: &str = "library";

/// Where a library's readable index is written in its folder before each copy, for the
/// copy to carry ([`put_readable_index`]).
pub const READABLE_INDEX: &str = ".library/index-readable.json";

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
    /// This machine's folder under each job's ([`machine_folder`]): set by the Site
    /// Manager, which keeps one per machine.
    pub machine: String,
    pub jobs: Vec<Job>,
    /// Local hours it may run: from (0–23) to (0–23, not included); the same: all day.
    pub from_hour: u8,
    pub to_hour: u8,
    /// The most it may send a second, as rclone writes it (`5M`); empty: no limit. Shared
    /// by the copies sending on a machine ([`Speed`]).
    pub limit: String,
    /// Days files deleted or replaced here are kept in the remote's `removed`.
    pub keep_days: u32,
    /// A run is held back when more than this share (percent, 1–100) of the files a
    /// job's copy has are gone here at once, or all of them, the copy having
    /// [`HOLD_BACK_MIN_FILES`] or more; 0, or a smaller copy: only when the folder here has
    /// no files at all. [`HOLD_BACK_PERCENT`] when not set.
    pub hold_back_percent: u32,
}

impl Plan {
    /// Where and when, as sent to a machine ([`crate::LINK_CLOUD`]), the sign-in with it
    /// (not the jobs: each machine has its own).
    pub fn to_json(&self) -> Value {
        json!({"remote": self.remote.to_json(), "folder": self.folder,
            "machine": self.machine, "from_hour": self.from_hour, "to_hour": self.to_hour,
            "limit": self.limit, "keep_days": self.keep_days,
            "hold_back_percent": self.hold_back_percent})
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
        let hold_back = v["hold_back_percent"]
            .as_u64()
            .unwrap_or(u64::from(HOLD_BACK_PERCENT));
        if hold_back > 100 {
            return Err("hold_back_percent: 0 to 100".into());
        }
        let limit = v["limit"].as_str().unwrap_or("").trim().to_owned();
        if !crate::rc::limit_ok(&limit) {
            return Err("limit: as rclone writes it (5M, 500k), or empty".into());
        }
        let machine = v["machine"].as_str().unwrap_or("").to_owned();
        if !folder_name_ok(&machine) {
            return Err("machine: this machine's folder's name (a plain name)".into());
        }
        Ok(Plan {
            remote: Remote::from_json(&v["remote"])?,
            folder: v["folder"].as_str().unwrap_or("").trim().to_owned(),
            machine,
            jobs: Vec::new(),
            from_hour: hour("from_hour", 1)?,
            to_hour: hour("to_hour", 5)?,
            limit,
            keep_days: keep_days as u32,
            hold_back_percent: hold_back as u32,
        })
    }

    /// The folder of a job (its folder's name, [`job_folders`]) of this machine in the
    /// remote, from the remote's top: `FOLDER/JOB/MACHINE`.
    pub fn job_path(&self, job_folder: &str) -> String {
        [self.folder.as_str(), job_folder, self.machine.as_str()]
            .iter()
            .map(|p| p.trim_matches('/'))
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("/")
    }
}

impl Default for Plan {
    fn default() -> Self {
        Plan {
            remote: Remote::Folder {
                path: String::new(),
                mount: None,
                create: false,
            },
            folder: String::new(),
            machine: String::new(),
            jobs: Vec::new(),
            from_hour: 1,
            to_hour: 5,
            limit: String::new(),
            keep_days: 30,
            hold_back_percent: HOLD_BACK_PERCENT,
        }
    }
}

/// What a running copy ([`Backup`]) is started from, for telling whether a changed plan
/// needs a new one: the plan and its jobs, but its speed, which a running copy takes as it
/// changes ([`Speed::set_limit`]: a file under way too, where a new copy would send it
/// again whole).
pub fn start_key(plan: &Plan) -> String {
    let mut v = plan.to_json();
    if let Some(o) = v.as_object_mut() {
        o.remove("limit");
    }
    format!("{:?}", (v, &plan.jobs))
}

/// `s` made a folder's name every remote takes and every system shows: the characters
/// Windows, Drive or a share refuse (`/ \ : * ? " < > |`, controls) as `_`, no dots or
/// spaces at either end (hidden, or dropped by Windows), at most `most` characters.
fn clean(s: &str, most: usize) -> String {
    let refused = |c: char| {
        c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    };
    let s: String = s
        .chars()
        .map(|c| if refused(c) { '_' } else { c })
        .collect();
    let s: String = s
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .chars()
        .take(most)
        .collect();
    s.trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_owned()
}

/// Whether `s` is a plain folder's name, as [`machine_folder`] and [`job_folders`] make
/// them.
pub fn folder_name_ok(s: &str) -> bool {
    !s.is_empty() && clean(s, 200) == s
}

/// A machine's folder's name in the remote: its name made safe for a folder, and the
/// first `digits` of its fingerprint (`Stage PC (3fa9c1)`): readable without IDN, and two
/// machines of one name kept apart. The Site Manager gives each machine one and keeps it
/// (a renamed machine goes on in its folder); where two would meet, it takes more digits.
pub fn machine_folder(name: &str, fingerprint: &str, digits: usize) -> String {
    let mut n = clean(name, NAME_MOST);
    if n.is_empty() {
        n = "machine".into();
    }
    let fp: String = fingerprint
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(digits)
        .collect::<String>()
        .to_ascii_lowercase();
    if fp.is_empty() {
        n
    } else {
        format!("{n} ({fp})")
    }
}

/// The jobs' folders' names, in their order: each job's name made safe for a folder; one
/// that would meet an earlier one (letter case aside: some remotes don't tell them apart)
/// gets ` (2)`, ` (3)`…
pub fn job_folders(jobs: &[Job]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(jobs.len());
    for j in jobs {
        let mut base = clean(&j.name, NAME_MOST);
        if base.is_empty() {
            base = "job".into();
        }
        let taken = |f: &str, out: &[String]| out.iter().any(|o| o.eq_ignore_ascii_case(f));
        let mut name = base.clone();
        let mut n = 2;
        while taken(&name, &out) {
            name = format!("{base} ({n})");
            n += 1;
        }
        out.push(name);
    }
    out
}

/// The wait before trying a failed copy again, after its `tries`th failure (1 the first):
/// [`RETRY_FIRST`], doubled each time, at most [`RETRY_MOST`].
fn retry_wait(tries: u32) -> Duration {
    let first = RETRY_FIRST.as_secs();
    let s = first.saturating_mul(1u64 << tries.saturating_sub(1).min(20));
    Duration::from_secs(s.min(RETRY_MOST.as_secs()))
}

/// A library's index as readable JSON (`made`: the library's own,
/// `idn_library::index::readable_index`) written into its folder `dir` at
/// [`READABLE_INDEX`], through a temporary file renamed into place, for its copy to carry.
/// Nothing written where there is no library (no `.library` folder). A failure is logged,
/// never the copy's.
pub fn put_readable_index(dir: &Path, made: io::Result<String>) {
    if !dir.join(".library").is_dir() {
        return;
    }
    let r = made.and_then(|text| {
        idn_common::fsutil::write_atomic(&dir.join(READABLE_INDEX), text.as_bytes())
    });
    if let Err(e) = r {
        idn_open_protocol::log::log(&format!(
            "backup: the library's readable index in {}: {e} (the copy goes on without it)",
            dir.display()
        ));
    }
}

/// What a program does before each job's run (the readable index of a library): more
/// rules to leave out of that run alone, beside the job's own (a library's recordings
/// being made: copied whole by a later run).
pub type BeforeRun = Arc<dyn Fn(&Job) -> Vec<String> + Send + Sync>;

/// How one folder's copy is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobState {
    pub name: String,
    /// Where its copy is in the remote, from the remote's top ([`Plan::job_path`]).
    pub folder: String,
    pub running: bool,
    /// The last whole copy (Unix seconds; 0 none yet).
    pub last_ok: u64,
    /// Why the last one failed or stopped ("" it didn't).
    pub last_error: String,
    /// When the last run failed (Unix seconds; 0: it didn't: it finished, was stopped,
    /// or was cut off by the end of its hours), with `last_error` saying why.
    pub failed_at: u64,
    /// The copy running now, or the last: bytes and files sent.
    pub bytes: u64,
    pub files: u64,
    /// When it is tried again after failing (Unix seconds; 0 not waiting).
    pub retry_at: u64,
    /// What the last run that finished, or ended at the end of its hours, leaves to be
    /// done about ("" nothing): files passed over because a copy can't keep their names
    /// (named), a file cut off by the hours, too large for them at the speed it took.
    pub warning: String,
    /// The last run was stopped by the end of its hours: the next round takes it after
    /// the others.
    pub cut_off: bool,
    /// The night it was last done (`YYYY-MM-DD` of the hours' start).
    done_night: String,
    /// The round (night or "now") its tries count for, and how many failed.
    round: String,
    tries: u32,
    /// When it may be tried again.
    retry: Option<Instant>,
}

#[derive(Debug, Default)]
struct State {
    jobs: Vec<JobState>,
    /// rclone isn't there or won't start: why.
    program: String,
    /// "Now"s asked for, counted.
    now_seq: u64,
    /// Wake-ups (a "now", [`Backup::wake`]), counted: what waits is tried at once.
    signal: u64,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

/// The nightly copy, running on its own thread until dropped.
pub struct Backup {
    state: Shared,
    machine: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Backup {
    /// Starts copying by `plan`, rclone's files in `work`.
    pub fn start(work: PathBuf, plan: Plan) -> Backup {
        Backup::start_with(work, plan, Arc::new(|_: &Job| Vec::new()))
    }

    /// [`Backup::start`], `before` done before each job's run (a library's readable index,
    /// [`put_readable_index`]).
    pub fn start_with(work: PathBuf, plan: Plan, before: BeforeRun) -> Backup {
        Backup::start_after(None, work, plan, before)
    }

    /// [`Backup::start_with`] once `after` (the copy it replaces, being stopped:
    /// [`Backup::stop_soon`]) has ended, waited for on the new copy's own thread: the
    /// caller never waits, and only one rclone at a time works in `work`.
    pub fn start_after(
        after: Option<Stopping>,
        work: PathBuf,
        plan: Plan,
        before: BeforeRun,
    ) -> Backup {
        let speed = Speed::new(&plan.limit);
        Backup::start_sharing(after, work, plan, before, speed)
    }

    /// [`Backup::start_after`], at `speed` (the plan's, held by the caller from one copy to
    /// the next) instead of the plan's own limit: its rclone takes a share while it copies,
    /// and a change of it as it runs.
    pub fn start_sharing(
        after: Option<Stopping>,
        work: PathBuf,
        plan: Plan,
        before: BeforeRun,
        speed: Arc<Speed>,
    ) -> Backup {
        let folders = job_folders(&plan.jobs);
        let state = Arc::new((
            Mutex::new(State {
                jobs: plan
                    .jobs
                    .iter()
                    .zip(&folders)
                    .map(|(j, f)| JobState {
                        name: j.name.clone(),
                        folder: plan.job_path(f),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let machine = plan.machine.clone();
        let thread = {
            let (state, stop) = (state.clone(), stop.clone());
            std::thread::Builder::new()
                .name("idn-backup".into())
                .spawn(move || {
                    if let Some(old) = after {
                        old.wait();
                    }
                    run(&work, &plan, &folders, &before, &state, &stop, &speed);
                })
                .ok()
        };
        Backup {
            state,
            machine,
            stop,
            thread,
        }
    }

    /// Told to stop, not waited for: its thread ends at its next look (a call to rclone
    /// under way ends first), its rclone with it. What it gives back is waited for by
    /// the next copy in the same folder ([`Backup::start_after`]), or by a stop that must
    /// end ([`Stopping::wait_for`]).
    pub fn stop_soon(mut self) -> Stopping {
        self.stop.store(true, Ordering::Relaxed);
        // (Counted as a wake-up under the lock too: a runner about to rest doesn't miss it.)
        self.state.0.lock_ok().signal += 1;
        self.state.1.notify_all();
        Stopping(self.thread.take())
    }

    /// Copies now, outside its hours too (once), trying at once what waits.
    pub fn run_now(&self) {
        let mut st = self.state.0.lock_ok();
        st.now_seq += 1;
        st.signal += 1;
        drop(st);
        self.state.1.notify_all();
    }

    /// Tries at once what waits: rclone that wouldn't start (a program put right), a copy
    /// to try again.
    pub fn wake(&self) {
        self.state.0.lock_ok().signal += 1;
        self.state.1.notify_all();
    }

    /// How it is doing: `{"program", "machine", "jobs": [{"name", "folder", "running",
    /// "last_ok", "last_error", "failed_at", "bytes", "files", "retry_at", "warning"}]}`.
    pub fn status(&self) -> Value {
        let st = self.state.0.lock_ok();
        json!({
            "program": st.program,
            "machine": self.machine,
            "jobs": st.jobs.iter().map(|j| json!({"name": j.name, "folder": j.folder,
                "running": j.running, "last_ok": j.last_ok, "last_error": j.last_error,
                "failed_at": j.failed_at, "bytes": j.bytes, "files": j.files,
                "retry_at": j.retry_at, "warning": j.warning}))
                .collect::<Vec<_>>(),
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

/// A copy told to stop ([`Backup::stop_soon`]), still ending. Dropped, it ends by itself.
pub struct Stopping(Option<std::thread::JoinHandle<()>>);

impl Stopping {
    /// Waits for its end.
    pub fn wait(mut self) {
        if let Some(t) = self.0.take() {
            let _ = t.join();
        }
    }

    /// Waits up to `most` for its end: `None` once ended, else itself, still ending.
    pub fn wait_for(self, most: Duration) -> Option<Stopping> {
        let end = Instant::now() + most;
        loop {
            let finished = self.0.as_ref()?.is_finished();
            if finished {
                self.wait();
                return None;
            }
            if Instant::now() >= end {
                return Some(self);
            }
            std::thread::sleep(Duration::from_millis(50));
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

/// Whether now (local time) is inside the hours `from`–`to` (the same: all day), as a
/// plan's hours are read.
pub fn in_hours(from: u8, to: u8) -> bool {
    night(from, to, &idn_open_protocol::localtime::now()).is_some()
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

/// Why a copy ended without finishing.
enum Fail {
    /// Its hours ended: it goes on the next night; what that leaves to be done about
    /// ("" nothing: [`JobState::warning`]).
    Hours(String),
    /// The copy is being stopped (its plan changed, the program ends).
    Stopped,
    /// It failed: tried again while its hours last.
    Failed(io::Error),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Fail {
        Fail::Failed(e)
    }
}

fn run(
    work: &Path,
    plan: &Plan,
    folders: &[String],
    before: &BeforeRun,
    state: &Shared,
    stop: &AtomicBool,
    speed: &Arc<Speed>,
) {
    // What copies while a round runs (rclone, or this crate's own code for a folder or
    // an S3 store), sharing the plan's speed.
    let mut held: Option<Engine> = None;
    let mut failed_at: Option<Instant> = None;
    // A "now" under way: its own round of the jobs.
    let mut now_round: Option<String> = None;
    // (From 0, as the state starts: a "now" asked before this thread began is seen.)
    let (mut now_seen, mut signal_seen) = (0u64, 0u64);
    // Each job's last run's `removed` folder: the next never the same.
    let mut stamps: Vec<String> = vec![String::new(); plan.jobs.len()];
    // The round the remote was last found reachable in (looked at once a round).
    let mut remote_ok: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        let now = idn_open_protocol::localtime::now();
        {
            let mut st = state.0.lock_ok();
            if st.signal != signal_seen {
                signal_seen = st.signal;
                failed_at = None;
                for js in &mut st.jobs {
                    js.retry = None;
                    js.retry_at = 0;
                }
            }
            if st.now_seq != now_seen {
                now_seen = st.now_seq;
                now_round = Some(format!("now-{}-{now_seen}", idn_common::epoch::secs()));
            }
        }
        let tonight = night(plan.from_hour, plan.to_hour, &now);
        let key = now_round.clone().or(tonight).unwrap_or_default();
        // The next job to copy, and the soonest a failed one may be tried again.
        let (due, waiting) = {
            let mut st = state.0.lock_ok();
            let mut due: Option<usize> = None;
            let mut waiting: Option<Instant> = None;
            if !key.is_empty() {
                let cut: Vec<bool> = st.jobs.iter().map(|j| j.cut_off).collect();
                for i in run_order(&cut) {
                    let js = &mut st.jobs[i];
                    if js.round != key {
                        js.round = key.clone();
                        js.tries = 0;
                        js.retry = None;
                        js.retry_at = 0;
                    }
                    if js.done_night == key {
                        continue;
                    }
                    match js.retry {
                        Some(t) if t > Instant::now() => {
                            waiting = Some(waiting.map_or(t, |w| w.min(t)));
                        }
                        _ => {
                            due = due.or(Some(i));
                        }
                    }
                }
            } else {
                // (Out of its hours: nothing waits to be tried again.)
                for js in &mut st.jobs {
                    js.retry = None;
                    js.retry_at = 0;
                }
            }
            (due, waiting)
        };
        let Some(i) = due else {
            if let Some(t) = waiting {
                // (A failed job waits to be tried again: rclone kept for it.)
                let d = t.saturating_duration_since(Instant::now()).min(REST);
                rest(state, d, now_seen, signal_seen);
                continue;
            }
            // Nothing to do: the round is over, what copies let go of until the next.
            let_go(held.take());
            if now_round.take().is_none() {
                rest(state, REST, now_seen, signal_seen);
            }
            continue;
        };
        if held.is_none() {
            if failed_at.is_some_and(|t| t.elapsed() < START_AGAIN) {
                rest(state, REST, now_seen, signal_seen);
                continue;
            }
            match Engine::start(work, plan, speed) {
                Ok(e) => {
                    state.0.lock_ok().program.clear();
                    held = Some(e);
                    failed_at = None;
                }
                Err(e) => {
                    state.0.lock_ok().program = e.to_string();
                    idn_open_protocol::log::log(&format!("backup: {e}"));
                    failed_at = Some(Instant::now());
                    // (A "now" can't be done without it: its round ends. The next "now"
                    // tries the program again at once.)
                    now_round = None;
                    continue;
                }
            }
        }
        let Some(engine) = held.as_ref() else {
            continue;
        };
        // The remote looked at once a round before any job: a refused sign-in said as
        // rclone says it, not as whatever each copy would make of it.
        if remote_ok.as_deref() != Some(key.as_str()) {
            if let Err(e) = engine.check(plan) {
                let why = format!("the remote: {e}");
                let still = night(
                    plan.from_hour,
                    plan.to_hour,
                    &idn_open_protocol::localtime::now(),
                );
                let mut st = state.0.lock_ok();
                let due_now = |j: &JobState| {
                    j.done_night != key && j.retry.is_none_or(|t| t <= Instant::now())
                };
                for js in st.jobs.iter_mut().filter(|j| due_now(j)) {
                    let why = plan.remote.hide(&why);
                    failed(js, &why, now_round.is_some(), still.as_deref(), &key);
                }
                continue;
            }
            remote_ok = Some(key.clone());
        }
        // (This run's own rules beside the job's.)
        let mut job = plan.jobs[i].clone();
        job.exclude.extend((**before)(&job));
        let job = &job;
        let stamp = {
            let t = idn_open_protocol::localtime::now();
            let base = format!(
                "{:04}-{:02}-{:02}/{:02}{:02}{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            );
            let mut s = base.clone();
            let mut n = 2;
            while s == stamps[i] || stamps[i].starts_with(&format!("{s}-")) {
                s = format!("{base}-{n}");
                n += 1;
            }
            stamps[i] = s.clone();
            s
        };
        let result = engine.copy(
            work,
            plan,
            job,
            &folders[i],
            &stamp,
            state,
            i,
            stop,
            now_round.is_some(),
        );
        let ok = result.is_ok();
        let still = night(
            plan.from_hour,
            plan.to_hour,
            &idn_open_protocol::localtime::now(),
        );
        let mut st = state.0.lock_ok();
        let js = &mut st.jobs[i];
        js.running = false;
        match result {
            Ok(warning) => {
                js.last_ok = idn_common::epoch::secs();
                js.last_error.clear();
                js.failed_at = 0;
                if !warning.is_empty() {
                    idn_open_protocol::log::log(&format!("backup: {}: {warning}", job.name));
                }
                js.warning = warning;
                js.cut_off = false;
                js.done_night = key.clone();
                js.retry = None;
                js.retry_at = 0;
            }
            Err(Fail::Hours(warning)) => {
                js.last_error = "stopped at the end of its hours: goes on the next night".into();
                js.failed_at = 0;
                if !warning.is_empty() {
                    idn_open_protocol::log::log(&format!("backup: {}: {warning}", job.name));
                }
                js.warning = warning;
                js.cut_off = true;
                js.done_night = key.clone();
            }
            Err(Fail::Stopped) => {
                js.last_error = "stopped".into();
            }
            Err(Fail::Failed(e)) => {
                failed(
                    js,
                    &plan.remote.hide(&e.to_string()),
                    now_round.is_some(),
                    still.as_deref(),
                    &key,
                );
            }
        }
        drop(st);
        if engine.gave_up() {
            // (rclone kept stopping: started afresh for the next. One that stopped once is
            // started again by its keeper within seconds, as its log says.)
            let_go(held.take());
        } else if ok && !stop.load(Ordering::Relaxed) {
            engine.prune(plan, &folders[i], stop);
        }
    }
    let_go(held.take());
}

/// What copies for a round: rclone, or this crate's own code where the destination is a
/// folder or an S3 store ([`own`]); with its share of the plan's speed.
enum Engine {
    Program(Arc<Rclone>, Member),
    Own {
        place: Box<dyn own::Place>,
        limit: Arc<own::Limiter>,
        member: Member,
    },
}

impl Engine {
    /// The one `plan`'s destination takes, started (rclone's work files in `work`).
    fn start(work: &Path, plan: &Plan, speed: &Arc<Speed>) -> io::Result<Engine> {
        match own::place(&plan.remote)? {
            Some(place) => {
                let limit = Arc::new(own::Limiter::new(&speed.limit()));
                let member = speed.join(&limit);
                Ok(Engine::Own {
                    place,
                    limit,
                    member,
                })
            }
            None => {
                let r = Arc::new(Rclone::start_with(&work.join("rclone"), &speed.limit())?);
                let member = speed.join(&r);
                Ok(Engine::Program(r, member))
            }
        }
    }

    /// The destination reached and signed in to ([`check_remote`]).
    fn check(&self, plan: &Plan) -> io::Result<()> {
        match self {
            Engine::Program(r, _) => check_remote(r, plan),
            Engine::Own { place, .. } => {
                plan.remote.mounted()?;
                place.reach(plan.folder.trim_matches('/'))
            }
        }
    }

    /// One folder copied ([`copy`], [`copy_own`]): what is to be done about ("" nothing:
    /// [`JobState::warning`]).
    #[allow(clippy::too_many_arguments)]
    fn copy(
        &self,
        work: &Path,
        plan: &Plan,
        job: &Job,
        folder: &str,
        stamp: &str,
        state: &Shared,
        i: usize,
        stop: &AtomicBool,
        run_now: bool,
    ) -> Result<String, Fail> {
        match self {
            Engine::Program(r, member) => copy(
                r, member, work, plan, job, folder, stamp, state, i, stop, run_now,
            )
            .map(|()| String::new()),
            Engine::Own {
                place,
                limit,
                member,
            } => copy_own(
                place.as_ref(),
                limit,
                member,
                work,
                plan,
                job,
                folder,
                stamp,
                state,
                i,
                stop,
                run_now,
            ),
        }
    }

    /// Whether its program kept stopping and isn't started again (never, for this
    /// crate's own code).
    fn gave_up(&self) -> bool {
        match self {
            Engine::Program(r, _) => r.gave_up(),
            Engine::Own { .. } => false,
        }
    }

    /// `removed` days older than the plan's days deleted.
    fn prune(&self, plan: &Plan, folder: &str, stop: &AtomicBool) {
        match self {
            Engine::Program(r, _) => prune(r, plan, folder, stop),
            Engine::Own { place, .. } => own::prune(
                place.as_ref(),
                &plan.job_path(folder),
                plan.keep_days,
                &|| stop.load(Ordering::Relaxed),
            ),
        }
    }
}

/// A round's engine let go of: no longer sharing the speed, its rclone stopped.
fn let_go(engine: Option<Engine>) {
    match engine {
        Some(Engine::Program(r, member)) => {
            drop(member);
            r.halt();
        }
        Some(Engine::Own { .. }) | None => {}
    }
}

/// Where what was sent for the copy at `base` of `remote` is remembered between runs
/// ([`own::Sent`]), in `work`.
fn sent_file(work: &Path, remote: &Remote, base: &str) -> PathBuf {
    let id =
        idn_open_protocol::hash::sha256_hex(format!("{}\n{base}", remote.public_json()).as_bytes());
    work.join("sent").join(format!("{}.json", &id[..32]))
}

/// One folder copied by this crate's own code ([`own::sync`]), until done, failed,
/// stopped or out of its hours; busy (`member`'s share of the speed) meanwhile. What it
/// passed over is the warning it ends with ("" nothing).
#[allow(clippy::too_many_arguments)]
fn copy_own(
    place: &dyn own::Place,
    limit: &own::Limiter,
    member: &Member,
    work: &Path,
    plan: &Plan,
    job: &Job,
    folder: &str,
    stamp: &str,
    state: &Shared,
    i: usize,
    stop: &AtomicBool,
    run_now: bool,
) -> Result<String, Fail> {
    if !job.source.is_dir() {
        return Err(Fail::Failed(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} isn't there", job.source.display()),
        )));
    }
    plan.remote.mounted().map_err(Fail::Failed)?;
    let _busy = member.busy();
    {
        let mut st = state.0.lock_ok();
        let js = &mut st.jobs[i];
        js.running = true;
        js.bytes = 0;
        js.files = 0;
        js.retry_at = 0;
    }
    let base = plan.job_path(folder);
    let filter = own::Filter::new(&job.exclude);
    let mut sent = own::Sent::load(&sent_file(work, &plan.remote, &base));
    // Why it was ended at a look, and the file on its way then.
    let mut why: Option<Fail> = None;
    let mut slow_look = Instant::now();
    let mut skipped = String::new();
    let done = own::sync(
        place,
        limit,
        &job.source,
        &filter,
        &base,
        stamp,
        plan.hold_back_percent,
        &mut sent,
        &mut |p| {
            if skipped.is_empty() {
                skipped = skipped_warning(&p.skipped);
            }
            {
                let mut st = state.0.lock_ok();
                st.jobs[i].bytes = p.bytes;
                st.jobs[i].files = p.files;
            }
            if stop.load(Ordering::Relaxed) {
                why = Some(Fail::Stopped);
                return true;
            }
            // (The mount and the hours: asked for now and then, not at every look.)
            if slow_look.elapsed() < LOOK {
                return false;
            }
            slow_look = Instant::now();
            // A folder on a share that dropped since the copy began: stopped before
            // more lands on the disk under it.
            if let Err(e) = plan.remote.mounted() {
                why = Some(Fail::Failed(e));
                return true;
            }
            let out_of_hours = !run_now
                && night(
                    plan.from_hour,
                    plan.to_hour,
                    &idn_open_protocol::localtime::now(),
                )
                .is_none();
            if out_of_hours {
                why = Some(Fail::Hours(
                    p.flight
                        .as_ref()
                        .map(|(name, size, speed)| {
                            cut_warning(
                                &InFlight {
                                    name: name.clone(),
                                    size: *size,
                                    speed: *speed,
                                },
                                plan,
                                &member.limit(),
                            )
                        })
                        .unwrap_or_default(),
                ));
                return true;
            }
            false
        },
    );
    match done {
        Ok(()) => Ok(skipped),
        Err(own::End::Cut) => Err(match why {
            Some(Fail::Hours(cut)) if !cut.is_empty() && !skipped.is_empty() => {
                Fail::Hours(format!("{cut}; {skipped}"))
            }
            Some(Fail::Hours(cut)) if cut.is_empty() => Fail::Hours(skipped),
            other => other.unwrap_or(Fail::Stopped),
        }),
        Err(own::End::Failed(e)) => Err(Fail::Failed(e)),
    }
}

/// The warning naming the files `skipped` by a copy because of their names (a folder's
/// name ends in `/`); "" none.
fn skipped_warning(skipped: &[String]) -> String {
    if skipped.is_empty() {
        return String::new();
    }
    // (A name may hold anything: a line break in it would break the log's line.)
    let named: Vec<String> = skipped
        .iter()
        .take(NAMED_MOST)
        .map(|n| n.replace(char::is_control, "\u{fffd}"))
        .collect();
    let more = match skipped.len() - named.len() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!(
        "not copied, because a copy can't keep the name (not UTF-8, or with a \\ in it): \
         {}{more}; rename to have it copied",
        named.join(", ")
    )
}

/// The order jobs are taken in, by whether each was stopped by the end of its hours last
/// time (`cut_off`): those that weren't (never ran, finished, failed) first, then those
/// that were, each in their usual order. So one job too large for the hours doesn't keep
/// the others from ever running.
fn run_order(cut_off: &[bool]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..cut_off.len()).filter(|i| !cut_off[*i]).collect();
    order.extend((0..cut_off.len()).filter(|i| cut_off[*i]));
    order
}

/// A job's run (or the look at the remote before it) failed with `why`: tried again
/// while its hours last (`still`: the night it is now, if inside them), a "now" once;
/// else done for the round `key`.
fn failed(js: &mut JobState, why: &str, now_round: bool, still: Option<&str>, key: &str) {
    js.last_error = why.to_owned();
    js.failed_at = idn_common::epoch::secs();
    js.tries += 1;
    let again = if now_round {
        js.tries <= NOW_RETRIES
    } else {
        still == Some(key)
    };
    if again {
        let wait = retry_wait(js.tries);
        js.retry = Some(Instant::now() + wait);
        js.retry_at = idn_common::epoch::secs() + wait.as_secs();
        idn_open_protocol::log::log(&format!(
            "backup: {}: {why} (tried again in {} min)",
            js.name,
            wait.as_secs().div_ceil(60)
        ));
    } else {
        js.done_night = key.to_owned();
        idn_open_protocol::log::log(&format!("backup: {}: {why}", js.name));
    }
}

/// The remote reached and signed in to: its top (an S3 bucket, a Drive folder, a folder)
/// listed, not the plan's folder in it: that one is often not there yet (rclone logs an
/// error for it), and an S3 store refusing the sign-in may answer a look at a folder path
/// with "is a file" instead of its 403. A top that isn't there yet is fine; a refused
/// sign-in is never taken for that. The error is rclone's own.
///
/// A key allowed only under a prefix (an S3 policy, a B2 key limited to a name prefix)
/// may be refused at the top though it may list and write the plan's folder: when the
/// top is refused, the plan's folder is listed instead, and the top's refusal said only
/// when that fails too.
fn check_remote(r: &Rclone, plan: &Plan) -> io::Result<()> {
    // (A folder on a share that dropped: nothing is copied onto the disk under it.)
    plan.remote.mounted()?;
    let list = |sub: &str| {
        r.call(
            "operations/list",
            &json!({"fs": plan.remote.fs(sub), "remote": "",
                "opt": {"dirsOnly": true, "noMimeType": true, "noModTime": true}}),
        )
    };
    let top = list("");
    let folder = plan.folder.trim_matches('/');
    let top = match top {
        Err(e) if crate::rc::refused(&e.to_string()) && !folder.is_empty() => {
            match list(folder) {
                // (Not there yet but not refused: the key may look there.)
                Ok(_) => return Ok(()),
                Err(f) if f.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(_) => Err(e),
            }
        }
        other => other,
    };
    match top {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.to_string().contains("is a file not a directory") => {
            // (Asked again as a folder, its path ending in `/`: a sign-in the remote
            // refuses is said as that, not taken for a file.)
            let again = r.call(
                "operations/list",
                &json!({"fs": format!("{}/", plan.remote.fs("")), "remote": "",
                    "opt": {"dirsOnly": true, "noMimeType": true, "noModTime": true}}),
            );
            match again {
                Err(f) if crate::rc::refused(&f.to_string()) => Err(f),
                _ => Err(io::Error::new(
                    e.kind(),
                    format!(
                        "{e} (the remote's folder names a file, or the remote refused the \
                         sign-in: check the keys)"
                    ),
                )),
            }
        }
        Err(e) => Err(e),
    }
}

/// Waits `d`, or until woken (a "now", a wake-up, the stop): returns at once when one
/// came that the runner hasn't seen (`now_seen`, `signal_seen`).
fn rest(state: &Shared, d: Duration, now_seen: u64, signal_seen: u64) {
    let st = state.0.lock_ok();
    if st.now_seq != now_seen || st.signal != signal_seen {
        return;
    }
    let _ = state.1.wait_timeout(st, d);
}

/// One folder copied, until done, failed, stopped or out of its hours; its rclone busy
/// (`member`'s share of the speed) meanwhile. The copy is listed first: rclone's own sync
/// would move all of it away for a folder whose disk isn't there ([`own::hold_back`]).
#[allow(clippy::too_many_arguments)]
fn copy(
    r: &Rclone,
    member: &Member,
    work: &Path,
    plan: &Plan,
    job: &Job,
    folder: &str,
    stamp: &str,
    state: &Shared,
    i: usize,
    stop: &AtomicBool,
    run_now: bool,
) -> Result<(), Fail> {
    if !job.source.is_dir() {
        return Err(Fail::Failed(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} isn't there", job.source.display()),
        )));
    }
    // A folder on a share that isn't mounted: no copy is started (one tried again after
    // the share dropped wrote onto the disk under it until the first look found out).
    plan.remote.mounted().map_err(Fail::Failed)?;
    {
        let mut st = state.0.lock_ok();
        let js = &mut st.jobs[i];
        js.running = true;
        js.bytes = 0;
        js.files = 0;
        js.retry_at = 0;
    }
    let there = own::rc::RcPlace::new(r, &plan.remote, &work.join("reading"), stop);
    own::hold_back(
        &there,
        &job.source,
        &own::Filter::new(&job.exclude),
        &plan.job_path(folder),
        plan.hold_back_percent,
    )
    .map_err(|e| {
        if stop.load(Ordering::Relaxed) {
            Fail::Stopped
        } else {
            Fail::Failed(e)
        }
    })?;
    // (Its share of the speed given before it starts.)
    let _busy = member.busy();
    let started = r.call("sync/sync", &sync_params(plan, job, folder, stamp))?;
    let id = started["jobid"].as_u64().ok_or_else(|| {
        Fail::Failed(io::Error::other(format!(
            "rclone didn't start the copy: {started}"
        )))
    })?;
    let group = format!("job/{id}");
    // The largest file on its way at the last look.
    let mut flight: Option<InFlight> = None;
    loop {
        if !wait_unless_stopped(LOOK, stop) {
            let _ = r.call("job/stop", &json!({ "jobid": id }));
            return Err(Fail::Stopped);
        }
        // A folder on a share that dropped since the copy began: stopped at this look,
        // before more lands on the disk under it.
        if let Err(e) = plan.remote.mounted() {
            let _ = r.call("job/stop", &json!({ "jobid": id }));
            let _ = r.call("core/stats-delete", &json!({ "group": group }));
            return Err(Fail::Failed(e));
        }
        let s = r.call("job/status", &json!({ "jobid": id }))?;
        let finished = s["finished"] == true;
        if let Some((bytes, files, f)) = sent(r, &group, finished) {
            flight = f;
            let mut st = state.0.lock_ok();
            st.jobs[i].bytes = bytes;
            st.jobs[i].files = files;
        }
        if finished {
            let _ = r.call("core/stats-delete", &json!({ "group": group }));
            return if s["success"] == true {
                Ok(())
            } else {
                Err(Fail::Failed(io::Error::other(crate::rc::hidden(
                    s["error"].as_str().unwrap_or("failed"),
                ))))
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
            return Err(if out_of_hours {
                Fail::Hours(
                    flight
                        .map(|f| cut_warning(&f, plan, &member.limit()))
                        .unwrap_or_default(),
                )
            } else {
                Fail::Stopped
            });
        }
    }
}

/// Waits `d`, or until `stop` is set: whether the whole wait passed without a stop.
pub(crate) fn wait_unless_stopped(d: Duration, stop: &AtomicBool) -> bool {
    let end = Instant::now() + d;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(STOP_STEP));
    }
}

/// rclone's `sync/sync` of a job into its folder's `current`, what it replaces or removes
/// moved to `removed/STAMP` (`YYYY-MM-DD/HHMMSS`).
fn sync_params(plan: &Plan, job: &Job, folder: &str, stamp: &str) -> Value {
    let base = plan.job_path(folder);
    json!({
        "srcFs": job.source.to_string_lossy(),
        "dstFs": plan.remote.fs(&format!("{base}/current")),
        "_async": true,
        "_config": {"BackupDir": plan.remote.fs(&format!("{base}/removed/{stamp}"))},
        "_filter": {"ExcludeRule": job.exclude},
    })
}

/// What a copy (rclone's stats `group`) has sent so far: bytes, files whole
/// (`transfers`), and the largest file on its way. At its end, when rclone counted bytes
/// but no file, the files are counted from its list of finished transfers.
fn sent(r: &Rclone, group: &str, end: bool) -> Option<(u64, u64, Option<InFlight>)> {
    let s = r.call("core/stats", &json!({ "group": group })).ok()?;
    let (bytes, mut files) = stats_counts(&s);
    if end
        && files == 0
        && bytes > 0
        && let Ok(t) = r.call("core/transferred", &json!({ "group": group }))
    {
        files = transferred_files(&t);
    }
    Some((bytes, files, in_flight(&s)))
}

/// A file on its way: its name, size and the speed it goes at (bytes a second).
#[derive(Debug, Clone, PartialEq)]
struct InFlight {
    name: String,
    size: u64,
    speed: f64,
}

/// The largest file on its way, from rclone's `core/stats` answer (`transferring`, where
/// rclone gives each one's size and speed; the group's speed where a file has none).
fn in_flight(s: &Value) -> Option<InFlight> {
    let group_speed = s["speed"].as_f64().unwrap_or(0.0);
    s["transferring"]
        .as_array()?
        .iter()
        .filter_map(|t| {
            let size = t["size"].as_u64().filter(|n| *n > 0)?;
            let speed = [&t["speed"], &t["speedAvg"]]
                .into_iter()
                .filter_map(Value::as_f64)
                .find(|v| *v > 0.0)
                .unwrap_or(group_speed);
            Some(InFlight {
                name: t["name"].as_str().unwrap_or("").to_owned(),
                size,
                speed,
            })
        })
        .max_by_key(|f| f.size)
}

/// How long the plan's hours last, in seconds (the same hour from and to: all day).
fn hours_secs(from: u8, to: u8) -> u64 {
    if from == to {
        86_400
    } else {
        u64::from((to + 24 - from) % 24) * 3600
    }
}

/// `b` bytes as said to people: `300 MB`, `1.5 GB` (1024 to the next).
fn size_text(b: f64) -> String {
    let mut v = b.max(0.0);
    let mut unit = "B";
    for u in ["KB", "MB", "GB", "TB"] {
        if v < 1024.0 {
            break;
        }
        v /= 1024.0;
        unit = u;
    }
    if v < 10.0 && unit != "B" {
        format!("{v:.1} {unit}")
    } else {
        format!("{v:.0} {unit}")
    }
}

/// What a file cut off at the end of the hours leaves to be done about: rclone sends a
/// cut-off file again whole, so one larger than the hours hold at the speed it took (the
/// plan's cap `limit` now) never arrives.
fn cut_warning(f: &InFlight, plan: &Plan, limit: &str) -> String {
    let name = if f.name.is_empty() {
        String::new()
    } else {
        format!(" ({})", f.name)
    };
    let size = size_text(f.size as f64);
    let window = hours_secs(plan.from_hour, plan.to_hour) as f64;
    if f.speed > 0.0 && f.size as f64 > f.speed * window {
        let limit = limit.trim();
        if limit.is_empty() {
            format!(
                "a file of {size}{name} can't be sent within the hours at {}/s: widen the hours",
                size_text(f.speed)
            )
        } else {
            format!(
                "a file of {size}{name} can't be sent within the hours at {}/s (the cap {limit}): \
                 widen the hours or raise the cap",
                size_text(f.speed)
            )
        }
    } else {
        format!(
            "a file of {size}{name} was cut off at the end of the hours: it is sent again whole \
             next time"
        )
    }
}

/// Bytes and files sent, from rclone's `core/stats` answer.
fn stats_counts(s: &Value) -> (u64, u64) {
    (
        s["bytes"].as_u64().unwrap_or(0),
        s["transfers"].as_u64().unwrap_or(0),
    )
}

/// Files sent whole, from rclone's `core/transferred` answer: those transferred (not only
/// checked or deleted) without an error.
fn transferred_files(t: &Value) -> u64 {
    t["transferred"]
        .as_array()
        .map(|l| {
            l.iter()
                .filter(|x| {
                    x["checked"] != true
                        && x["error"].as_str().unwrap_or("").is_empty()
                        && matches!(x["what"].as_str(), None | Some("transferring"))
                })
                .count() as u64
        })
        .unwrap_or(0)
}

/// `removed` days older than the plan's days deleted from the remote; ended early when
/// the copy is being stopped (each purge may take a while).
fn prune(r: &Rclone, plan: &Plan, folder: &str, stop: &AtomicBool) {
    let base = plan.job_path(folder);
    // (Looked for first: rclone logs a list of a folder that isn't there as an error,
    // and `removed` is made only when a run first moves something there.)
    match r.call(
        "operations/stat",
        &json!({"fs": plan.remote.fs(&base), "remote": "removed",
            "opt": {"dirsOnly": true, "noMimeType": true, "noModTime": true}}),
    ) {
        Ok(v) if v["item"].is_null() => return,
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            idn_open_protocol::log::log(&format!("backup: {base}/removed: {e}"));
            return;
        }
    }
    let removed = format!("{base}/removed");
    let l = match r.call(
        "operations/list",
        &json!({"fs": plan.remote.fs(&removed), "remote": "",
            "opt": {"dirsOnly": true, "noMimeType": true, "noModTime": true}}),
    ) {
        Ok(l) => l,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => {
            idn_open_protocol::log::log(&format!("backup: {removed}: {e}"));
            return;
        }
    };
    let keep = idn_common::epoch::secs().saturating_sub(u64::from(plan.keep_days) * 86_400);
    for d in l["list"].as_array().into_iter().flatten() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(name) = d["Name"].as_str() else {
            continue;
        };
        if days_since_1970(name).is_some_and(|day| day * 86_400 < keep)
            && let Err(e) = r.call(
                "operations/purge",
                &json!({"fs": plan.remote.fs(&format!("{removed}/{name}")), "remote": ""}),
            )
        {
            idn_open_protocol::log::log(&format!("backup: {removed}/{name}: {e}"));
        }
    }
}

/// `YYYY-MM-DD` as days since 1970-01-01.
pub(crate) fn days_since_1970(s: &str) -> Option<u64> {
    let mut p = s.splitn(3, '-');
    let y: i64 = p.next()?.parse().ok()?;
    let m: i64 = p.next()?.parse().ok()?;
    let d: i64 = p.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || s.len() != 10 {
        return None;
    }
    u64::try_from(days_from_civil(y, m, d)).ok()
}

/// Days from 1970-01-01 to `y-m-d` (proleptic Gregorian; negative before).
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests;
