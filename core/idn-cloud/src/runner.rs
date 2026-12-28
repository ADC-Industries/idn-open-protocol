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
//!   still told after a restart. So are, but for the keeping, the list of what a place given
//!   with the call holds ([`Runner::sources`]) and a site's backup fetched from one
//!   ([`Runner::site_backup`]), for a machine that has nothing yet.
//!
//! Every place is one of the program's storage locations ([`idn_storage::Storage`], the one
//! of its folder), or opened as one: the copy and all jobs share a location's speed, tell its
//! health how they went, and a change of the list is followed at once.
//!
//! While a restore runs the copy is held ([`crate::gate`]): it would copy a folder half
//! restored. All others only read, and run beside it (a check of all copies may
//! take days: held, no copy would be made meanwhile).
//!
//! Files in the program's folder, but for those: [`COPY_WORK`] (the copy's own).

use crate::asked::{Act, Asked};
use crate::backup::{self, BeforeRun, LeftOut, NotStarted, Stopping};
use crate::folders::{self, Folder, Part, Parts};
use crate::gate::Gate;
use crate::restore::{self as engine, Ask, Host, Mode, Progress};
use crate::sources::{self, Room, SourceCopy, Where};
use crate::verify::{self, Only, Report};
use crate::{Backup, Job, Plan, Storage};
use idn_common::code::{Code, Refusal};
use idn_common::epoch::secs as now;
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use idn_rclone::place::Entry;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The copy's working folder in the program's folder.
pub const COPY_WORK: &str = "cloud";
/// The last restore, or look at one, that ended.
pub const RESTORE_FILE: &str = "cloud-backup-restore.json";
/// The last check's report.
pub const CHECK_FILE: &str = "cloud-backup-verify.json";
/// How long a stop asked for by a person waits for the end, so that its answer tells it
/// (one taking longer ends by itself, and a later answer tells it).
pub const ANSWER_WAIT: Duration = Duration::from_secs(2);
/// How long a list told to stop is waited for before it is left to end by itself.
const LIST_END_WAIT: Duration = Duration::from_millis(300);
/// The most lists left to end by themselves at once: with so many, one more keeps its place
/// until it has ended. (Each holds a thread, and one waiting for a folder of a share that is
/// gone may do so for as long as the system does.)
const LISTS_LEFT_MOST: usize = 4;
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

    /// What a run of its job `job` starting now leaves out besides the folder's own rules
    /// (rclone's filter rules), for what comes and goes: a change of it starts no copy
    /// again.
    fn leave_out(&self, _job: &str) -> Vec<String> {
        Vec::new()
    }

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
    /// Bytes a restore leaves free on the disk here, unless it is asked with its own
    /// ([`engine::KEEP_FREE`]).
    pub keep_free: u64,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            look: Duration::from_secs(60),
            first: Duration::from_secs(5),
            stop: Duration::from_secs(5),
            keep_free: engine::KEEP_FREE,
        }
    }
}

/// Which copy a restore brings back, and into what.
pub struct Source {
    /// Where the copy is: its location, folder and machine (not its jobs).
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
    /// It has followed what is wanted: not while that can't be used and no copy runs.
    followed: bool,
    /// The copy running, with what it was started from.
    running: Option<(String, Backup)>,
    /// The last copy told to stop with none started after it, still ending: the next
    /// start waits for it.
    ending: Option<Stopping>,
    /// How many copies in a row ended by a fault of their own, and when the one that did last
    /// is started again.
    deaths: u32,
    again: Option<Instant>,
    /// A copy is asked for now, to be given to the one there is once what is wanted was
    /// followed ([`Runner::run_now_soon`]).
    now_wanted: bool,
    /// The folders wanted with nothing to copy, each with why; the machine's folder, and the
    /// location's id.
    notes: Vec<(String, String)>,
    machine: String,
    location: String,
}

/// A job beside the copy.
#[derive(Debug, Clone)]
enum What {
    Restore(Asked),
    Check(Only),
    Sources,
    SiteBackup,
}

impl What {
    fn is_restore(&self) -> bool {
        matches!(self, What::Restore(_))
    }

    /// Why another can't begin while it runs.
    fn busy(&self) -> &'static str {
        match self {
            What::Restore(_) => "a restore, or a look at one, is already running here",
            What::Check(_) => "a check of the copies is already running here",
            What::Sources => "a list of the copies is being made here",
            What::SiteBackup => "a site's backup is being fetched here",
        }
    }
}

/// How far it is.
#[derive(Debug, Clone, Default)]
struct At {
    /// A restore's: bytes fetched, the file on its way.
    restore: Progress,
    /// Why a restore hasn't begun yet, once it has waited long ("" it has, or only just asked).
    waiting: &'static str,
    /// A check's, and a list's: copies done, copies found, the copy now.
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
    /// The library a restore brings items back into.
    library: Option<Arc<LibraryServer>>,
}

/// The one job at a time.
#[derive(Default)]
struct Slot {
    stopped: bool,
    rounds: u64,
    running: Option<Running>,
    last_restore: Value,
    last_check: Value,
    /// The last list of copies: not kept over a restart.
    last_sources: Value,
    /// The numbers of the lists stopped that haven't ended yet, their place given up
    /// ([`Inner::leave_list`]).
    left: Vec<u64>,
}

impl Slot {
    /// Refused while a job runs, or once the program stops.
    fn none_runs(&self) -> Result<(), Refusal> {
        if self.stopped {
            return Err(Code::NotRunning.why("the program is stopping"));
        }
        match &self.running {
            Some(r) => Err(Code::Busy.why(r.what.busy())),
            None => Ok(()),
        }
    }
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
    storage: Arc<Storage>,
    /// What was read of the files here at a look, for the restore after it.
    sums: Arc<engine::Sums>,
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

/// The last restore kept in `dir`. One with no end ended with the program that ran it: said so,
/// and kept so. (Nothing told of it, while what it owed stayed out of every copy.)
fn kept_restore(dir: &Path) -> Value {
    let file = dir.join(RESTORE_FILE);
    let mut last = kept_value(&file);
    if last["ended"] == 0 {
        last["ended"] = json!(now());
        last["error"] = json!(
            "the program ended while it ran: run the restore again (what it still owes is left \
             as it is in the copy until then)"
        );
        let kept = idn_common::fsutil::write_private(&file, last.to_string().as_bytes());
        if let Err(e) = kept {
            idn_open_protocol::log::log(&format!("cloud backup: {RESTORE_FILE}: {e}"));
        }
    }
    last
}

/// `what` done, a panic in it logged and gone no further: the program's own code, called where
/// one would end a thread that is needed on.
fn guarded(what: &str, f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        idn_open_protocol::log::log(&format!("cloud backup: {what}: ended on an internal error"));
    }
}

/// The slot of the job numbered `round`, freed when this is dropped, however its thread ends,
/// with what is said of it at its end (`None`: nothing). (Left taken after a panic, it had every
/// restore, check and list refused until the program was started again.)
struct Ends {
    me: Arc<Inner>,
    round: u64,
    last: Option<Value>,
}

impl Drop for Ends {
    fn drop(&mut self) {
        let mut s = self.me.slot.lock_ok();
        // (One left to end by itself: nothing it found is told.)
        s.left.retain(|r| *r != self.round);
        let ended = s.running.take_if(|r| r.round == self.round);
        if let Some(r) = &ended
            && let Some(last) = self.last.take()
        {
            match r.what {
                What::Restore(_) => s.last_restore = last,
                What::Check(_) => s.last_check = last,
                What::Sources => s.last_sources = last,
                What::SiteBackup => {}
            }
        }
        drop(s);
        self.me.ended.notify_all();
    }
}

impl Runner {
    /// The cloud copy of `program`, whose folder is `dir`: nothing runs until
    /// [`Runner::begin`] or a call that asks for something. Its places are the storage
    /// locations of the same folder ([`Storage::at`]).
    pub fn new(dir: &Path, program: Arc<dyn Program>) -> Runner {
        Runner::with_timing(dir, program, Timing::default())
    }

    pub fn with_timing(dir: &Path, program: Arc<dyn Program>, timing: Timing) -> Runner {
        let looks: Arc<(Mutex<Looks>, Condvar)> = Arc::default();
        let storage = Storage::at(dir);
        // (A changed location is another plan: followed at once.)
        let poked = Arc::downgrade(&looks);
        storage.locations().on_change(move || {
            if let Some(l) = poked.upgrade() {
                l.0.lock_ok().asked += 1;
                l.1.notify_all();
            }
        });
        Runner(Arc::new(Inner {
            program,
            timing,
            gate: Arc::default(),
            storage,
            sums: Arc::default(),
            following: Mutex::default(),
            copy: Mutex::default(),
            slot: Mutex::new(Slot {
                last_restore: kept_restore(dir),
                last_check: kept_value(&dir.join(CHECK_FILE)),
                ..Default::default()
            }),
            ended: Condvar::new(),
            looks,
            dir: dir.to_owned(),
        }))
    }

    /// The storage locations its places are in.
    pub fn storage(&self) -> &Arc<Storage> {
        &self.0.storage
    }

    /// Starts the looks at what is wanted ([`Timing`]); again: nothing more.
    pub fn begin(&self) {
        {
            let mut l = self.0.looks.0.lock_ok();
            if l.begun || l.end {
                return;
            }
            l.begun = true;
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
                    guarded("what is to be copied", || inner.follow());
                    wait = look;
                }
            });
        if let Err(e) = begun {
            // (Asked again, it is tried again.)
            self.0.looks.0.lock_ok().begun = false;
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

    /// Whether it has followed what is wanted: a copy that isn't there isn't wanted, rather
    /// than not started yet (nor since what is wanted couldn't be used).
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
        let dead = {
            let c = self.0.copy.lock_ok();
            let Some((_, b)) = &c.running else {
                return;
            };
            b.run_now();
            b.is_dead()
        };
        // (Ended by a fault: another begins now, not once its wait is over.)
        if dead {
            self.run_now_soon();
        }
    }

    /// What is wanted followed soon, on the runner's own thread (once begun), and then a copy
    /// now, outside the hours too, if something is copied: [`Runner::follow`] and
    /// [`Runner::run_now`] for a caller that must not wait for a folder that doesn't answer.
    pub fn run_now_soon(&self) {
        {
            let mut c = self.0.copy.lock_ok();
            c.now_wanted = true;
            // (One that ended by a fault is not waited for either.)
            c.again = Some(Instant::now());
        }
        self.poke();
    }

    /// How the copy is doing, as [`Backup::status`] says it, first the folders wanted with
    /// nothing to copy: a job with `"note"`, why, and all else empty. `null`: nothing is
    /// wanted.
    pub fn status(&self) -> Value {
        let c = self.0.copy.lock_ok();
        let mut v = match &c.running {
            Some((_, b)) => b.status(),
            None if c.notes.is_empty() => return Value::Null,
            None => json!({"location": c.location, "machine": c.machine, "jobs": []}),
        };
        if let Some(jobs) = v["jobs"].as_array_mut() {
            let notes = c.notes.iter().map(|(name, note)| {
                json!({"name": name, "folder": "", "running": false, "held": false,
                    "last_ok": 0, "last_error": "", "location_failed": false, "failed_at": 0,
                    "bytes": 0, "files": 0, "copied": 0, "copied_bytes": 0, "retry_at": 0,
                    "warning": "", "note": note})
            });
            jobs.splice(0..0, notes);
        }
        v
    }

    /// The look or restore `asked` begun, of the copy `from` names (a stop: the one
    /// running ended, [`ANSWER_WAIT`] at most). Refused while another job runs, and when what
    /// an earlier restore still owes can't be read now (a damaged list is made anew).
    pub fn restore(&self, asked: &Asked, from: Source) -> Result<(), Refusal> {
        if asked.act == Act::Stop {
            self.stop_restore(ANSWER_WAIT);
            return Ok(());
        }
        let Source {
            mut plan,
            job,
            library,
            kept_plan,
        } = from;
        let folder = backup::job_folders(std::slice::from_ref(&job))
            .pop()
            .unwrap_or_else(|| job.name.clone());
        let growing = growing_recordings(&job.name, &job.source);
        let mut exclude = job.exclude;
        exclude.extend(growing);
        // (One running writes its own list.)
        self.0.none_runs()?;
        let owed = engine::owed_file_now(&self.0.dir, &plan.site, &job.name)?;
        if let Some(l) = &library {
            // (With the recordings being made, left as they are.)
            exclude.extend(engine::library_skips(l, &owed)?);
        } else if asked.act != Act::Look {
            // (Asked before this restore writes its own in its place.)
            engine::owed_before(&owed)?;
        }
        // Its own copy, which what it owes is kept for: known where this plan is the one it is
        // made by.
        let own = plan.job_path(&folder);
        let known = kept_plan || {
            let c = self.0.copy.lock_ok();
            c.running
                .as_ref()
                .is_some_and(|(_, b)| b.copies_to(&plan.location.id, &own))
        };
        // (What this machine still owes, and what it sent, stay its own: only the folder
        // read is another's.)
        if !asked.from.is_empty() {
            plan.machine.clone_from(&asked.from);
        }
        let ask = Ask {
            base: plan.job_path(&folder),
            own: known.then_some(own),
            location: plan.location,
            target: job.source,
            exclude,
            mode: asked.act.mode().unwrap_or(Mode::Merge),
            as_of: asked.as_of.clone(),
            owed: Some(owed),
            known: engine::Known {
                sums: self.0.sums.clone(),
                library: library.clone(),
                check_files: asked.check_files,
            },
        };
        let asked = asked.clone();
        let what = What::Restore(asked.clone());
        let into = library.clone().filter(|_| asked.act != Act::Look);
        self.0
            .start(what, kept_plan, into, move |me, started, stop, at| {
                if asked.act != Act::Look {
                    // (With no end: one that the program doesn't outlive is told after it.)
                    let begun = restore_json(&asked, started);
                    guarded("a restore's beginning", || me.keep(RESTORE_FILE, &begun));
                }
                let last = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    me.restore(&asked, started, &ask, library.as_ref(), stop, at)
                }))
                .unwrap_or_else(|_| {
                    let mut v = restore_json(&asked, started);
                    v["ended"] = json!(now());
                    v["error"] = json!("the restore ended on an internal error");
                    v
                });
                guarded("a restore's end", || {
                    me.program.log(&restore_line(&last));
                    me.keep(RESTORE_FILE, &last);
                    me.program.restored(&last);
                });
                last
            })?;
        Ok(())
    }

    /// The copies in the location of `plan` (those `only` names) checked: read back whole,
    /// nothing written there ([`verify::verify`]). When it began. Refused while another job
    /// runs.
    pub fn check(&self, plan: &Plan, only: Only) -> Result<u64, Refusal> {
        let (location, folder) = (plan.location.clone(), plan.folder.clone());
        let what = What::Check(only.clone());
        let begun = self.0.start(what, true, None, move |me, _, stop, at| {
            me.program.log("cloud backup: a check of the copies began");
            let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                verify::verify(
                    &me.storage,
                    &location,
                    &folder,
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
                guarded("a check's end", || {
                    me.keep(CHECK_FILE, &last);
                    me.program.checked(&report, &only);
                });
            }
            last
        })?;
        Ok(begun.0)
    }

    /// The copies at `from` listed ([`sources::list`]), those `only` names: waited for
    /// [`ANSWER_WAIT`] at most, then told by [`Runner::sources_state`]. Needs nothing
    /// wanted and nothing copied here. Refused while another job runs.
    pub fn sources(&self, from: Where, only: Only) -> Result<(), Refusal> {
        let what = What::Sources;
        let begun = self
            .0
            .start(what, false, None, move |me, started, stop, at| {
                let listed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    sources::list(&me.storage, &from, &only, stop, &mut |n, of, copy| {
                        at.lock_ok().check = (n, of, copy.to_owned());
                    })
                }));
                let stopped = stop.load(Ordering::Relaxed);
                let (copies, error) = match listed {
                    Ok(Ok(l)) => (l, String::new()),
                    // (A stop isn't an error.)
                    Ok(Err(_)) if stopped => (Vec::new(), String::new()),
                    Ok(Err(e)) => (Vec::new(), from.location.remote.hide(&e.to_string())),
                    Err(_) => (Vec::new(), "the list ended on an internal error".into()),
                };
                list_json(started, stopped, &error, &copies)
            })?;
        self.0.wait_ended(begun.1, ANSWER_WAIT);
        Ok(())
    }

    /// `{"running": null | {"started", "done", "of", "copy"}, "last": null | {"started",
    /// "ended", "stopped", "error", "copies": each [`SourceCopy::to_json`]}}`: the last list only
    /// since this program started.
    pub fn sources_state(&self) -> Value {
        let s = self.0.slot.lock_ok();
        let running = s.running.as_ref().and_then(|r| {
            let What::Sources = &r.what else {
                return None;
            };
            let (done, of, copy) = r.at.lock_ok().check.clone();
            Some(json!({"started": r.started, "done": done, "of": of, "copy": copy}))
        });
        json!({"running": running, "last": s.last_sources})
    }

    /// The list being made, or the fetch of a site's backup, told to stop, and waited for
    /// `most` at most. A list whose place doesn't answer is waited for a moment only: it is
    /// told as stopped then, and another job can begin at once, while its last request ends by
    /// itself and nothing of it is told. (That request held every other list up until its time
    /// limit.)
    pub fn stop_sources(&self, most: Duration) {
        let round = self
            .0
            .tell_job(|r| matches!(r.what, What::Sources | What::SiteBackup));
        let Some(round) = round else {
            return;
        };
        let began = Instant::now();
        if self.0.wait_ended(round, most.min(LIST_END_WAIT)) || self.0.leave_list(round) {
            return;
        }
        self.0
            .wait_ended(round, most.saturating_sub(began.elapsed()));
    }

    /// The newest backup (as of the end of the day `as_of`) in the copy of the Site Manager
    /// whose folder is `machine` fetched into `into` ([`sources::site_backup`]): its file.
    /// Waits for the end; refused while another job runs.
    pub fn site_backup(
        &self,
        from: Where,
        machine: &str,
        as_of: Option<String>,
        into: &Path,
    ) -> Result<PathBuf, Refusal> {
        let (tell, told) = std::sync::mpsc::channel();
        let (machine, into) = (machine.to_owned(), into.to_owned());
        let (_, round) = self
            .0
            .start(What::SiteBackup, false, None, move |me, _, stop, _| {
                let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let as_of = as_of.as_deref();
                    sources::site_backup(&me.storage, &from, &machine, as_of, &into, stop)
                }));
                let _ = tell.send(match got {
                    Ok(r) => r.map_err(|e| {
                        idn_storage::code_of(&e).why(from.location.remote.hide(&e.to_string()))
                    }),
                    Err(_) => Err(Code::Internal.why("the fetch ended on an internal error")),
                });
                Value::Null
            })?;
        let got = told
            .recv()
            .unwrap_or_else(|_| Err(Code::Internal.why("the fetch ended before its end")));
        // (Its answer is sent before its place is free: a call made right after this one
        // was refused as busy now and then.)
        self.0.wait_ended(round, Duration::from_secs(5));
        got
    }

    /// The items `ids` of the library being restored fetched before the others, in that
    /// order (a second call's in place of the first's); how many of them still come. An
    /// error names those the library doesn't list, and changes nothing.
    pub fn restore_first(&self, ids: &[String]) -> Result<usize, Refusal> {
        let library = {
            let s = self.0.slot.lock_ok();
            let r = s
                .running
                .as_ref()
                .filter(|r| r.what.is_restore())
                .ok_or_else(|| Code::Conflict.why("no restore is running here"))?;
            r.library
                .clone()
                .ok_or_else(|| Code::Conflict.why("no library is being restored here"))?
        };
        library.coming_first(ids).map_err(|why| {
            // (With items coming, it is an id the library doesn't know.)
            match library.coming_now() {
                Some(_) => Code::NotFound.why(why),
                None => Code::Conflict.why(why),
            }
        })
    }

    /// The look or restore running told to stop, and waited for `most` at most. A check
    /// goes on.
    pub fn stop_restore(&self, most: Duration) {
        self.0.stop_job(most, |r| r.what.is_restore());
    }

    /// What is kept of the last restore, or look at one, forgotten ([`RESTORE_FILE`]
    /// deleted): it was another site's.
    pub fn forget_restore(&self) {
        self.0.slot.lock_ok().last_restore = Value::Null;
        let file = self.0.dir.join(RESTORE_FILE);
        if let Err(e) = std::fs::remove_file(&file)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            let line = format!("cloud backup: {}: {e}", file.display());
            self.0.program.log(&line);
        }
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

    /// `{"running": null | {"do", "job", "mode", "as_of", "started", "waiting", "bytes", "file",
    /// "now"},
    /// "last": null | {"do", "job", "mode", "as_of", "started", "ended", "stopped", "error",
    /// "preview", "days", "done"}}`; `"from"` and `"to"` too, where the restore was asked
    /// with them. `"waiting"`: "", or why it hasn't begun yet (a copy that doesn't end). An
    /// `"error"` beside a `"done"`: the copy went away, and that was done before, or the
    /// restore was refused at its start (the library's disk away), and nothing was. `"now"`:
    /// null, or the file on its way, `{"item", "file", "bytes", "of"}`: the
    /// library's item it is of (null: of none), its bytes here so far and its size. A
    /// library's restore, running or ended, also has `"items"`
    /// ([`idn_library::ComingCounts::to_json`]); a look ended, `"room"`
    /// ([`Room::to_json`]).
    pub fn restore_state(&self) -> Value {
        let s = self.0.slot.lock_ok();
        let running = s.running.as_ref().and_then(|r| {
            let What::Restore(a) = &r.what else {
                return None;
            };
            let at = r.at.lock_ok();
            let mut v = asked_json(a, r.started);
            v["waiting"] = json!(at.waiting);
            v["bytes"] = json!(at.restore.bytes);
            v["file"] = json!(at.restore.file);
            v["now"] = match at.restore.now {
                Some((bytes, of)) => {
                    let l = r.library.as_ref();
                    json!({"item": l.and_then(|l| l.coming_item_at(&at.restore.file)),
                        "file": at.restore.file, "bytes": bytes, "of": of})
                }
                None => Value::Null,
            };
            if let Some(l) = &r.library {
                v["items"] = l.coming_counts().to_json();
            }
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

impl CopyHere {
    /// The copy asked for "soon" given to the one there is; none: nothing is copied.
    fn give_now(&mut self) {
        if std::mem::take(&mut self.now_wanted)
            && let Some((_, b)) = &self.running
        {
            b.run_now();
        }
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
                // (None running: not followed yet, or no copy would read as none wanted.)
                let mut c = self.copy.lock_ok();
                c.followed = c.running.is_some();
                c.give_now();
                return;
            }
        };
        let mut notes = Vec::new();
        let plan = plan.map(|mut p| {
            (p.jobs, notes) = folders::wanted(self.program.folders(), &parts);
            p
        });
        let (machine, location) = match &plan {
            Some(p) => (p.machine.clone(), p.location.id.clone()),
            None => Default::default(),
        };
        let plan = plan.filter(|p| !p.jobs.is_empty());
        let key = plan.as_ref().map(backup::start_key);
        let mut c = self.copy.lock_ok();
        // (Stopped meanwhile: nothing started.)
        if c.stopped {
            return;
        }
        c.followed = true;
        c.notes = notes;
        c.machine = machine;
        c.location = location;
        if c.running.as_ref().map(|(k, _)| k) == key.as_ref() {
            if !c.running.as_ref().is_some_and(|(_, b)| b.is_dead()) {
                c.give_now();
                return;
            }
            // (Its thread ended by a fault: another in its place, later each time in a row.
            // Taken for the copy that runs, it was the last one until the program was started
            // again.)
            let Some(at) = c.again else {
                c.deaths += 1;
                let wait = backup::retry_wait(c.deaths);
                c.again = Some(Instant::now() + wait);
                return;
            };
            if Instant::now() < at {
                return;
            }
        } else {
            c.deaths = 0;
        }
        c.again = None;
        // (The old one told to stop, not waited for here, where the status waits for this
        // lock: the new one's own thread waits for its end.)
        let before = match c.running.take() {
            Some((_, b)) => Some(b.stop_soon()),
            None => c.ending.take(),
        };
        match (plan, key) {
            (Some(p), Some(key)) => {
                let ready = before_run(&self.dir, &p.site, self.program.clone());
                let begun = Backup::start_after(
                    before,
                    self.dir.join(COPY_WORK),
                    p,
                    ready,
                    self.storage.clone(),
                    self.gate.clone(),
                );
                match begun {
                    Ok(b) => c.running = Some((key, b)),
                    // (No thread to be had: not followed, so tried again at the next look.)
                    Err(NotStarted { why, after }) => {
                        c.ending = after;
                        c.followed = false;
                        idn_open_protocol::log::log(&format!(
                            "cloud backup: the copy couldn't start: {why} (tried again)"
                        ));
                        return;
                    }
                }
            }
            _ => c.ending = before,
        }
        c.give_now();
    }

    /// `what` begun on a thread of its own: `work` (given when it began, its stop and where
    /// it says how far it is) does it, and gives what is said of it at its end. When it
    /// began, and its number.
    fn start(
        self: &Arc<Self>,
        what: What,
        kept_plan: bool,
        library: Option<Arc<LibraryServer>>,
        work: impl FnOnce(&Inner, u64, &Arc<AtomicBool>, &Mutex<At>) -> Value + Send + 'static,
    ) -> Result<(u64, u64), Refusal> {
        let mut s = self.slot.lock_ok();
        s.none_runs()?;
        s.rounds += 1;
        let running = Running {
            what,
            round: s.rounds,
            started: now(),
            stop: Arc::default(),
            kept_plan,
            at: Arc::default(),
            library,
        };
        let (me, round, started) = (self.clone(), running.round, running.started);
        let (stop, at) = (running.stop.clone(), running.at.clone());
        // (Begun under the lock: its end waits for it to be noted.)
        std::thread::Builder::new()
            .name("idn-cloud-job".into())
            .spawn(move || {
                let mut ends = Ends {
                    me,
                    round,
                    last: None,
                };
                ends.last = Some(work(&ends.me, started, &stop, &at));
            })
            .map_err(|e| Code::Internal.why(format!("it couldn't start: {e}")))?;
        s.running = Some(running);
        Ok((started, round))
    }

    /// [`Slot::none_runs`], said before anything is looked at for another job.
    fn none_runs(&self) -> Result<(), Refusal> {
        self.slot.lock_ok().none_runs()
    }

    /// The job running told to stop when it is one `which` says, and waited for.
    fn stop_job(&self, most: Duration, which: impl Fn(&Running) -> bool) {
        if let Some(round) = self.tell_job(which) {
            self.wait_ended(round, most);
        }
    }

    /// The job running told to stop when it is one `which` says: its number.
    fn tell_job(&self, which: impl Fn(&Running) -> bool) -> Option<u64> {
        let s = self.slot.lock_ok();
        let r = s.running.as_ref().filter(|r| which(r))?;
        r.stop.store(true, Ordering::Relaxed);
        Some(r.round)
    }

    /// The place of the job numbered `round` given up when it is a list, told to stop and
    /// still ending: it is told as stopped, and what it still finds is dropped with it
    /// ([`Ends`]). Whether its place is free; not with [`LISTS_LEFT_MOST`] left already.
    fn leave_list(&self, round: u64) -> bool {
        let mut s = self.slot.lock_ok();
        let Some(r) = s.running.as_ref().filter(|r| r.round == round) else {
            return true;
        };
        if !matches!(r.what, What::Sources) || s.left.len() >= LISTS_LEFT_MOST {
            return false;
        }
        let last = list_json(r.started, true, "", &[]);
        s.running = None;
        s.last_sources = last;
        s.left.push(round);
        drop(s);
        self.ended.notify_all();
        true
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
        stop: &Arc<AtomicBool>,
        at: &Mutex<At>,
    ) -> Value {
        let day = asked.as_of.as_deref().unwrap_or("now");
        let mut out = restore_json(asked, started);
        let keep = asked.keep_free.unwrap_or(self.timing.keep_free);
        let result: std::io::Result<()> = match asked.act.mode() {
            None => {
                self.program.log(&format!(
                    "cloud restore: a look at {} (as of {day}) begun",
                    asked.job
                ));
                engine::look(&self.storage, ask, stop).map(|(preview, days)| {
                    out["preview"] = preview.to_json();
                    out["days"] = json!(days);
                    out["room"] = Room::of(&ask.target, preview.need(), keep).to_json();
                })
            }
            Some(mode) => {
                self.program.log(&format!(
                    "cloud restore: {} ({}, as of {day}) begun",
                    asked.job,
                    mode.name()
                ));
                if let Some(l) = library {
                    // (No counts of an earlier one told as this one's.)
                    l.coming_clear();
                }
                // The copy held until the restore ends: one under way ends first.
                let hold = self.gate.hold();
                let asked_at = Instant::now();
                while !hold.idle(HOLD_LOOK) && !stop.load(Ordering::Relaxed) {
                    if asked_at.elapsed() >= backup::OLD_LATE {
                        at.lock_ok().waiting = "the copy under way doesn't end (its folder or its \
                             location doesn't answer): the restore begins when it has";
                    }
                }
                at.lock_ok().waiting = "";
                // (What is being made by now: the wait may have been long.)
                let mut ask = ask.clone();
                ask.exclude.extend(match library {
                    Some(l) => idn_library::recording::growing_excludes(l.dir()),
                    None => growing_recordings(&asked.job, &ask.target),
                });
                let ask = &ask;
                let (in_library, plain);
                let host: &dyn Host = match library {
                    Some(l) => {
                        in_library = engine::LibraryHost::new(l, BY)
                            .keeping_free(keep)
                            .asked_at(started);
                        &in_library
                    }
                    None => {
                        plain = engine::Plain::new(&ask.target)
                            .keeping_free(keep)
                            .asked_at(started);
                        &plain
                    }
                };
                let done = if stop.load(Ordering::Relaxed) {
                    Err(std::io::ErrorKind::Interrupted.into())
                } else {
                    engine::run(&self.storage, ask, host, stop, &mut |p: &Progress| {
                        at.lock_ok().restore.clone_from(p);
                    })
                };
                done.map(|done| {
                    out["preview"] = done.preview.to_json();
                    out["stopped"] = json!(done.stopped);
                    out["done"] = done.to_json();
                    if let Some(why) = done.error() {
                        out["error"] = json!(ask.location.remote.hide(why));
                    }
                })
            }
        };
        if let Some(l) = library
            && asked.act != Act::Look
        {
            out["items"] = l.coming_counts().to_json();
        }
        let stopped = stop.load(Ordering::Relaxed) || out["stopped"] == true;
        out["stopped"] = json!(stopped);
        if let Err(e) = result
            // (A stop isn't an error.)
            && !stopped
        {
            out["error"] = json!(ask.location.remote.hide(&e.to_string()));
        }
        out["ended"] = json!(now());
        out
    }
}

/// The rules for the recordings being made now in `folder`, that of the job `job`, when it is
/// one of a program's recordings: half of one is not copied (it would be sent again and again as it
/// grows), nor fetched over or put aside by a restore.
fn growing_recordings(job: &str, folder: &Path) -> Vec<String> {
    if Part::of(job) == Some(Part::Recordings) {
        idn_library::recording::growing_in(folder)
    } else {
        Vec::new()
    }
}

/// What is done before each job's run, of a plan of the site `site`: what a restore here still
/// owes there stays as it is in the copy, which the job then says (the run fails when that
/// can't be read or is damaged); a library's index written beside it as JSON, and its files
/// that are in its bucket alone told from lost ones by it; a switcher's recordings left out
/// when the library is set so; the recordings being made, a library's or a program's own, left
/// to a later run; so is what the program says ([`Program::leave_out`]).
fn before_run(dir: &Path, site: &str, program: Arc<dyn Program>) -> BeforeRun {
    let (dir, site) = (dir.to_owned(), site.to_owned());
    Arc::new(move |j: &Job| {
        let owed = engine::owed_file_now(&dir, &site, &j.name)?;
        let mut rules = engine::owed_rules(&owed)?;
        rules.extend(program.leave_out(&j.name));
        let mut in_bucket = Vec::new();
        if j.name == backup::LIBRARY_JOB {
            let index = idn_library::index::readable_index(&j.source);
            if index
                .as_ref()
                .is_ok_and(|text| idn_library::index::switcher_recordings_left_out(text))
            {
                rules.extend(idn_library::recording::switcher_excludes());
            }
            if let Ok(text) = &index {
                let files = idn_library::index::files_in_bucket(text).into_iter();
                in_bucket.extend(files.map(|(path, size, modified)| Entry {
                    path,
                    size,
                    modified,
                }));
            }
            backup::put_readable_index(&j.source, index);
            rules.extend(idn_library::recording::growing_excludes(&j.source));
        }
        rules.extend(growing_recordings(&j.name, &j.source));
        Ok(LeftOut {
            rules,
            warning: engine::owed_warning(&owed),
            in_bucket,
        })
    })
}

/// What is said of a list of copies that ended now ([`Runner::sources_state`]).
fn list_json(started: u64, stopped: bool, error: &str, copies: &[SourceCopy]) -> Value {
    json!({"started": started, "ended": now(), "stopped": stopped, "error": error,
        "copies": copies.iter().map(SourceCopy::to_json).collect::<Vec<_>>()})
}

/// `{"do", "job", "mode", "as_of", "started"}`, and `"from"`, `"to"` where asked with.
fn asked_json(a: &Asked, started: u64) -> Value {
    let mut v = json!({"do": a.act.name(), "job": a.job, "mode": a.act.mode().map(Mode::name),
        "as_of": a.as_of, "started": started});
    for (k, x) in [("from", &a.from), ("to", &a.to)] {
        if !x.is_empty() {
            v[k] = json!(x);
        }
    }
    v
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
