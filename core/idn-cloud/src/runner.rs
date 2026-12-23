//! The cloud copy of a program ([`Runner`]): one object, made by each program that has
//! folders to copy (a machine's Node, the Site Manager), that does all of it for that
//! program and shares nothing with another's in the same process.
//!
//! The program says what is wanted and what it has ([`Program`]); the runner has:
//! - **the copy** ([`Backup`]), made to follow what is wanted ([`Runner::follow`]): at a
//!   change the program knows of, and every [`Timing::look`] on a thread of its own (a
//!   folder that has come, a plan no longer valid);
//! - **one other job at a time**, on a thread of its own: a look at what a restore would do,
//!   a restore ([`Runner::restore`]), or a check of the copies ([`Runner::check`]). All
//!   begin, are told apart, stop and end the same way; the last restore (or look) and the
//!   last check are kept in the program's folder ([`RESTORE_FILE`], [`CHECK_FILE`]) and so
//!   still told after a restart.
//!
//! While a restore runs the copy is held ([`crate::gate`]): it would copy a folder half
//! restored. A look and a check only read, and run beside it (a check of all copies may
//! take days: held, no copy would be made meanwhile).
//!
//! Files in the program's folder, but for those: [`COPY_WORK`] (the copy's own),
//! [`RESTORE_WORK`] and [`CHECK_WORK`] (made for one job, removed at its end).

use crate::asked::{Act, Asked};
use crate::backup::{self, BeforeRun, Stopping};
use crate::folders::{self, Folder, Parts};
use crate::gate::Gate;
use crate::restore::{self as engine, Ask, Host, Mode, Progress};
use crate::verify::{self, Only, Report};
use crate::{Backup, Job, Plan, Speed};
use idn_common::epoch::secs as now;
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The copy's working folder in the program's folder.
pub const COPY_WORK: &str = "cloud";
/// A restore's working folder there.
pub const RESTORE_WORK: &str = "cloud-restore.tmp";
/// A check's working folder there.
pub const CHECK_WORK: &str = "cloud-verify.tmp";
/// The last restore, or look at one, that ended.
pub const RESTORE_FILE: &str = "cloud-backup-restore.json";
/// The last check's report.
pub const CHECK_FILE: &str = "cloud-backup-verify.json";
/// How long a stop asked for by a person waits for the end, so that its answer tells it
/// (one taking longer ends by itself, and a later answer tells it).
pub const ANSWER_WAIT: Duration = Duration::from_secs(2);
/// How often a restore waiting for the copy's end looks whether it was told to stop.
const HOLD_LOOK: Duration = Duration::from_millis(200);
/// Who a library is told changed its files.
const BY: &str = "cloud restore";

/// What a program wants copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wanted {
    /// Nothing: a copy running is stopped.
    Off,
    /// The kinds of folder `parts` of what the program has, by `plan` (its jobs are filled
    /// in from [`Program::folders`]).
    On { plan: Box<Plan>, parts: Parts },
    /// Something, but the plan can't be used now, and why: a copy running goes on as it is.
    Broken(String),
}

/// The program a [`Runner`] works for. Called from the runner's own threads too, never with
/// one of its locks held. (The runner keeps it: it must not own the runner.)
pub trait Program: Send + Sync {
    /// What is wanted now.
    fn wanted(&self) -> Wanted;

    /// The folders it has, wanted or not.
    fn folders(&self) -> Vec<Folder>;

    /// A line for its log.
    fn log(&self, line: &str) {
        idn_open_protocol::log::log(line);
    }

    /// The runner wrote [`RESTORE_FILE`] or [`CHECK_FILE`] in its folder.
    fn kept(&self) {}

    /// A restore, or a look at one, ended (`last` as [`Runner::restore_state`] says it).
    fn restored(&self, _last: &Value) {}

    /// A check of `only` ran to its end.
    fn checked(&self, _report: &Report, _only: &Only) {}
}

/// How often a runner looks, and how long its stop waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// The copy is made to follow what is wanted this often (60 s; at least 100 ms).
    pub look: Duration,
    /// The first look, this long after [`Runner::begin`] (5 s).
    pub first: Duration,
    /// [`Runner::stop`] waits this long at most for what runs to end (5 s): a call to
    /// rclone under way may take longer, and then ends by itself.
    pub stop: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            look: Duration::from_secs(60),
            first: Duration::from_secs(5),
            stop: Duration::from_secs(5),
        }
    }
}

/// Which copy a restore brings back, and into what.
pub struct Source {
    /// Where the copy is: its remote, folder, machine and speed (not its jobs).
    pub plan: Plan,
    /// The folder here, and what of it isn't copied.
    pub job: Job,
    /// The open library whose folder it is.
    pub library: Option<Arc<LibraryServer>>,
    /// The plan is the one the program keeps, not one handed for this restore alone: the
    /// restore ends with it ([`Runner::stop_restore_of_kept_plan`]).
    pub kept_plan: bool,
}

/// The copy.
#[derive(Default)]
struct CopyHere {
    /// The runner stopped: nothing is started again.
    stopped: bool,
    /// It has followed what is wanted once.
    followed: bool,
    /// The copy running, with what it was started from.
    running: Option<(String, Backup)>,
    /// The last copy told to stop with none started after it, still ending: the next
    /// start waits for it.
    ending: Option<Stopping>,
    /// The folders wanted with nothing to copy, each with why; the machine's folder.
    notes: Vec<(String, String)>,
    machine: String,
}

/// A job beside the copy.
#[derive(Debug, Clone)]
enum What {
    Restore(Asked),
    Check(Only),
}

impl What {
    fn is_restore(&self) -> bool {
        matches!(self, What::Restore(_))
    }
}

/// How far it is.
#[derive(Debug, Clone, Default)]
struct At {
    /// A restore's: bytes fetched, the file on its way.
    restore: Progress,
    /// A check's: copies done, copies found, the copy now.
    check: (usize, usize, String),
}

/// The one running.
struct Running {
    what: What,
    /// Its number: a stop waits for this one's end.
    round: u64,
    started: u64,
    stop: Arc<AtomicBool>,
    kept_plan: bool,
    at: Arc<Mutex<At>>,
}

/// The one job at a time.
#[derive(Default)]
struct Slot {
    stopped: bool,
    rounds: u64,
    running: Option<Running>,
    last_restore: Value,
    last_check: Value,
}

/// The looks: asked for (counted), or ended.
#[derive(Default)]
struct Looks {
    asked: u64,
    end: bool,
    begun: bool,
}

struct Inner {
    dir: PathBuf,
    program: Arc<dyn Program>,
    timing: Timing,
    gate: Arc<Gate>,
    /// The plan's speed, kept from one copy to the next: a change of it is taken by the
    /// copy running.
    speed: Arc<Speed>,
    /// What is wanted read and followed by one thread at a time: an older answer never
    /// followed after a newer.
    following: Mutex<()>,
    copy: Mutex<CopyHere>,
    slot: Mutex<Slot>,
    /// Woken when the job in the slot ends.
    ended: Condvar,
    looks: Arc<(Mutex<Looks>, Condvar)>,
}

/// A program's cloud copy (this module's docs). Dropped, all of it is told to stop.
pub struct Runner(Arc<Inner>);

fn kept_value(file: &Path) -> Value {
    idn_common::fsutil::load_json::<Value>(file)
        .ok()
        .flatten()
        .filter(Value::is_object)
        .unwrap_or(Value::Null)
}

impl Runner {
    /// The cloud copy of `program`, whose folder is `dir`: nothing runs until
    /// [`Runner::begin`] or a call that asks for something.
    pub fn new(dir: &Path, program: Arc<dyn Program>) -> Runner {
        Runner::with_timing(dir, program, Timing::default())
    }

    pub fn with_timing(dir: &Path, program: Arc<dyn Program>, timing: Timing) -> Runner {
        Runner(Arc::new(Inner {
            program,
            timing,
            gate: Arc::default(),
            speed: Speed::new(""),
            following: Mutex::default(),
            copy: Mutex::default(),
            slot: Mutex::new(Slot {
                last_restore: kept_value(&dir.join(RESTORE_FILE)),
                last_check: kept_value(&dir.join(CHECK_FILE)),
                ..Default::default()
            }),
            ended: Condvar::new(),
            looks: Arc::default(),
            dir: dir.to_owned(),
        }))
    }

    /// Starts the looks at what is wanted ([`Timing`]); again: nothing more. What a job
    /// the program ended under left in the working folders is removed first.
    pub fn begin(&self) {
        {
            let mut l = self.0.looks.0.lock_ok();
            if l.begun || l.end {
                return;
            }
            l.begun = true;
        }
        if self.0.slot.lock_ok().running.is_none() {
            for d in [RESTORE_WORK, CHECK_WORK] {
                let _ = std::fs::remove_dir_all(self.0.dir.join(d));
            }
        }
        let me = Arc::downgrade(&self.0);
        let looks = self.0.looks.clone();
        let look = self.0.timing.look.max(Duration::from_millis(100));
        let mut wait = self.0.timing.first;
        let begun = std::thread::Builder::new()
            .name("idn-cloud".into())
            .spawn(move || {
                let mut seen = 0;
                loop {
                    {
                        let l = looks.0.lock_ok();
                        let (l, _) = looks
                            .1
                            .wait_timeout_while(l, wait, |l| !l.end && l.asked == seen)
                            .unwrap_or_else(PoisonError::into_inner);
                        if l.end {
                            return;
                        }
                        seen = l.asked;
                    }
                    // (Not kept between looks: the runner may be dropped meanwhile.)
                    let Some(inner) = me.upgrade() else { return };
                    inner.follow();
                    wait = look;
                }
            });
        if let Err(e) = begun {
            self.0.program.log(&format!("cloud backup: {e}"));
        }
    }

    /// Everything told to stop, not waited for ([`Runner::stop`] does); nothing is started
    /// again.
    pub fn tell_stop(&self) {
        self.0.end_all();
    }

    /// Everything told to stop, and waited for [`Timing::stop`] at most; nothing is started
    /// again.
    pub fn stop(&self) {
        let round = self.0.end_all();
        let until = Instant::now() + self.0.timing.stop;
        let left = || until.saturating_duration_since(Instant::now());
        let mut still = Vec::new();
        if let Some(round) = round
            && !self.0.wait_ended(round, left())
        {
            still.push("the restore or check");
        }
        let ending = self.0.copy.lock_ok().ending.take();
        if ending.and_then(|e| e.wait_for(left())).is_some() {
            still.push("the copy");
        }
        for what in still {
            self.0.program.log(&format!(
                "cloud backup: {what} still ending {} s after the stop; it ends by itself",
                self.0.timing.stop.as_secs()
            ));
        }
    }

    /// The copy made to follow what is wanted now (started, changed or stopped); cheap when
    /// nothing changed, and never waits for a copy being replaced.
    pub fn follow(&self) {
        self.0.follow();
    }

    /// [`Runner::follow`] soon, on the runner's own thread (once begun).
    pub fn poke(&self) {
        self.0.looks.0.lock_ok().asked += 1;
        self.0.looks.1.notify_all();
    }

    /// Whether it has followed what is wanted once: a copy that isn't there isn't wanted,
    /// rather than not started yet.
    pub fn followed(&self) -> bool {
        self.0.copy.lock_ok().followed
    }

    /// Tries at once what waits ([`Backup::wake`]).
    pub fn wake(&self) {
        if let Some((_, b)) = &self.0.copy.lock_ok().running {
            b.wake();
        }
    }

    /// Copies now, outside the hours too ([`Backup::run_now`]), if something is copied.
    pub fn run_now(&self) {
        if let Some((_, b)) = &self.0.copy.lock_ok().running {
            b.run_now();
        }
    }

    /// How the copy is doing, as [`Backup::status`] says it, first the folders wanted with
    /// nothing to copy: a job with `"note"`, why, and all else empty. `null`: nothing is
    /// wanted.
    pub fn status(&self) -> Value {
        let c = self.0.copy.lock_ok();
        let mut v = match &c.running {
            Some((_, b)) => b.status(),
            None if c.notes.is_empty() => return Value::Null,
            None => json!({"program": "", "machine": c.machine, "jobs": []}),
        };
        if let Some(jobs) = v["jobs"].as_array_mut() {
            let notes = c.notes.iter().map(|(name, note)| {
                json!({"name": name, "folder": "", "running": false, "last_ok": 0,
                    "last_error": "", "failed_at": 0, "bytes": 0, "files": 0,
                    "retry_at": 0, "warning": "", "note": note})
            });
            jobs.splice(0..0, notes);
        }
        v
    }

    /// The look or restore `asked` begun, of the copy `from` names (a stop: the one
    /// running ended, [`ANSWER_WAIT`] at most). Refused while another job runs.
    pub fn restore(&self, asked: &Asked, from: Source) -> Result<(), String> {
        if asked.act == Act::Stop {
            self.stop_restore(ANSWER_WAIT);
            return Ok(());
        }
        let Source {
            plan,
            job,
            library,
            kept_plan,
        } = from;
        let folder = backup::job_folders(std::slice::from_ref(&job))
            .pop()
            .unwrap_or_else(|| job.name.clone());
        let mut exclude = job.exclude;
        if let Some(l) = &library {
            // (With the recordings being made, left as they are.)
            exclude.extend(engine::library_skips(l));
        }
        let ask = Ask {
            base: plan.job_path(&folder),
            remote: plan.remote,
            target: job.source,
            exclude,
            mode: asked.act.mode().unwrap_or(Mode::Merge),
            as_of: asked.as_of.clone(),
            limit: plan.limit,
            owed: Some(engine::owed_file(&self.0.dir, &job.name)),
        };
        let asked = asked.clone();
        let what = What::Restore(asked.clone());
        self.0
            .start(what, kept_plan, move |me, started, stop, at| {
                let last = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    me.restore(&asked, started, &ask, library.as_ref(), stop, at)
                }))
                .unwrap_or_else(|_| {
                    let mut v = restore_json(&asked, started);
                    v["ended"] = json!(now());
                    v["error"] = json!("the restore ended on an internal error");
                    v
                });
                me.program.log(&restore_line(&last));
                me.keep(RESTORE_FILE, &last);
                me.program.restored(&last);
                last
            })?;
        Ok(())
    }

    /// The copies in the remote of `plan` (those `only` names) checked: read back whole,
    /// nothing written there ([`verify::verify`]). When it began. Refused while another job
    /// runs.
    pub fn check(&self, plan: &Plan, only: Only) -> Result<u64, String> {
        let (remote, folder, limit) =
            (plan.remote.clone(), plan.folder.clone(), plan.limit.clone());
        let what = What::Check(only.clone());
        self.0.start(what, true, move |me, _, stop, at| {
            let work = me.dir.join(CHECK_WORK);
            me.program.log("cloud backup: a check of the copies began");
            let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                verify::verify(
                    &work,
                    &remote,
                    &folder,
                    &limit,
                    &only,
                    stop,
                    &mut |n, of, copy| at.lock_ok().check = (n, of, copy.to_owned()),
                )
            }))
            .unwrap_or_else(|_| Report {
                error: "the check ended on an internal error".into(),
                ..Default::default()
            });
            let last = report.to_json();
            // (One stopped is no result: neither kept nor said.)
            if !report.stopped {
                me.keep(CHECK_FILE, &last);
                me.program.checked(&report, &only);
            }
            last
        })
    }

    /// The look or restore running told to stop, and waited for `most` at most. A check
    /// goes on.
    pub fn stop_restore(&self, most: Duration) {
        self.0.stop_job(most, |r| r.what.is_restore());
    }

    /// [`Runner::stop_restore`], if it uses the plan the program keeps: one that came with
    /// its own goes on.
    pub fn stop_restore_of_kept_plan(&self, most: Duration) {
        self.0
            .stop_job(most, |r| r.what.is_restore() && r.kept_plan);
    }

    /// Whether a restore (not a look) runs: the copy is held.
    pub fn restoring(&self) -> bool {
        self.0
            .slot
            .lock_ok()
            .running
            .as_ref()
            .is_some_and(|r| matches!(&r.what, What::Restore(a) if a.act != Act::Look))
    }

    /// `{"running": null | {"do", "job", "mode", "as_of", "started", "bytes", "file"},
    /// "last": null | {"do", "job", "mode", "as_of", "started", "ended", "stopped", "error",
    /// "preview", "days", "done"}}`.
    pub fn restore_state(&self) -> Value {
        let s = self.0.slot.lock_ok();
        let running = s.running.as_ref().and_then(|r| {
            let What::Restore(a) = &r.what else {
                return None;
            };
            let at = r.at.lock_ok();
            let mut v = asked_json(a, r.started);
            v["bytes"] = json!(at.restore.bytes);
            v["file"] = json!(at.restore.file);
            Some(v)
        });
        json!({"running": running, "last": s.last_restore})
    }

    /// `{"running": null | {"started", "job", "machine", "done", "of", "copy"}, "last":
    /// null | the last report ([`Report::to_json`])}`.
    pub fn check_state(&self) -> Value {
        let s = self.0.slot.lock_ok();
        let running = s.running.as_ref().and_then(|r| {
            let What::Check(only) = &r.what else {
                return None;
            };
            let (done, of, copy) = r.at.lock_ok().check.clone();
            Some(
                json!({"started": r.started, "job": only.job, "machine": only.machine,
                "done": done, "of": of, "copy": copy}),
            )
        });
        json!({"running": running, "last": s.last_check})
    }
}

impl Drop for Runner {
    /// Told to stop, not waited for (it may be dropped on one of its own threads).
    fn drop(&mut self) {
        self.0.end_all();
    }
}

impl Inner {
    /// The looks ended, the copy and the job running told to stop: that one's number.
    fn end_all(&self) -> Option<u64> {
        self.looks.0.lock_ok().end = true;
        self.looks.1.notify_all();
        let round = {
            let mut s = self.slot.lock_ok();
            s.stopped = true;
            s.running.as_ref().map(|r| {
                r.stop.store(true, Ordering::Relaxed);
                r.round
            })
        };
        let mut c = self.copy.lock_ok();
        c.stopped = true;
        c.notes.clear();
        if let Some((_, b)) = c.running.take() {
            c.ending = Some(b.stop_soon());
        }
        round
    }

    fn follow(&self) {
        let _one = self.following.lock_ok();
        if self.copy.lock_ok().stopped {
            return;
        }
        let (plan, parts) = match self.program.wanted() {
            Wanted::Off => (None, Parts::default()),
            Wanted::On { plan, parts } => (Some(*plan), parts),
            // (One running goes on with the plan it has.)
            Wanted::Broken(_) => {
                self.copy.lock_ok().followed = true;
                return;
            }
        };
        let mut notes = Vec::new();
        let plan = plan.map(|mut p| {
            (p.jobs, notes) = folders::wanted(self.program.folders(), &parts);
            p
        });
        let machine = plan.as_ref().map(|p| p.machine.clone()).unwrap_or_default();
        let plan = plan.filter(|p| !p.jobs.is_empty());
        // (A change of the speed alone is taken by the copy running: not started again.)
        if let Some(p) = &plan {
            self.speed.set_limit(&p.limit);
        }
        let key = plan.as_ref().map(backup::start_key);
        let mut c = self.copy.lock_ok();
        // (Stopped meanwhile: nothing started.)
        if c.stopped {
            return;
        }
        c.followed = true;
        c.notes = notes;
        c.machine = machine;
        if c.running.as_ref().map(|(k, _)| k) == key.as_ref() {
            return;
        }
        // (The old one told to stop, not waited for here, where the status waits for this
        // lock: the new one's own thread waits for its end.)
        let before = match c.running.take() {
            Some((_, b)) => Some(b.stop_soon()),
            None => c.ending.take(),
        };
        match (plan, key) {
            (Some(p), Some(key)) => {
                let b = Backup::start_after(
                    before,
                    self.dir.join(COPY_WORK),
                    p,
                    before_run(&self.dir),
                    self.speed.clone(),
                    self.gate.clone(),
                );
                c.running = Some((key, b));
            }
            _ => c.ending = before,
        }
    }

    /// `what` begun on a thread of its own: `work` (given when it began, its stop and where
    /// it says how far it is) does it, and gives what is said of it at its end. When it
    /// began.
    fn start(
        self: &Arc<Self>,
        what: What,
        kept_plan: bool,
        work: impl FnOnce(&Inner, u64, &AtomicBool, &Mutex<At>) -> Value + Send + 'static,
    ) -> Result<u64, String> {
        let mut s = self.slot.lock_ok();
        if s.stopped {
            return Err("the program is stopping".into());
        }
        if let Some(r) = &s.running {
            return Err(if r.what.is_restore() {
                "a restore, or a look at one, is already running here".into()
            } else {
                "a check of the copies is already running here".into()
            });
        }
        s.rounds += 1;
        let running = Running {
            what,
            round: s.rounds,
            started: now(),
            stop: Arc::default(),
            kept_plan,
            at: Arc::default(),
        };
        let (me, round, started) = (self.clone(), running.round, running.started);
        let (stop, at) = (running.stop.clone(), running.at.clone());
        // (Begun under the lock: its end waits for it to be noted.)
        std::thread::Builder::new()
            .name("idn-cloud-job".into())
            .spawn(move || {
                let last = work(&me, started, &stop, &at);
                let mut s = me.slot.lock_ok();
                let restore = s.running.take_if(|r| r.round == round);
                match restore {
                    Some(r) if r.what.is_restore() => s.last_restore = last,
                    Some(_) => s.last_check = last,
                    None => {}
                }
                drop(s);
                me.ended.notify_all();
            })
            .map_err(|e| format!("it couldn't start: {e}"))?;
        s.running = Some(running);
        Ok(started)
    }

    /// The job running told to stop when it is one `which` says, and waited for.
    fn stop_job(&self, most: Duration, which: impl Fn(&Running) -> bool) {
        let round = {
            let s = self.slot.lock_ok();
            let Some(r) = s.running.as_ref().filter(|r| which(r)) else {
                return;
            };
            r.stop.store(true, Ordering::Relaxed);
            r.round
        };
        self.wait_ended(round, most);
    }

    /// The job numbered `round` waited for, `most` at most: whether it ended.
    fn wait_ended(&self, round: u64, most: Duration) -> bool {
        let runs = |s: &Slot| s.running.as_ref().is_some_and(|r| r.round == round);
        let s = self.slot.lock_ok();
        let (s, _) = self
            .ended
            .wait_timeout_while(s, most, |s| runs(s))
            .unwrap_or_else(PoisonError::into_inner);
        !runs(&s)
    }

    /// `last` kept in `file` of the program's folder.
    fn keep(&self, file: &str, last: &Value) {
        let r = serde_json::to_vec_pretty(last)
            .map_err(std::io::Error::other)
            .and_then(|b| idn_common::fsutil::write_private(&self.dir.join(file), &b));
        match r {
            Ok(()) => self.program.kept(),
            Err(e) => self.program.log(&format!("cloud backup: {file}: {e}")),
        }
    }

    /// The look or restore `asked` of `ask`: what is said of it at its end.
    fn restore(
        &self,
        asked: &Asked,
        started: u64,
        ask: &Ask,
        library: Option<&Arc<LibraryServer>>,
        stop: &AtomicBool,
        at: &Mutex<At>,
    ) -> Value {
        let day = asked.as_of.as_deref().unwrap_or("now");
        let mut out = restore_json(asked, started);
        let work = self.dir.join(RESTORE_WORK);
        let _ = std::fs::remove_dir_all(&work);
        let result: std::io::Result<()> = match asked.act.mode() {
            None => {
                self.program.log(&format!(
                    "cloud restore: a look at {} (as of {day}) begun",
                    asked.job
                ));
                engine::look(&work, ask, stop).map(|(preview, days)| {
                    out["preview"] = preview.to_json();
                    out["days"] = json!(days);
                })
            }
            Some(mode) => {
                self.program.log(&format!(
                    "cloud restore: {} ({}, as of {day}) begun",
                    asked.job,
                    mode.name()
                ));
                // The copy held until the restore ends: one under way ends first.
                let hold = self.gate.hold();
                while !hold.idle(HOLD_LOOK) && !stop.load(Ordering::Relaxed) {}
                let (in_library, plain);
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
                let done = if stop.load(Ordering::Relaxed) {
                    Err(std::io::ErrorKind::Interrupted.into())
                } else {
                    engine::run(&work, ask, host, stop, &mut |p: &Progress| {
                        at.lock_ok().restore.clone_from(p);
                    })
                };
                done.map(|done| {
                    out["preview"] = done.preview.to_json();
                    out["stopped"] = json!(done.stopped);
                    out["done"] = done.to_json();
                })
            }
        };
        let _ = std::fs::remove_dir_all(&work);
        let stopped = stop.load(Ordering::Relaxed) || out["stopped"] == true;
        out["stopped"] = json!(stopped);
        if let Err(e) = result
            // (A stop isn't an error.)
            && !stopped
        {
            out["error"] = json!(ask.remote.hide(&e.to_string()));
        }
        out["ended"] = json!(now());
        out
    }
}

/// What is done before each job's run: what a restore here still owes stays as it is in
/// the copy; a library's index written beside it as JSON, and its recordings being made
/// left to a later run.
fn before_run(dir: &Path) -> BeforeRun {
    let dir = dir.to_owned();
    Arc::new(move |j: &Job| {
        let mut rules = engine::owed_rules(&engine::owed_file(&dir, &j.name));
        if j.name == backup::LIBRARY_JOB {
            backup::put_readable_index(&j.source, idn_library::index::readable_index(&j.source));
            rules.extend(idn_library::recording::growing_excludes(&j.source));
        }
        rules
    })
}

/// `{"do", "job", "mode", "as_of", "started"}`.
fn asked_json(a: &Asked, started: u64) -> Value {
    json!({"do": a.act.name(), "job": a.job, "mode": a.act.mode().map(Mode::name),
        "as_of": a.as_of, "started": started})
}

/// What is said of a look or restore that ended, before its results.
fn restore_json(a: &Asked, started: u64) -> Value {
    let mut v = asked_json(a, started);
    v["ended"] = json!(0);
    v["stopped"] = json!(false);
    v["error"] = json!("");
    v["preview"] = Value::Null;
    v["days"] = json!([]);
    v["done"] = Value::Null;
    v
}

/// The log's line of one that ended.
fn restore_line(last: &Value) -> String {
    let job = last["job"].as_str().unwrap_or("");
    let error = last["error"].as_str().unwrap_or("");
    let cut = if last["stopped"] == true {
        " (stopped)"
    } else {
        ""
    };
    if !error.is_empty() {
        return format!("cloud restore: {job}: {error}");
    }
    if last["do"] == "look" {
        return format!("cloud restore: the look at {job} ended{cut}");
    }
    let n = |k: &str| last["done"][k].as_u64().unwrap_or(0);
    format!(
        "cloud restore: {job}: {} files fetched ({} bytes), {} put aside, {} not done{cut}",
        n("fetched"),
        n("bytes"),
        n("aside"),
        n("failed_count"),
    )
}

#[cfg(test)]
mod tests;
