//! The nightly copy ([`Backup`]): some folders ([`Job`]) of one machine copied to a remote
//! ([`Plan`]) in the hours they may be ([`Plan::from_hour`]–[`Plan::to_hour`], local
//! time), at the speed the plan's location may take (shared with everything else that uses
//! it on the same machine, and changed as a copy runs), one after the other, each once a
//! night.
//!
//! In the remote, under the plan's folder, each job of each machine has a folder of its
//! own, `JOB/MACHINE` ([`Plan::machine`], made by [`machine_folder`]: the machine's name
//! and the start of its fingerprint), so machines never touch each other's copies, and two
//! jobs of one machine never share one ([`job_folders`]):
//! - `JOB/MACHINE/current/…`: the files as they are here, under their real names
//!   (readable without IDN);
//! - `JOB/MACHINE/removed/YYYY-MM-DD/HHMMSS/…`: the files deleted or replaced here by the
//!   run that began then, kept at least [`Plan::keep_days`] days from that run's end, as the
//!   runs of the copy count them ([`own::Ages`]), never by the folder's date and the clock of
//!   the day. Each run has a folder of its own, so a file removed twice in one day keeps both
//!   copies.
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
//! ([`Backup::run_now`]) is tried again once, or, when it is the location that fails, with
//! the same waits until it works or the next hours begin, whose own round goes on with it.
//! A "now" or [`Backup::wake`] tries at once what waits.
//!
//! What goes wrong with the place itself (out of reach, a refused sign-in, rclone that
//! doesn't start) is told to the location's health
//! ([`idn_storage::Storage::report_failed`]), once for all that use it; the job says so too
//! (`location_failed`).
//!
//! A run is held back (it fails, and the copy stays whole as it was) when the folder here
//! has no files while its copy has some, or, with a copy of [`HOLD_BACK_MIN_FILES`] files
//! or more, has none of those or lost more than [`Plan::hold_back_percent`] of them since:
//! a disk that isn't mounted leaves an empty folder in its place. Files a library has in its
//! bucket alone aren't counted as gone ([`LeftOut::in_bucket`]). A file
//! whose name a copy can't keep is passed over, the others copied, and named in the
//! job's `warning`.
//!
//! Every kind of remote is copied to in the same order ([`crate::own`]): a run stopped at
//! any point leaves each file's old or new version in `current`. A folder and an S3 store
//! are reached by IDN's own code (no rclone program is started or needed), every other kind
//! through rclone, one file a call.
//!
//! When each job was last copied whole, and for which night, is kept in the working folder
//! ([`Kept`]): a program started again in its hours doesn't copy again what this night has.
//! While a restore holds the copies ([`crate::gate`]) none runs: one under way ends, and is
//! due again after it.

use crate::folders::SITE_JOB;
use crate::gate::Gate;
use crate::own;
use crate::own::copies::Copies;
use crate::rules::Rules;
use crate::sources::unlisted;
use crate::{Location, Remote, Storage};
use idn_common::code::{Code, Refusal};
use idn_common::epoch::still_to_come;
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Entry, Place, told, trouble, wait_unless_stopped};
use idn_storage::Opened;
use serde_json::{Value, json};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often a running copy looks at its hours and at its share's mount.
const LOOK: Duration = Duration::from_secs(5);
/// How long the runner rests between looks at the clock.
const REST: Duration = Duration::from_secs(20);
/// A failed copy is tried again this long after its first failure…
pub const RETRY_FIRST: Duration = Duration::from_secs(60);
/// …the wait doubling after each, to at most this.
pub const RETRY_MOST: Duration = Duration::from_secs(15 * 60);
/// How many times a copy asked for now is tried again after failing by itself (not because of
/// its location: that is tried until it works).
const NOW_RETRIES: u32 = 1;
/// How often a copy waiting for the working folder ([`lock_work`]) or for a restore
/// ([`Gate`]) looks whether it is to end.
const WAIT_LOOK: Duration = Duration::from_millis(500);
/// How many jobs' last copies are remembered, at most (the oldest forgotten).
const KEPT_MOST: usize = 64;
/// How long a copy waits for the one before it to end before its jobs say so.
pub(crate) const OLD_LATE: Duration = Duration::from_secs(60);
/// A copy of fewer files than this is held back only when the folder here has no files at
/// all: in a folder of one or two files, each replaced under a new name, all of them are
/// gone at every run.
pub const HOLD_BACK_MIN_FILES: usize = 10;
pub use crate::rules::HOLD_BACK_PERCENT;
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
    /// The storage location the copies go to.
    pub location: Location,
    /// The folder in it everything goes under ("" its top).
    pub folder: String,
    /// This machine's folder under each job's ([`machine_folder`]): set by the Site
    /// Manager, which keeps one per machine.
    pub machine: String,
    pub jobs: Vec<Job>,
    /// Local hours it may run: from (0–23) to (0–23, not included); the same: all day.
    /// (The defaults and ranges of these and what follows: [`Rules`].)
    pub from_hour: u8,
    pub to_hour: u8,
    /// Days files deleted or replaced here are kept in the location's `removed`.
    pub keep_days: u32,
    /// A run is held back when more than this share (percent, 1–100) of the files a
    /// job's copy has are gone here at once, or all of them, the copy having
    /// [`HOLD_BACK_MIN_FILES`] or more; 0, or a smaller copy: only when the folder here has
    /// no files at all. [`HOLD_BACK_PERCENT`] when not set.
    pub hold_back_percent: u32,
    /// See [`Rules::leftover_hours`].
    pub leftover_hours: u32,
    /// The site whose plan it is, its id, on a machine that may be in one or another; ""
    /// none, or a program that has no such thing. What a restore still owes is kept for it
    /// ([`crate::restore::owed_file`]). Not sent.
    pub site: String,
}

impl Plan {
    /// Where and when, as sent to a machine ([`crate::LINK_CLOUD`]): the location by its id
    /// (a machine has the site's locations of its own), so no sign-in is in it; not the
    /// jobs, as each machine has its own.
    pub fn to_json(&self) -> Value {
        json!({"location": self.location.id, "folder": self.folder,
            "machine": self.machine, "from_hour": self.from_hour, "to_hour": self.to_hour,
            "keep_days": self.keep_days,
            "hold_back_percent": self.hold_back_percent,
            "leftover_hours": self.leftover_hours})
    }

    /// [`Plan::to_json`] with the location whole (`"at"`), its sign-in too: for a machine that
    /// doesn't have it in its list. Never kept, never shown.
    pub fn to_json_whole(&self) -> Value {
        let mut v = self.to_json();
        v["at"] = self.location.to_json();
        v
    }

    /// To `location` by `rules`, for the machine whose folder is `machine`, with no jobs.
    pub fn of(rules: &Rules, location: Location, machine: String) -> Plan {
        Plan {
            location,
            folder: rules.folder.clone(),
            machine,
            jobs: Vec::new(),
            from_hour: rules.from_hour,
            to_hour: rules.to_hour,
            keep_days: rules.keep_days,
            hold_back_percent: rules.hold_back_percent,
            leftover_hours: rules.leftover_hours,
            site: String::new(),
        }
    }

    /// From [`Plan::to_json`]'s form, with no jobs, its location looked up in `storage` (or as
    /// given whole, [`Plan::to_json_whole`]).
    pub fn from_json(v: &Value, storage: &Storage) -> Result<Plan, Refusal> {
        let (rules, machine) = Plan::read(v)?;
        let location = match &v["at"] {
            Value::Null => {
                let id = v["location"].as_str().unwrap_or("");
                if storage.locations().listed(id).is_none() {
                    return Err(
                        Code::NotFound.why(format!("location: {id} isn't on this machine yet"))
                    );
                }
                let found = storage.locations().get(id);
                found.map_err(|e| idn_storage::code_of(&e).why(format!("location: {e}")))?
            }
            whole => Location::from_json(whole).map_err(|e| format!("location: {e}"))?,
        };
        Ok(Plan::of(&rules, location, machine))
    }

    /// Whether `v` is [`Plan::to_json`]'s form, whether its location is known here or not (it
    /// may come later than the plan).
    pub fn check_json(v: &Value) -> Result<(), String> {
        Plan::read(v)?;
        match v["location"].as_str() {
            Some(id) if !id.is_empty() => Ok(()),
            _ => Err("location: a storage location's id".into()),
        }
    }

    fn read(v: &Value) -> Result<(Rules, String), String> {
        // (No folder said: the location's top.)
        let mut rules = Rules {
            folder: String::new(),
            ..Default::default()
        };
        rules.change(v)?;
        let machine = v["machine"].as_str().unwrap_or("").to_owned();
        if !folder_name_ok(&machine) {
            return Err("machine: this machine's folder's name (a plain name)".into());
        }
        Ok((rules, machine))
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
        let rules = Rules {
            folder: String::new(),
            ..Default::default()
        };
        let nowhere = Remote::Folder {
            path: String::new(),
            mount: None,
            create: false,
        };
        Plan::of(&rules, unlisted(nowhere, ""), String::new())
    }
}

/// What a running copy ([`Backup`]) is started from, for telling whether a changed plan
/// needs a new one: the plan and its jobs, with what its location is and how it is signed in
/// to, but not the location's name or its limit, which a running copy takes as it changes (a
/// file under way too, where a new copy would send it again whole). A hash of all that: no
/// sign-in is in it.
pub fn start_key(plan: &Plan) -> String {
    let at = plan.location.remote.to_json();
    let all = format!("{:?}", (plan.to_json(), at, &plan.jobs, &plan.site));
    idn_open_protocol::hash::sha256_hex(all.as_bytes())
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

/// The jobs' folders' names, in their order: each job's name made safe for a folder (a
/// Windows device's, which a Windows share can't make, with `_` before it: `_CON`); one
/// that would meet an earlier one (letter case aside: some remotes don't tell them apart)
/// gets ` (2)`, ` (3)`…
pub fn job_folders(jobs: &[Job]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(jobs.len());
    for j in jobs {
        let mut base = clean(&j.name, NAME_MOST);
        if base.is_empty() {
            base = "job".into();
        }
        if idn_common::fsutil::windows_device(base.split('.').next().unwrap_or(&base)) {
            base.insert(0, '_');
        }
        let name = idn_common::fsutil::free_folder_name(&base, |f| {
            out.iter().any(|o| o.eq_ignore_ascii_case(f))
        });
        out.push(name);
    }
    out
}

/// The wait before trying a failed copy again, after its `tries`th failure (1 the first):
/// [`RETRY_FIRST`], doubled each time, at most [`RETRY_MOST`].
pub fn retry_wait(tries: u32) -> Duration {
    idn_common::backoff::after(RETRY_FIRST, RETRY_MOST, tries)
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

/// What one run of a job leaves out beside the job's own rules ([`BeforeRun`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeftOut {
    /// The rules to add, as [`Job::exclude`]'s.
    pub rules: Vec<String>,
    /// What of it is to be done about, for the job's [`JobState::warning`] ("" nothing).
    pub warning: String,
    /// The files gone from the job's folder on purpose, each as it was there (a library's that
    /// are in its bucket alone): they leave the copy, and the run isn't held back for them.
    pub in_bucket: Vec<Entry>,
}

/// What a program does before each job's run (the readable index of a library): what to leave
/// out of that run alone, beside the job's own (a library's recordings being made: copied
/// whole by a later run). An error: the job isn't run, and fails with it.
pub type BeforeRun = Arc<dyn Fn(&Job) -> io::Result<LeftOut> + Send + Sync>;

/// How one folder's copy is doing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobState {
    pub name: String,
    /// Where its copy is in the remote, from the remote's top ([`Plan::job_path`]).
    pub folder: String,
    /// It is tried now, from the look at its location on. (Said as not running while
    /// [`JobState::held`]: it is ending.)
    pub running: bool,
    /// A restore stopped its copy under way: it goes on once the restore has ended.
    pub held: bool,
    /// The last whole copy (Unix seconds; 0 none yet).
    pub last_ok: u64,
    /// Why the last one failed or stopped ("" it didn't).
    pub last_error: String,
    /// When the last run failed (Unix seconds; 0: it didn't: it finished, was stopped,
    /// or was cut off by the end of its hours), with `last_error` saying why.
    pub failed_at: u64,
    /// That failure is the location's own (out of reach, a refused sign-in): its health tells
    /// of it.
    pub location_failed: bool,
    /// The copy running now, or the last: bytes and files sent.
    pub bytes: u64,
    pub files: u64,
    /// Files renamed here that the store copied itself in it, and their bytes, which weren't
    /// sent.
    pub copied: u64,
    pub copied_bytes: u64,
    /// When it is tried again after failing (Unix seconds; 0 not waiting).
    pub retry_at: u64,
    /// What the last run that finished, or ended at the end of its hours, leaves to be
    /// done about ("" nothing): files passed over because a copy can't keep their names, or
    /// holds another whose name differs only in its letters' case (named), files a restore
    /// still owes ([`crate::restore::owed_rules`]), a folder still
    /// under its old name there for such a change, a file cut off by the hours, too large for
    /// them at the speed it took.
    pub warning: String,
    /// The last run was stopped by the end of its hours: the next round takes it after
    /// the others.
    pub cut_off: bool,
    /// The night it was last done (`YYYY-MM-DD` of the hours' start), and the last "now".
    /// Apart: a copy asked for now after the night's doesn't have the night run again.
    done_night: String,
    done_now: String,
    /// The round (night or "now") its tries count for, and how many failed.
    round: String,
    tries: u32,
    /// Those of them that weren't the location's.
    faults: u32,
    /// When it may be tried again.
    retry: Option<Instant>,
    /// How old what it set aside is.
    ages: own::Ages,
}

impl JobState {
    /// Done for the round `key` (a "now", or a night).
    fn done(&mut self, key: &str, now_round: bool) {
        let at = if now_round {
            &mut self.done_now
        } else {
            &mut self.done_night
        };
        key.clone_into(at);
    }

    fn is_done(&self, key: &str) -> bool {
        self.done_night == key || self.done_now == key
    }
}

#[derive(Debug, Default)]
struct State {
    jobs: Vec<JobState>,
    /// "Now"s asked for, counted.
    now_seq: u64,
    /// Wake-ups (a "now", [`Backup::wake`]), counted: what waits is tried at once.
    signal: u64,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

/// The nightly copy, running on its own thread until dropped.
pub struct Backup {
    state: Shared,
    gate: Arc<Gate>,
    machine: String,
    location: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The copy before it, while its thread waits for that one's end.
    behind: Behind,
}

/// A copy that couldn't be started ([`Backup::start_after`]).
#[derive(Debug)]
pub(crate) struct NotStarted {
    pub(crate) why: io::Error,
    /// The copy it was to replace, still ending.
    pub(crate) after: Option<Stopping>,
}

impl Backup {
    /// Starts copying by `plan`, its files in `work`, its location opened by `storage`, alone:
    /// nothing done before a job, no restore to make way for. An error: the system has no
    /// thread for it.
    pub fn start(work: PathBuf, plan: Plan, storage: Arc<Storage>) -> io::Result<Backup> {
        let before: BeforeRun = Arc::new(|_: &Job| Ok(LeftOut::default()));
        Backup::start_after(None, work, plan, before, storage, Arc::default()).map_err(|n| n.why)
    }

    /// Starts copying by `plan` once `after` (the copy it replaces, being stopped:
    /// [`Backup::stop_soon`]) has ended, waited for on the new copy's own thread: the
    /// caller never waits, and only one copy at a time works in `work`. `before` is done
    /// before each job's run; the plan's location is opened by `storage`, and the copy goes
    /// at its speed there (a change holds as it runs), never while `gate` is held. One that
    /// waits long for `after` says so in its jobs; told to stop meanwhile it ends, and what it
    /// waited for is waited for by whoever waits for it ([`Stopping`]).
    pub(crate) fn start_after(
        after: Option<Stopping>,
        work: PathBuf,
        plan: Plan,
        before: BeforeRun,
        storage: Arc<Storage>,
        gate: Arc<Gate>,
    ) -> Result<Backup, NotStarted> {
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
        // (Said from the start; read again once the copy before this one has ended.)
        Kept::load(&work)
            .unwrap_or_default()
            .give(&plan, &mut state.0.lock_ok().jobs);
        let stop = Arc::new(AtomicBool::new(false));
        let (machine, location) = (plan.machine.clone(), plan.location.id.clone());
        let behind: Behind = Arc::new(Mutex::new(after));
        let thread = {
            let (state, stop, gate) = (state.clone(), stop.clone(), gate.clone());
            let behind = behind.clone();
            std::thread::Builder::new()
                .name("idn-backup".into())
                .spawn(move || {
                    if !wait_behind(&behind, &state, &stop, OLD_LATE) {
                        return;
                    }
                    let Some(_mine) = lock_work(&work, &stop) else {
                        return;
                    };
                    Kept::load(&work)
                        .unwrap_or_default()
                        .give(&plan, &mut state.0.lock_ok().jobs);
                    let ran = catch_unwind(AssertUnwindSafe(|| {
                        run(
                            &work, &plan, &folders, &before, &state, &stop, &storage, &gate,
                        );
                    }));
                    if ran.is_err() {
                        broke_off(&state);
                    }
                })
        };
        match thread {
            Ok(thread) => Ok(Backup {
                state,
                gate,
                machine,
                location,
                stop,
                thread: Some(thread),
                behind,
            }),
            Err(why) => Err(NotStarted {
                why,
                after: behind.lock_ok().take(),
            }),
        }
    }

    /// Whether its thread ended though nothing told it to: it copies nothing any more.
    pub(crate) fn is_dead(&self) -> bool {
        !self.stop.load(Ordering::Relaxed) && self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Whether one of its jobs is copied to the folder `base` of the location `location`.
    pub(crate) fn copies_to(&self, location: &str, base: &str) -> bool {
        self.location == location && self.state.0.lock_ok().jobs.iter().any(|j| j.folder == base)
    }

    /// Told to stop, not waited for: its thread ends at its next look (a call to rclone
    /// under way ends first), letting go of what it opened. What it gives back is waited for by
    /// the next copy in the same folder ([`Backup::start_after`]), or by a stop that must
    /// end ([`Stopping::wait_for`]).
    pub fn stop_soon(mut self) -> Stopping {
        self.tell_stop();
        Stopping {
            thread: self.thread.take(),
            behind: self.behind.clone(),
        }
    }

    /// Its thread told to stop: one that rests is woken, and one about to rest sees it
    /// ([`rest`] looks under the same lock).
    fn tell_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        drop(self.state.0.lock_ok());
        self.state.1.notify_all();
    }

    /// Copies now, outside its hours too (once; tried again while the location fails, until
    /// the next hours begin), trying at once what waits.
    pub fn run_now(&self) {
        let mut st = self.state.0.lock_ok();
        st.now_seq += 1;
        st.signal += 1;
        drop(st);
        self.state.1.notify_all();
    }

    /// Tries at once what waits: a copy to try again.
    pub fn wake(&self) {
        self.state.0.lock_ok().signal += 1;
        self.state.1.notify_all();
    }

    /// How it is doing: `{"location" (its id), "machine", "jobs": [{"name", "folder",
    /// "running", "held", "last_ok", "last_error", "location_failed", "failed_at", "bytes",
    /// "files", "copied", "copied_bytes", "retry_at", "warning"}]}` (`held`: a restore stopped
    /// its copy under way, which goes on after it; `running` is false then. `copied`: files
    /// renamed here that the store copied itself, not in `files` nor `bytes`. `location_failed`: the last failure is the
    /// location's, which its health tells of; `retry_at`: 0 once that time has come).
    pub fn status(&self) -> Value {
        let held = self.gate.held();
        let st = self.state.0.lock_ok();
        json!({
            "location": self.location,
            "machine": self.machine,
            "jobs": st.jobs.iter().map(|j| json!({"name": j.name, "folder": j.folder,
                "running": j.running && !held, "held": held && (j.running || j.held),
                "last_ok": j.last_ok, "last_error": j.last_error,
                "location_failed": j.location_failed,
                "failed_at": j.failed_at, "bytes": j.bytes, "files": j.files,
                "copied": j.copied, "copied_bytes": j.copied_bytes,
                "retry_at": still_to_come(j.retry_at).unwrap_or(0), "warning": j.warning}))
                .collect::<Vec<_>>(),
        })
    }
}

impl Drop for Backup {
    fn drop(&mut self) {
        self.tell_stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A copy told to stop ([`Backup::stop_soon`]), still ending, with the one before it that it
/// waited for itself. Dropped, they end by themselves.
#[derive(Debug)]
pub struct Stopping {
    thread: Option<std::thread::JoinHandle<()>>,
    behind: Behind,
}

/// The copy another one waits for.
type Behind = Arc<Mutex<Option<Stopping>>>;

impl Stopping {
    /// Waits up to `most` for its end, and for that of the one it waited for: `None` once
    /// ended, else what is still ending.
    pub fn wait_for(mut self, most: Duration) -> Option<Stopping> {
        let end = Instant::now() + most;
        loop {
            if self.thread.as_ref().is_none_or(|t| t.is_finished()) {
                if let Some(t) = self.thread.take() {
                    let _ = t.join();
                }
                let before = self.behind.lock_ok().take();
                self = before?;
                continue;
            }
            if Instant::now() >= end {
                return Some(self);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// What a job says while the copy before it doesn't end.
const OLD_HANGS: &str = "the copy before this one doesn't end (its folder or its location \
     doesn't answer): this one begins when it has";

/// The copy in `behind` waited for: `false` once `stop` is set, what still ends left there for
/// the next to wait for. After `late` each job of `state` says that it waits, until it needn't
/// any more. (A copy hung on a share that doesn't answer held up the next one with nothing
/// said, and one that was told to stop meanwhile didn't see it.)
fn wait_behind(behind: &Behind, state: &Shared, stop: &AtomicBool, late: Duration) -> bool {
    let began = Instant::now();
    let mut said = false;
    loop {
        let old = behind.lock_ok().take();
        let Some(old) = old else {
            break;
        };
        let left = old.wait_for(WAIT_LOOK);
        let ended = left.is_none();
        *behind.lock_ok() = left;
        if ended {
            break;
        }
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        if !said && began.elapsed() >= late {
            said = true;
            idn_open_protocol::log::log(&format!("backup: {OLD_HANGS}"));
            let at = idn_common::epoch::secs();
            for js in &mut state.0.lock_ok().jobs {
                js.last_error = OLD_HANGS.to_owned();
                js.failed_at = at;
            }
        }
    }
    if said {
        for js in &mut state.0.lock_ok().jobs {
            js.last_error.clear();
            js.failed_at = 0;
        }
    }
    true
}

/// The copy ended by a fault of its own: said in each job, none of which runs now.
fn broke_off(state: &Shared) {
    let why = "the copy broke off by a fault in the program: it is started again";
    idn_open_protocol::log::log(&format!("backup: {why}"));
    let at = idn_common::epoch::secs();
    for js in &mut state.0.lock_ok().jobs {
        js.running = false;
        js.held = false;
        js.last_error = why.to_owned();
        js.failed_at = at;
    }
}

/// The working folder `work` taken for one copy at a time, whoever runs the other (this
/// program started again in the same process while its last copy still ends): waited for
/// until `stop`, then `None`. Where a file can't be locked the copy goes on without.
fn lock_work(work: &Path, stop: &AtomicBool) -> Option<Option<std::fs::File>> {
    let open = || {
        std::fs::create_dir_all(work)?;
        std::fs::File::create(work.join(".lock"))
    };
    let Ok(file) = open() else {
        return Some(None);
    };
    loop {
        match file.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {
                if !wait_unless_stopped(WAIT_LOOK, stop) {
                    return None;
                }
            }
            _ => return Some(Some(file)),
        }
    }
}

/// When each job was last copied whole, by where its copy is: `done.json` in the working
/// folder, `{ID: {"last_ok", "night", "source", "cut_off", "removed"}}`, `removed` how old what
/// it set aside is ([`own::Ages`]).
#[derive(Default)]
struct Kept(serde_json::Map<String, Value>);

impl Kept {
    fn file(work: &Path) -> PathBuf {
        work.join("done.json")
    }

    /// The error: the file can't be read now (said once).
    fn load(work: &Path) -> Result<Kept, idn_common::code::Refusal> {
        let kept = idn_common::fsutil::read_or_busy(
            &Kept::file(work),
            |e| idn_open_protocol::log::log(&format!("backup: when each was copied: {e}")),
            |b| serde_json::from_slice(b).ok(),
        )?;
        Ok(Kept(kept.unwrap_or_default()))
    }

    /// What is known of `plan`'s jobs put into their states.
    fn give(&self, plan: &Plan, jobs: &mut [JobState]) {
        for (js, job) in jobs.iter_mut().zip(&plan.jobs) {
            let Some(k) = self.0.get(&copy_id(&plan.location.remote, &js.folder)) else {
                continue;
            };
            js.last_ok = k["last_ok"].as_u64().unwrap_or(0);
            js.cut_off = k["cut_off"] == true;
            js.ages = own::Ages::read(&k["removed"]);
            // (Another folder here under the same name: this night doesn't have it.)
            if k["source"] == json!(job.source.to_string_lossy()) {
                js.done_night = k["night"].as_str().unwrap_or("").to_owned();
            }
        }
    }

    /// The end of a job's run kept in `work`: finished, or stopped by the end of its hours.
    /// (Not while the file can't be read: the other jobs' would be lost. This one is only
    /// looked through again after a restart.)
    fn keep(work: &Path, plan: &Plan, job: &Job, js: &JobState) {
        let Ok(mut kept) = Kept::load(work) else {
            return;
        };
        let entry = json!({"last_ok": js.last_ok, "night": js.done_night,
            "source": job.source.to_string_lossy(), "cut_off": js.cut_off,
            "removed": js.ages.json()});
        kept.0
            .insert(copy_id(&plan.location.remote, &js.folder), entry);
        while kept.0.len() > KEPT_MOST {
            let oldest = kept
                .0
                .iter()
                .min_by_key(|(_, k)| k["last_ok"].as_u64())
                .map(|(id, _)| id.clone());
            kept.0.remove(&oldest.unwrap_or_default());
        }
        let text = Value::Object(kept.0).to_string();
        if let Err(e) = idn_common::fsutil::write_private(&Kept::file(work), text.as_bytes()) {
            idn_open_protocol::log::log(&format!(
                "backup: {}: when it was copied isn't kept: {e}",
                js.name
            ));
        }
    }
}

/// The night now belongs to, if now is in the hours `from`–`to`: the date the hours
/// began (`YYYY-MM-DD`).
fn night(from: u8, to: u8, now: &idn_open_protocol::localtime::LocalTime) -> Option<String> {
    let h = now.hour;
    if from == to {
        return Some(now.date());
    }
    if from < to {
        return (from..to).contains(&h).then(|| now.date());
    }
    // (Hours across midnight: after midnight, the night began yesterday.)
    if h >= from {
        Some(now.date())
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
    /// A restore holds the copies: due again after it.
    Held,
    /// It failed: tried again ([`failed`]).
    Failed(io::Error),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Fail {
        Fail::Failed(e)
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    work: &Path,
    plan: &Plan,
    folders: &[String],
    before: &BeforeRun,
    state: &Shared,
    stop: &Arc<AtomicBool>,
    storage: &Arc<Storage>,
    gate: &Arc<Gate>,
) {
    let at = plan.location.id.as_str();
    // The location, opened for a round.
    let mut held: Option<Opened> = None;
    // What its store copies itself, for a round.
    let mut copies: Option<Copies> = None;
    // It couldn't be reached when last tried, and its health was told so.
    let mut out_of_reach = false;
    // A "now" under way: its own round of the jobs.
    let mut now_round: Option<String> = None;
    // The night it was when that was asked for, if inside the hours.
    let mut asked_in: Option<String> = None;
    // The next try, as the location's health was told.
    let mut said: Option<u64> = None;
    // (From 0, as the state starts: a "now" asked before this thread began is seen.)
    let (mut now_seen, mut signal_seen) = (0u64, 0u64);
    // Each job's last run's `removed` folder: the next never the same.
    let mut stamps: Vec<String> = vec![String::new(); plan.jobs.len()];
    // The round the remote was last found reachable in (looked at once a round).
    let mut remote_ok: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        if gate.held() {
            held = None;
            // (When it goes on is the restore's to say.)
            say_retry(storage, at, &mut said, None);
            gate.wait_free(WAIT_LOOK);
            continue;
        }
        let now = idn_open_protocol::localtime::now();
        let tonight = night(plan.from_hour, plan.to_hour, &now);
        {
            let mut st = state.0.lock_ok();
            // (Nothing runs between two tries, however the last one ended.)
            for js in &mut st.jobs {
                js.running = false;
            }
            if st.signal != signal_seen {
                signal_seen = st.signal;
                for js in &mut st.jobs {
                    js.retry = None;
                    js.retry_at = 0;
                }
            }
            if st.now_seq != now_seen {
                now_seen = st.now_seq;
                now_round = Some(format!("now-{}-{now_seen}", idn_common::epoch::secs()));
                asked_in.clone_from(&tonight);
            }
        }
        let key = now_round
            .clone()
            .or_else(|| tonight.clone())
            .unwrap_or_default();
        // The next job to copy, and the soonest a failed one may be tried again.
        let (due, waiting, next) = {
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
                        js.faults = 0;
                        js.retry = None;
                        js.retry_at = 0;
                    }
                    if js.is_done(&key) {
                        continue;
                    }
                    match js.retry {
                        Some(t) if t > Instant::now() => {
                            waiting = Some(waiting.map_or(t, |w| w.min(t)));
                        }
                        _ => {
                            due = due.or(Some(i));
                            js.retry_at = 0;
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
            (due, waiting, soonest(&st.jobs))
        };
        // (None while a try is due or runs, and once nothing waits any more.)
        say_retry(storage, at, &mut said, next);
        let Some(i) = due else {
            if let Some(t) = waiting {
                if now_round.is_some() && hours_began(tonight.as_deref(), asked_in.as_deref()) {
                    // (The night's round goes on with it, and with the jobs that wait for it.)
                    now_round = None;
                    continue;
                }
                // (A failed job waits to be tried again.)
                let d = t.saturating_duration_since(Instant::now()).min(REST);
                rest(state, d, now_seen, signal_seen, stop);
                continue;
            }
            // Nothing to do: the round is over, the place let go of until the next.
            held = None;
            if now_round.take().is_none() {
                rest(state, REST, now_seen, signal_seen, stop);
            }
            continue;
        };
        // (Looked at before the location is opened: nothing is made in it.)
        if let Err(e) = crate::nested::check(plan, &plan.jobs[i].source) {
            let still = night(
                plan.from_hour,
                plan.to_hour,
                &idn_open_protocol::localtime::now(),
            );
            failed(
                &mut state.0.lock_ok().jobs[i],
                &plan.location.remote.hide(&e.text),
                false,
                now_round.is_some(),
                still.as_deref(),
                &key,
            );
            continue;
        }
        // (The try begins here: a location that is away takes a while to say so.)
        {
            let mut st = state.0.lock_ok();
            let js = &mut st.jobs[i];
            js.running = true;
            js.bytes = 0;
            js.files = 0;
            js.copied = 0;
            js.copied_bytes = 0;
        }
        // The location opened, and looked at once a round before any job: a refused sign-in
        // said as it is, not as whatever each copy would make of it.
        let looked = remote_ok.as_deref() == Some(key.as_str());
        let mut there = Ok(());
        if held.is_none() {
            match storage.open_location(&plan.location, "", stop.clone()) {
                Ok(o) => held = Some(o),
                Err(e) => there = Err(e),
            }
        }
        if let Some(o) = held.as_ref().filter(|_| !looked) {
            there = o.reach(plan.folder.trim_matches('/'));
        }
        if let Err(e) = there {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            // (Opened again the next time: an rclone that ended is started then.)
            held = None;
            out_of_reach = true;
            storage.report_failed(at, &e);
            let why = plan.location.remote.hide(&format!("the location: {e}"));
            let still = night(
                plan.from_hour,
                plan.to_hour,
                &idn_open_protocol::localtime::now(),
            );
            let mut st = state.0.lock_ok();
            st.jobs[i].running = false;
            let due_now =
                |j: &JobState| !j.is_done(&key) && j.retry.is_none_or(|t| t <= Instant::now());
            for js in st.jobs.iter_mut().filter(|j| due_now(j)) {
                failed(js, &why, true, now_round.is_some(), still.as_deref(), &key);
            }
            said = soonest(&st.jobs);
            storage.retry_at(at, said);
            continue;
        }
        let Some(place) = held.as_ref() else {
            continue;
        };
        if !looked {
            remote_ok = Some(key.clone());
            copies = Copies::of(&plan.location.remote);
            // (Not said to work after a failed job before one succeeded: a place that can be
            // read but not written to would come and go at every try.)
            if std::mem::take(&mut out_of_reach) {
                storage.report_ok(at);
            }
            clear_leftovers(place, plan, folders, stop, gate);
        }
        // (Until the copy and its tidying end: no restore begins meanwhile.)
        let Some(copying) = gate.copy() else {
            continue;
        };
        // (This run's own rules beside the job's; never run without them.)
        let mut job = plan.jobs[i].clone();
        let mut in_bucket = Vec::new();
        let ready = (**before)(&job).map(|left| {
            job.exclude.extend(left.rules);
            in_bucket = left.in_bucket;
            left.warning
        });
        let job = &job;
        let stamp = {
            let t = idn_open_protocol::localtime::now();
            let base = format!("{}/{:02}{:02}{:02}", t.date(), t.hour, t.minute, t.second);
            let mut s = base.clone();
            let mut n = 2;
            while s == stamps[i] || stamps[i].starts_with(&format!("{s}-")) {
                s = format!("{base}-{n}");
                n += 1;
            }
            stamps[i] = s.clone();
            s
        };
        {
            // (Kept before the first file goes there: a run cut off by the program's end has
            // put some in too.)
            let mut st = state.0.lock_ok();
            let js = &mut st.jobs[i];
            if js.ages.written(stamp.split('/').next().unwrap_or_default()) {
                Kept::keep(work, plan, job, js);
            }
        }
        let result = ready.map_err(Fail::Failed).and_then(|left_out| {
            let _busy = place.sending();
            let copied = copy(
                &**place,
                copies.as_ref(),
                place.limiter(),
                &|| storage.speed_of(at).limit(),
                work,
                plan,
                job,
                in_bucket,
                &folders[i],
                &stamp,
                state,
                i,
                stop,
                now_round.is_some(),
                gate,
            );
            match copied {
                Ok(warning) => Ok(both(left_out, warning)),
                Err(Fail::Hours(warning)) => Err(Fail::Hours(both(left_out, warning))),
                other => other,
            }
        });
        let ok = result.is_ok();
        // Whether what failed is the location: told to its health, not found again in every
        // job.
        let blamed = match &result {
            Ok(_) => {
                storage.report_ok(at);
                None
            }
            Err(Fail::Failed(e)) => match place.reach("") {
                Err(gone) => {
                    out_of_reach = true;
                    Some(gone)
                }
                Ok(()) => crate::restore::place_failed(e).then(|| told(trouble(e), e.to_string())),
            },
            Err(_) => None,
        };
        if let Some(e) = &blamed {
            storage.report_failed(at, e);
        }
        let still = night(
            plan.from_hour,
            plan.to_hour,
            &idn_open_protocol::localtime::now(),
        );
        let mut st = state.0.lock_ok();
        let js = &mut st.jobs[i];
        js.running = false;
        js.held = matches!(result, Err(Fail::Held));
        match result {
            Ok(warning) => {
                js.last_ok = idn_common::epoch::secs();
                js.location_failed = false;
                js.last_error.clear();
                js.failed_at = 0;
                if !warning.is_empty() {
                    idn_open_protocol::log::log(&format!("backup: {}: {warning}", job.name));
                }
                js.warning = warning;
                js.cut_off = false;
                js.done(&key, now_round.is_some());
                js.retry = None;
                js.retry_at = 0;
                Kept::keep(work, plan, job, js);
            }
            Err(Fail::Hours(warning)) => {
                js.last_error = "stopped at the end of its hours: goes on the next night".into();
                js.location_failed = false;
                js.failed_at = 0;
                if !warning.is_empty() {
                    idn_open_protocol::log::log(&format!("backup: {}: {warning}", job.name));
                }
                js.warning = warning;
                js.cut_off = true;
                js.done(&key, now_round.is_some());
                Kept::keep(work, plan, job, js);
            }
            Err(Fail::Stopped) => {
                js.last_error = "stopped".into();
            }
            // (Not a failure, nor a try: it goes on after the restore.)
            Err(Fail::Held) => {}
            Err(Fail::Failed(e)) => {
                failed(
                    js,
                    &plan.location.remote.hide(&e.to_string()),
                    blamed.is_some(),
                    now_round.is_some(),
                    still.as_deref(),
                    &key,
                );
            }
        }
        if blamed.is_some() {
            said = soonest(&st.jobs);
            storage.retry_at(at, said);
        }
        drop(st);
        if ok && !stop.load(Ordering::Relaxed) {
            // `removed` days older than the plan's days deleted.
            let mut ages = state.0.lock_ok().jobs[i].ages.clone();
            if !ages.run_ended(idn_common::epoch::secs()) {
                idn_open_protocol::log::log(&format!(
                    "backup: {}: this machine's clock is before the last good copy, or more than \
                     {} days after it: the time between doesn't count for how long deleted and \
                     replaced files are kept in the copy",
                    job.name,
                    own::ages::GAP_MOST_S / 86_400
                ));
            }
            own::prune(
                &**place,
                &plan.job_path(&folders[i]),
                &mut ages,
                plan.keep_days,
                &|| stop.load(Ordering::Relaxed) || gate.held(),
            );
            let mut st = state.0.lock_ok();
            st.jobs[i].ages = ages;
            Kept::keep(work, plan, job, &st.jobs[i]);
        } else if !ok {
            // (Opened again for the next: an rclone that ended for good is started then.)
            held = None;
            if blamed.is_some() {
                remote_ok = None;
            }
        }
        drop(copying);
    }
    // (Nothing is tried again by a copy that ended.)
    say_retry(storage, at, &mut said, None);
}

/// Two warnings of one run as one ("" none).
fn both(a: String, b: String) -> String {
    match (a.is_empty(), b.is_empty()) {
        (_, true) => a,
        (true, _) => b,
        _ => format!("{a}; {b}"),
    }
}

/// When the first of `jobs` that waits for the location is tried again (Unix seconds; never
/// one that has passed).
fn soonest(jobs: &[JobState]) -> Option<u64> {
    let now = idn_common::epoch::secs();
    jobs.iter()
        .filter(|j| j.location_failed)
        .map(|j| j.retry_at)
        .filter(|t| *t > now)
        .min()
}

/// The next try told to the health of the location `at` where it changed from the one `said`:
/// only while the location fails, and never over what another feature said. (For every feature
/// that tries a location again by itself.)
pub fn say_retry(storage: &Storage, at: &str, said: &mut Option<u64>, next: Option<u64>) {
    if *said == next {
        return;
    }
    let h = storage.health(at);
    if h.state.is_bad() && h.next_retry == *said {
        storage.retry_at(at, next);
    }
    *said = next;
}

/// Whether hours began since a "now" was asked for: `tonight` the night it is, `asked_in` the
/// one it was then (`None`: outside the hours).
fn hours_began(tonight: Option<&str>, asked_in: Option<&str>) -> bool {
    tonight.is_some() && tonight != asked_in
}

/// What runs cut short left half sent in the location removed, once old enough
/// ([`own::clear_leftovers`]); a failure is logged, never the copies'. Where rclone does the
/// work, a look at every machine's copy is a listing of all its files: only the machine that
/// copies the site's backups makes it, for the copies of the others (one that is gone clears
/// its own no more), and each machine's next run clears its own.
fn clear_leftovers(
    place: &Opened,
    plan: &Plan,
    folders: &[String],
    stop: &AtomicBool,
    gate: &Gate,
) {
    let by_rclone = !matches!(plan.location.remote.kind(), "folder" | "s3");
    if by_rclone && !plan.jobs.iter().any(|j| j.name == SITE_JOB) {
        return;
    }
    let own: Vec<String> = folders.iter().map(|f| plan.job_path(f)).collect();
    let hours = u64::from(plan.leftover_hours);
    let cleared = own::clear_leftovers(
        &**place,
        plan.folder.trim_matches('/'),
        &own,
        by_rclone,
        idn_common::epoch::secs().saturating_sub(hours * 3600),
        &|| stop.load(Ordering::Relaxed) || gate.held(),
    );
    match cleared {
        Ok(0) => {}
        Ok(n) => idn_open_protocol::log::log(&format!(
            "backup: {n} half-sent files of runs cut short removed from the location"
        )),
        Err(e) => idn_open_protocol::log::log(&format!(
            "backup: half-sent files in the location: {}",
            plan.location.remote.hide(&e.to_string())
        )),
    }
}

/// Where what was sent for the copy at `base` of `remote` is remembered between runs
/// ([`own::Sent`]), in `work`.
fn sent_file(work: &Path, remote: &Remote, base: &str) -> PathBuf {
    work.join("sent")
        .join(format!("{}.json", copy_id(remote, base)))
}

/// The copy at `base` of `remote`, told apart from every other (no sign-in in it): by what
/// the place is, not by the location's id or name, so the same place entered again goes on
/// with what is remembered of it.
fn copy_id(remote: &Remote, base: &str) -> String {
    let id =
        idn_open_protocol::hash::sha256_hex(format!("{}\n{base}", remote.public_json()).as_bytes());
    id[..32].to_owned()
}

/// The folder to copy, if it is there and can be read: said here, before anything is
/// asked of the remote.
fn readable(dir: &Path) -> Result<(), Fail> {
    match std::fs::read_dir(dir) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Fail::Failed(io::Error::new(
            e.kind(),
            format!("{} isn't there", dir.display()),
        ))),
        Err(e) => Err(Fail::Failed(io::Error::new(
            e.kind(),
            format!("{} can't be read: {e}", dir.display()),
        ))),
    }
}

/// One folder copied ([`own::sync`]), until done, failed, stopped or out of its hours.
/// `in_bucket`: see [`LeftOut::in_bucket`]. `copies`: what its store copies itself. `cap`: the
/// location's limit now, for people. What it passed over is the warning it ends with ("" nothing).
#[allow(clippy::too_many_arguments)]
fn copy(
    place: &dyn Place,
    copies: Option<&Copies>,
    limit: &own::Limiter,
    cap: &dyn Fn() -> String,
    work: &Path,
    plan: &Plan,
    job: &Job,
    in_bucket: Vec<Entry>,
    folder: &str,
    stamp: &str,
    state: &Shared,
    i: usize,
    stop: &AtomicBool,
    run_now: bool,
    gate: &Gate,
) -> Result<String, Fail> {
    readable(&job.source)?;
    let remote = &plan.location.remote;
    remote.mounted().map_err(Fail::Failed)?;
    let base = plan.job_path(folder);
    let filter = own::Filter::new(&job.exclude).with_in_bucket(in_bucket);
    let mut sent = own::Sent::load(&sent_file(work, remote, &base));
    // Why it was ended at a look, and the file on its way then.
    let mut why: Option<Fail> = None;
    let mut slow_look = Instant::now();
    // What it passes over, to be told, and how much that was at the last look.
    let (mut skipped, mut passed) = (String::new(), 0);
    let done = own::sync(
        place,
        copies,
        limit,
        &job.source,
        &filter,
        &base,
        stamp,
        // (The site's own backups replace each other: those the last copy had may all be gone,
        // every night, with nothing lost. Only an empty folder is held back.)
        if job.name == SITE_JOB {
            0
        } else {
            plan.hold_back_percent
        },
        &mut sent,
        &mut |p| {
            let now = p.skipped.len() + p.clashes.len() + p.old_folders.len();
            if now != passed {
                passed = now;
                skipped = passed_over(p);
            }
            {
                let mut st = state.0.lock_ok();
                st.jobs[i].bytes = p.bytes;
                st.jobs[i].files = p.files;
                st.jobs[i].copied = p.copied;
                st.jobs[i].copied_bytes = p.copied_bytes;
            }
            if stop.load(Ordering::Relaxed) {
                why = Some(Fail::Stopped);
                return true;
            }
            if gate.held() {
                why = Some(Fail::Held);
                return true;
            }
            // (The mount and the hours: asked for now and then, not at every look.)
            if slow_look.elapsed() < LOOK {
                return false;
            }
            slow_look = Instant::now();
            // A folder on a share that dropped since the copy began: stopped before
            // more lands on the disk under it.
            if let Err(e) = remote.mounted() {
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
                                &cap(),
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
        // (A listing ended by the stop.)
        Err(own::End::Failed(_)) if stop.load(Ordering::Relaxed) => Err(Fail::Stopped),
        Err(own::End::Failed(e)) => Err(Fail::Failed(e)),
    }
}

/// The warning a copy that did `p` ends with, naming what it passed over because of its name
/// and the folders it couldn't name anew (a folder's name ends in `/`); "" none.
fn passed_over(p: &own::Progress) -> String {
    let mut out = Vec::new();
    if !p.skipped.is_empty() {
        out.push(format!(
            "not copied, because a copy can't keep the name (not UTF-8, or with a \\ in it): \
             {}; rename to have it copied",
            some_named(&p.skipped)
        ));
    }
    if !p.clashes.is_empty() {
        let each = p
            .clashes
            .iter()
            .map(|(n, other)| format!("{n} (from {other})"));
        out.push(format!(
            "not copied, because the name differs only in its letters' case from another, and \
             the location takes the two for one: {}; rename to have it copied",
            some_named(&each.collect::<Vec<_>>())
        ));
    }
    if !p.old_folders.is_empty() {
        out.push(format!(
            "folders whose name changed only in its letters' case, still under the old one in \
             the copy, as the location didn't rename them: {}",
            some_named(&p.old_folders)
        ));
    }
    out.join("; ")
}

/// The first [`NAMED_MOST`] of `names`, and how many more there are.
fn some_named(names: &[String]) -> String {
    // (A name may hold anything: a line break in it would break the log's line.)
    let named: Vec<String> = names
        .iter()
        .take(NAMED_MOST)
        .map(|n| n.replace(char::is_control, "\u{fffd}"))
        .collect();
    let more = match names.len() - named.len() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("{}{more}", named.join(", "))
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
/// while its hours last (`still`: the night it is now, if inside them), a "now" once, or for as
/// long as it is the `location` that fails; else done for the round `key`.
fn failed(
    js: &mut JobState,
    why: &str,
    location: bool,
    now_round: bool,
    still: Option<&str>,
    key: &str,
) {
    js.last_error = why.to_owned();
    js.failed_at = idn_common::epoch::secs();
    js.location_failed = location;
    js.tries += 1;
    js.faults += u32::from(!location);
    let again = if now_round {
        location || js.faults <= NOW_RETRIES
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
        js.retry = None;
        js.retry_at = 0;
        js.done(key, now_round);
        idn_open_protocol::log::log(&format!("backup: {}: {why}", js.name));
    }
}

/// Waits `d`, or until woken (a "now", a wake-up, the stop): returns at once when one
/// came that the runner hasn't seen (`now_seen`, `signal_seen`), or it was told to `stop`.
fn rest(state: &Shared, d: Duration, now_seen: u64, signal_seen: u64, stop: &AtomicBool) {
    let st = state.0.lock_ok();
    if st.now_seq != now_seen || st.signal != signal_seen || stop.load(Ordering::Relaxed) {
        return;
    }
    let _ = state.1.wait_timeout(st, d);
}

/// A file on its way: its name, size and the speed it goes at (bytes a second).
#[derive(Debug, Clone, PartialEq)]
struct InFlight {
    name: String,
    size: u64,
    speed: f64,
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

/// What a file cut off at the end of the hours leaves to be done about: a
/// cut-off file is sent again whole, so one larger than the hours hold at the speed it took (the
/// location's cap `limit` now) never arrives.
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

/// `YYYY-MM-DD` as days since 1970-01-01.
pub(crate) fn days_since_1970(s: &str) -> Option<u64> {
    let mut p = s.splitn(3, '-');
    let y: i64 = p.next()?.parse().ok()?;
    let m: i64 = p.next()?.parse().ok()?;
    let d: i64 = p.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || s.len() != 10 {
        return None;
    }
    u64::try_from(idn_common::epoch::days_from_civil(y, m, d)).ok()
}

#[cfg(test)]
mod tests;
