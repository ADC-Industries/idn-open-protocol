//! Cloud backup that tells people (idn-site-manager.md §SM.8.2): each copy (a job of a
//! machine, `FOLDER/JOB/MACHINE` in the storage location) looked at as its machine last said it
//! did (this Site Manager's own copy, each machine's answer), every few seconds:
//!
//! - **`cloud_backup_failed`** (`error`) once when a copy fails after its last finished
//!   run, with the reason; the same event with `level` `ok` and `over` when it next
//!   finishes. Retries failing again within one spell are not said again. A run that failed
//!   because the location couldn't be reached or used is not one of these: the location says
//!   that itself, once for all that use it (`storage_location_failed`).
//! - **`cloud_backup_overdue`** (`warning`) once when a copy hasn't finished for the
//!   settings' `overdue_days` ([`OVERDUE_DAYS`] by default; 0: not looked at), counted
//!   from its last finished run, or from when it was first seen when it never finished;
//!   the same with `ok` and `over` when it next finishes.
//!
//! With no storage location to copy to (none chosen, or one that isn't in the list) nothing
//! is copied and no location can say so: `cloud_backup_failed` says it, once, of the backup
//! as a whole (`job` and `folder` empty), until there is one or the backup is off.
//!
//! While the location can't be used here (its sign-in can't be opened on this machine) the
//! location is said to fail ([`idn_storage::Storage::report_failed`]) and the copies' records
//! are kept: the machines go on with the plan they hold.
//!
//! What each copy last did is kept in [`WATCH_FILE`] (the machines start their copies
//! afresh after a restart, knowing nothing of before): a restart neither forgets a
//! copy's last finished run nor says again what was said. A copy that is no longer made
//! (its machine left the site, the backup turned off, its job turned off or the plan's
//! folder changed in the settings, or its machine says it doesn't copy it and it never
//! finished) is let go of, what was said of it ended (`over`, `gone`); so is one not
//! heard of for [`FORGET_AFTER`]. A machine not heard from since this start (offline)
//! keeps its copies as they were: they go overdue as any other.
//!
//! A copy that finished before and that its machine no longer makes while the settings
//! still copy it ([`Wanted`]) is one whose files are gone from that machine (a disk not
//! attached, a folder emptied: a machine holding nothing is sent no plan, and a folder
//! that isn't there is no job): kept, its last finished run with it, said failing once
//! (`no_files`), until its files are back and a run finishes. It goes overdue as any
//! other. A machine that says it holds files and makes no copy has no plan it can use yet
//! ([`without_plan`]): its copies are as they were.
//!
//! A machine is heard on its own copies only, those in the folder this Site Manager gave it
//! ([`Wanted::owns`]). A finished run it says is still to come (its clock is ahead) counts as
//! finished when it was first heard of ([`Seen::finished`]).

use super::*;
use std::collections::BTreeSet;

/// What each copy last did, in the Site Manager's folder.
pub(super) const WATCH_FILE: &str = "cloud-backup-copies.json";
/// Days a copy may go without finishing before it is said overdue, by default.
pub(super) const OVERDUE_DAYS: u32 = 2;
/// The most `overdue_days` takes.
pub(super) const OVERDUE_DAYS_MOST: u32 = 365;
/// A copy not heard of for this long is let go of (s).
const FORGET_AFTER: u64 = 90 * 86_400;
/// When a copy was last heard of is kept to this (s): the file isn't written at each
/// look.
const SEEN_STEP: u64 = 3600;
const DAY: u64 = 86_400;
/// How far (s) a machine's clock may be ahead of this one's before the log says so.
const AHEAD_LET: u64 = 300;

/// One copy as last heard of, and what was said of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Seen {
    pub job: String,
    /// The machine's name, and its fingerprint (the site's for this Site Manager).
    pub machine: String,
    pub fingerprint: String,
    /// Its last finished run (Unix seconds; 0 none seen), never later than when it was heard
    /// of.
    pub last_ok: u64,
    /// The time its machine gave for that run, when it was still to come (0: it wasn't).
    pub ahead: u64,
    /// When it was first seen, and last heard of (to [`SEEN_STEP`]).
    pub since: u64,
    pub seen: u64,
    /// Its last failure (Unix seconds; 0 none seen) and why.
    pub failed_at: u64,
    pub error: String,
    /// Its failure was said and its end not yet.
    pub failing: bool,
    /// When it was said overdue (0: it isn't).
    pub overdue_at: u64,
    /// Its machine holds no files for it now (it no longer makes it, the settings still
    /// copying it).
    pub no_files: bool,
}

impl Seen {
    fn to_json(&self) -> Value {
        json!({"job": self.job, "machine": self.machine, "fingerprint": self.fingerprint,
            "last_ok": self.last_ok, "ahead": self.ahead, "since": self.since, "seen": self.seen,
            "failed_at": self.failed_at, "error": self.error, "failing": self.failing,
            "overdue_at": self.overdue_at, "no_files": self.no_files})
    }

    fn from_json(v: &Value) -> Seen {
        let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        Seen {
            job: s("job"),
            machine: s("machine"),
            fingerprint: s("fingerprint"),
            last_ok: n("last_ok"),
            ahead: n("ahead"),
            since: n("since"),
            seen: n("seen"),
            failed_at: n("failed_at"),
            error: s("error"),
            failing: v["failing"] == true,
            overdue_at: n("overdue_at"),
            no_files: v["no_files"] == true,
        }
    }

    /// Its machine says at `now` that it last finished at `at`. The most recent of what was
    /// kept and what it says: a machine restarted knows nothing of its runs before. One still
    /// to come is taken as finished now, once: said again it is no later run, or a copy that
    /// has stopped would never be overdue.
    fn finished(&mut self, at: u64, now: u64) {
        if at <= self.last_ok || at == self.ahead {
            return;
        }
        self.ahead = if at > now { at } else { 0 };
        self.last_ok = self.last_ok.max(at.min(now));
    }

    /// Whether its machine's clock was ahead by more than [`AHEAD_LET`] at its last finished
    /// run.
    fn clock_ahead(&self) -> bool {
        self.ahead > self.last_ok.saturating_add(AHEAD_LET)
    }

    /// The fields every event of it carries.
    fn fields(&self, folder: &str) -> Value {
        json!({"machine": self.machine, "fingerprint": self.fingerprint, "job": self.job,
            "folder": folder, "last_ok": self.last_ok})
    }

    /// `{job} on {machine}`, as said.
    fn said_as(&self) -> String {
        format!("{} on {}", self.job, self.machine)
    }
}

/// The copies, by their folder in the location (`FOLDER/JOB/MACHINE`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Record {
    pub copies: BTreeMap<String, Seen>,
    /// The backup was said to have no storage location to copy to, and its end not yet.
    pub no_location: bool,
}

impl Record {
    fn to_json(&self) -> Value {
        let copies: serde_json::Map<_, _> = self
            .copies
            .iter()
            .map(|(f, s)| (f.clone(), s.to_json()))
            .collect();
        json!({"copies": copies, "no_location": self.no_location})
    }

    fn from_json(v: &Value) -> Record {
        Record {
            copies: v["copies"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .map(|(f, s)| (f.clone(), Seen::from_json(s)))
                        .collect()
                })
                .unwrap_or_default(),
            no_location: v["no_location"] == true,
        }
    }

    /// For the status: `[{folder, job, machine, fingerprint, last_ok, failed_at,
    /// last_error, failing, overdue, since, no_files}]`.
    pub(super) fn copies_json(&self) -> Value {
        json!(
            self.copies
                .iter()
                .map(
                    |(f, s)| json!({"folder": f, "job": s.job, "machine": s.machine,
                    "fingerprint": s.fingerprint, "last_ok": s.last_ok,
                    "failed_at": s.failed_at, "last_error": s.error, "failing": s.failing,
                    "overdue": s.overdue_at > 0, "since": s.since, "no_files": s.no_files})
                )
                .collect::<Vec<_>>()
        )
    }
}

/// What the settings copy now: a copy its machine stops making is one whose files are
/// gone from that machine when they still copy it ([`Wanted::wants`]), else one no longer
/// made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Wanted {
    /// The plan's folder in the location; `None`: the backup is off.
    pub folder: Option<String>,
    /// The kinds of folder they copy.
    pub parts: Parts,
    /// The folder of each machine that copies to the location, by fingerprint (this Site
    /// Manager's under the site's).
    pub machines: BTreeMap<String, String>,
}

impl Wanted {
    /// Whether the settings copy `s`, at `folder` (`FOLDER/JOB/MACHINE`): a job of a kind
    /// turned on (but the site's backups: none there is said in the status), in the plan's
    /// folder and its machine's.
    fn wants(&self, s: &Seen, folder: &str) -> bool {
        let Some(top) = &self.folder else {
            return false;
        };
        let on = Part::of(&s.job).is_some_and(|p| p != Part::Site && self.parts.has(p));
        on && self.machines.get(&s.fingerprint).is_some_and(|m| {
            let p = Plan {
                folder: top.clone(),
                machine: m.clone(),
                ..Default::default()
            };
            p.job_path(&s.job) == folder
        })
    }

    /// Whether `folder` is one machine `fp` copies to: a job's in the plan's folder, and in it
    /// the folder kept for that machine.
    fn owns(&self, fp: &str, folder: &str) -> bool {
        let (Some(top), Some(machine)) = (&self.folder, self.machines.get(fp)) else {
            return false;
        };
        let mut parts = folder.rsplit('/');
        let Some(job) = parts.nth(1).filter(|j| !j.is_empty()) else {
            return false;
        };
        let p = Plan {
            folder: top.clone(),
            machine: machine.clone(),
            ..Default::default()
        };
        p.job_path(job) == folder
    }
}

/// The record kept in `dir` (none: empty); `None` while its file can't be read, which is said
/// after `log_name` when there is one.
pub(super) fn load_record(dir: &Path, log_name: Option<&str>) -> Option<Record> {
    let v = idn_common::fsutil::read_or_busy(
        &dir.join(WATCH_FILE),
        |why| crate::link::server::log_as(log_name, &format!("cloud backup: {why}")),
        |b| serde_json::from_slice::<Value>(b).ok(),
    );
    v.ok()
        .map(|v| v.map(|v| Record::from_json(&v)).unwrap_or_default())
}

/// The record `v` kept in `dir`; a failure said after `log_name` when there is one.
fn store_record(dir: &Path, v: &Value, log_name: Option<&str>) {
    let r = serde_json::to_vec_pretty(v)
        .map_err(io::Error::other)
        .and_then(|b| idn_common::fsutil::write_private(&dir.join(WATCH_FILE), &b));
    match r {
        Ok(()) => crate::files::changed(dir),
        Err(e) => {
            crate::link::server::log_as(log_name, &format!("cloud backup: {WATCH_FILE}: {e}"))
        }
    }
}

/// A copy as its machine says it does now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Observed {
    pub folder: String,
    pub job: String,
    pub machine: String,
    pub fingerprint: String,
    pub last_ok: u64,
    /// Its last run's failure (0: none) and why.
    pub failed_at: u64,
    pub error: String,
    /// When it is tried again (0: not waiting, or that time has come).
    pub retry_at: u64,
}

/// The copies in a machine's backup status (`idn_cloud::Backup::status`; `machine` its
/// name, `fingerprint` its). A run that failed for its storage location is no failure of the
/// copy: the location says that.
pub(super) fn observed(status: &Value, fingerprint: &str, machine: &str) -> Vec<Observed> {
    status["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|j| {
            let folder = j["folder"].as_str().filter(|f| !f.is_empty())?;
            let failed_at = match j["location_failed"] == true {
                true => 0,
                false => j["failed_at"].as_u64().unwrap_or(0),
            };
            let error = match failed_at {
                0 => String::new(),
                _ => j["last_error"].as_str().unwrap_or("").to_owned(),
            };
            Some(Observed {
                folder: folder.to_owned(),
                job: j["name"].as_str().unwrap_or("").to_owned(),
                machine: machine.to_owned(),
                fingerprint: fingerprint.to_owned(),
                last_ok: j["last_ok"].as_u64().unwrap_or(0),
                failed_at,
                error,
                retry_at: j["retry_at"]
                    .as_u64()
                    .and_then(idn_common::epoch::still_to_come)
                    .unwrap_or(0),
            })
        })
        .collect()
}

/// [`observed`] of another machine than this one, its own copies only ([`Wanted::owns`]): it
/// has no say on another's, nor on this Site Manager's.
fn observed_own(
    status: &Value,
    fingerprint: &str,
    machine: &str,
    wanted: &Wanted,
) -> Vec<Observed> {
    let mut makes = observed(status, fingerprint, machine);
    makes.retain(|o| wanted.owns(fingerprint, &o.folder));
    makes
}

/// The copies in `rec` whose machine's clock is found ahead since `before`, as the log says it.
fn clocks_ahead(before: &Record, rec: &Record) -> Vec<String> {
    rec.copies
        .iter()
        .filter(|(f, s)| s.clock_ahead() && !before.copies.get(*f).is_some_and(Seen::clock_ahead))
        .map(|(_, s)| {
            format!(
                "cloud backup of {}: its last finished run is {} s ahead of the time here: taken \
                 as finished now (is that machine's clock right?)",
                s.said_as(),
                s.ahead - s.last_ok
            )
        })
        .collect()
}

/// An event to say.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Said {
    pub name: &'static str,
    pub level: &'static str,
    pub text: String,
    pub fields: Value,
}

const FAILED: &str = "cloud_backup_failed";
const OVERDUE: &str = "cloud_backup_overdue";

/// Whether a machine's answer says nothing of its copies: it holds files the settings copy
/// (`s`) and makes no copy, having no plan it can use (none can be sent it while the location
/// can't be used here; the first after that is still on its way, the answer older than it;
/// the plan's location hasn't reached it), not having lost its files.
fn without_plan(answer: &Value, s: &Settings) -> bool {
    answer["backup"].is_null() && machines::needs_plan(&answer["has"], s) == Some(true)
}

/// What was said of copy `s` (at `folder`) ended, it being let go of (`why`).
fn let_go(s: &Seen, folder: &str, why: &str, said: &mut Vec<Said>) {
    for (name, open) in [(FAILED, s.failing), (OVERDUE, s.overdue_at > 0)] {
        if open {
            let mut f = s.fields(folder);
            f["over"] = json!(true);
            f["gone"] = json!(true);
            said.push(Said {
                name,
                level: "ok",
                text: format!("cloud backup of {}: {why}", s.said_as()),
                fields: f,
            });
        }
    }
}

/// The backup of the Site Manager `fingerprint` on `machine` has no storage location to copy
/// to (`why`), or has one (`None`; also with the backup off: `on` false): said once, and its
/// end once.
fn without_location(
    rec: &mut Record,
    why: Option<&str>,
    on: bool,
    (fingerprint, machine): (&str, &str),
    now: u64,
) -> Option<Said> {
    if rec.no_location == why.is_some() {
        return None;
    }
    rec.no_location = why.is_some();
    // (Of the whole backup: the last run any copy finished.)
    let last_ok = rec.copies.values().map(|s| s.last_ok).max().unwrap_or(0);
    let mut f = json!({"machine": machine, "fingerprint": fingerprint, "job": "",
        "folder": "", "last_ok": last_ok});
    let (level, text) = match why {
        Some(why) => {
            f["error"] = json!(why);
            f["failed_at"] = json!(now);
            f["retry_at"] = json!(0);
            ("error", format!("cloud backup: nothing is copied: {why}"))
        }
        None => {
            f["over"] = json!(true);
            if on {
                ("ok", "cloud backup: it has a storage location".to_owned())
            } else {
                f["gone"] = json!(true);
                ("ok", "cloud backup: the backup is off".to_owned())
            }
        }
    };
    Some(Said {
        name: FAILED,
        level,
        text,
        fields: f,
    })
}

/// Whether a machine's answer says a restore (not a look) runs there: its copy is held
/// until it ends.
fn copy_held(answer: &Value) -> bool {
    answer["restore"]["running"]["mode"].is_string()
}

/// A machine whose answer says its library holds no files (`has.library` false) doesn't
/// make the library's copy for now, though it still lists it (the folder is there, with
/// other folders copied beside it): its runs move nothing.
fn drop_empty_library(makes: &mut Vec<Observed>, answer: &Value) {
    if answer["has"]["library"] == false {
        makes.retain(|o| o.job != idn_cloud::backup::LIBRARY_JOB);
    }
}

/// The parts (`recordings`, `settings`) a machine's status says it has nothing to copy of
/// because no program there has said where its folders are: its jobs with a `note` and no
/// folder.
fn untold_parts(status: &Value) -> Vec<String> {
    status["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|j| {
            j["folder"].as_str().is_none_or(str::is_empty)
                && j["note"].as_str().is_some_and(|n| !n.is_empty())
        })
        .filter_map(|j| j["name"].as_str().map(str::to_owned))
        .collect()
}

/// The copies of `rec` let go of that a machine can't make for now for want of a program's
/// word (`untold`: a machine's fingerprint and the part, whose jobs are `PART-PROGRAM`),
/// or Voice's ([`VOICE_JOB`] itself), once its recordings go to a storage location: the
/// machine says so itself in its status, which is not "its files are gone". What is at the
/// destination stays.
fn let_go_untold(rec: &mut Record, untold: &[(String, String)]) -> Vec<Said> {
    let mut said = Vec::new();
    let of = |s: &Seen| {
        untold.iter().any(|(fp, part)| {
            *fp == s.fingerprint
                && match s.job.as_str() {
                    // (No program's.)
                    VOICE_JOB => part == VOICE_JOB,
                    job => job
                        .strip_prefix(part.as_str())
                        .is_some_and(|rest| rest.starts_with('-')),
                }
        })
    };
    let gone: Vec<String> = rec
        .copies
        .iter()
        .filter(|(_, s)| of(s))
        .map(|(f, _)| f.clone())
        .collect();
    for f in gone {
        if let Some(s) = rec.copies.remove(&f) {
            let why = match s.job.as_str() {
                VOICE_JOB => "Voice sends its recordings to a storage location",
                _ => "no program on its machine has said where these files are",
            };
            let_go(&s, &f, why, &mut said);
        }
    }
    said
}

/// Whether machine `fp` makes a copy at `folder`, as it says (in `known`); `None` when it
/// doesn't say.
fn made(known: &[(String, Vec<Observed>)], fp: &str, folder: &str) -> Option<bool> {
    known
        .iter()
        .find(|(f, _)| f == fp)
        .map(|(_, l)| l.iter().any(|o| o.folder == folder))
}

/// One look: `rec` brought up to what the machines say now and what is said of it.
/// `known`: each machine whose copies are known now (its fingerprint, and every copy it
/// makes: none when it makes none); `members`: the fingerprints of the site's machines
/// (this Site Manager's too); `wanted`: what the settings copy; `on`: the backup is on;
/// `days`: the settings' `overdue_days`.
pub(super) fn step(
    rec: &mut Record,
    known: &[(String, Vec<Observed>)],
    members: &BTreeSet<String>,
    wanted: &Wanted,
    on: bool,
    now: u64,
    days: u32,
) -> Vec<Said> {
    let mut said = Vec::new();
    if !on {
        for (f, s) in std::mem::take(&mut rec.copies) {
            let_go(&s, &f, "the backup is off", &mut said);
        }
        return said;
    }
    // Copies no longer made: their machine gone from the site, or saying it doesn't
    // make them (one that finished, the settings still copying it, aside: its files are
    // gone, below); or not heard of for long.
    let gone: Vec<(String, &'static str)> = rec
        .copies
        .iter()
        .filter_map(|(f, s)| {
            if !members.contains(&s.fingerprint) {
                return Some((f.clone(), "its machine left the site"));
            }
            let made_now = made(known, &s.fingerprint, f);
            let files_gone = s.last_ok > 0 && wanted.wants(s, f);
            if made_now == Some(false) && !files_gone {
                return Some((f.clone(), "no longer copied"));
            }
            let why = if made_now == Some(false) {
                "no files on its machine for long"
            } else {
                "not heard of for long"
            };
            (made_now != Some(true) && now.saturating_sub(s.seen) >= FORGET_AFTER)
                .then(|| (f.clone(), why))
        })
        .collect();
    for (f, why) in gone {
        if let Some(s) = rec.copies.remove(&f) {
            let_go(&s, &f, why, &mut said);
        }
    }
    // Copies whose machine holds no files for them now (a disk not attached, a folder
    // emptied): kept, failing, said once; it ends when a run finishes after the files
    // are back. Let go of [`FORGET_AFTER`] after it was last made (above).
    for (f, s) in &mut rec.copies {
        match made(known, &s.fingerprint, f) {
            None => continue,
            Some(true) => {
                s.no_files = false;
                continue;
            }
            Some(false) => s.no_files = true,
        }
        let why = format!(
            "{} holds no files for {} now (its copy has some): a disk not attached, or the \
             folder emptied?",
            s.machine, s.job
        );
        if !s.failing {
            s.failing = true;
            s.failed_at = now;
            s.error.clone_from(&why);
            let mut fl = s.fields(f);
            fl["error"] = json!(why);
            fl["failed_at"] = json!(now);
            fl["retry_at"] = json!(0);
            fl["no_files"] = json!(true);
            said.push(Said {
                name: FAILED,
                level: "error",
                text: format!("cloud backup of {} failed: {why}", s.said_as()),
                fields: fl,
            });
        } else if s.error != why {
            s.error = why;
        }
    }
    for o in known.iter().flat_map(|(_, l)| l) {
        let s = rec.copies.entry(o.folder.clone()).or_insert_with(|| Seen {
            since: now,
            seen: now,
            ..Default::default()
        });
        s.job.clone_from(&o.job);
        s.machine.clone_from(&o.machine);
        s.fingerprint.clone_from(&o.fingerprint);
        if now.saturating_sub(s.seen) >= SEEN_STEP {
            s.seen = now;
        }
        s.finished(o.last_ok, now);
        // A failure said ends at the next finished run.
        if s.failing && s.last_ok > s.failed_at {
            s.failing = false;
            s.error.clear();
            let mut f = s.fields(&o.folder);
            f["over"] = json!(true);
            said.push(Said {
                name: FAILED,
                level: "ok",
                text: format!("cloud backup of {} finished again", s.said_as()),
                fields: f,
            });
        }
        // One starts at a failure after the last finished run: said once (its retries
        // failing again aren't).
        if !o.error.is_empty() && o.failed_at > s.last_ok {
            if !s.failing {
                s.failing = true;
                // (Never still to come: the next finished run would be before it.)
                s.failed_at = o.failed_at.min(now);
                s.error.clone_from(&o.error);
                let mut f = s.fields(&o.folder);
                f["error"] = json!(o.error);
                f["failed_at"] = json!(s.failed_at);
                f["retry_at"] = json!(o.retry_at);
                said.push(Said {
                    name: FAILED,
                    level: "error",
                    text: format!("cloud backup of {} failed: {}", s.said_as(), o.error),
                    fields: f,
                });
            } else if s.error != o.error {
                s.error.clone_from(&o.error);
            }
        }
    }
    // Overdue: every copy kept, heard from now or not (a machine offline goes overdue).
    for (folder, s) in &mut rec.copies {
        let late = days > 0 && {
            let from = if s.last_ok > 0 { s.last_ok } else { s.since };
            now.saturating_sub(from) >= u64::from(days) * DAY
        };
        if late && s.overdue_at == 0 {
            s.overdue_at = now;
            let mut f = s.fields(folder);
            f["days"] = json!(days);
            f["since"] = json!(s.since);
            let text = if s.last_ok > 0 {
                format!(
                    "cloud backup of {}: none finished for {} days",
                    s.said_as(),
                    now.saturating_sub(s.last_ok) / DAY
                )
            } else {
                format!(
                    "cloud backup of {}: none finished in the {} days since it began",
                    s.said_as(),
                    now.saturating_sub(s.since) / DAY
                )
            };
            said.push(Said {
                name: OVERDUE,
                level: "warning",
                text,
                fields: f,
            });
        } else if !late && s.overdue_at > 0 {
            let text = if days == 0 {
                format!("cloud backup of {}: no longer looked at", s.said_as())
            } else if s.last_ok >= s.overdue_at {
                format!("cloud backup of {} finished", s.said_as())
            } else {
                format!("cloud backup of {}: no longer overdue", s.said_as())
            };
            s.overdue_at = 0;
            let mut f = s.fields(folder);
            f["over"] = json!(true);
            said.push(Said {
                name: OVERDUE,
                level: "ok",
                text,
                fields: f,
            });
        }
    }
    said
}

impl State {
    /// What the copies did, read once from [`WATCH_FILE`]; whether it is known. (While the
    /// file can't be read it is tried again at the next look.)
    pub(super) fn cloud_record(&self) -> bool {
        if self.cloud.running.lock_ok().record.is_some() {
            return true;
        }
        // (Read outside the lock, which the status waits for.)
        let Some(rec) = load_record(&self.dir, self.log_name.as_deref()) else {
            return false;
        };
        self.cloud.running.lock_ok().record.get_or_insert(rec);
        true
    }

    /// Every few seconds ([`State::cloud_poll`]): what the copies say now, here and on
    /// each machine, looked at ([`step`]); what changed is kept and said as events. `s` the
    /// settings now, `broken` why their location can't be used here, if it can't.
    pub(super) fn cloud_watch(&self, s: &Settings, broken: Option<&str>) {
        let known = self.cloud_record();
        if let Some(why) = broken {
            // (Said once an outage, by the location, whoever uses it.)
            let e = idn_rclone::place::told(idn_rclone::place::Trouble::Refused, why);
            self.storage.here.report_failed(&s.location, &e);
        }
        // (Not known what was said before: looked at from none, each outage would be said
        // again, and the copies' last finished runs written over.)
        if !known {
            return;
        }
        // (One not in the list says nothing.)
        let listed = self.storage.here.locations().listed(&s.location);
        // (Nor does one whose settings were damaged: said of the whole backup too, or it
        // stayed off with no more than a line in the log.)
        let no_location = if s.damaged {
            Some(super::settings::DAMAGED)
        } else {
            broken.filter(|_| listed.is_none())
        };
        let now = idn_common::epoch::secs();
        let own = self.authority.ca_fingerprint();
        let devices: Vec<(String, String)> = self
            .authority
            .devices()
            .into_iter()
            .filter(|d| !d.revoked)
            .map(|d| (d.fingerprint, d.name))
            .collect();
        let mut members: BTreeSet<String> = devices.iter().map(|(fp, _)| fp.clone()).collect();
        members.insert(own.clone());
        let mut wanted = Wanted {
            // (As set, also when the location can't be used here: still wanted.)
            folder: s.on.then(|| s.rules.folder.clone()),
            parts: s.parts,
            machines: s.machines.clone(),
        };
        wanted.machines.insert(own.clone(), self.own_folder(s));
        wanted.machines.retain(|fp, _| self.copies_to(s, fp));
        let host = idn_open_protocol::discovery::hostname();
        // (The copy here is known once it followed the settings: none before that is not
        // "none made". Nor is one that can't be started without its location.)
        let followed = self.cloud.runner.followed();
        let status = self.cloud.runner.status();
        let here = observed(&status, &own, &host);
        let (said, changed, ahead, to_log) = {
            let mut c = self.cloud.running.lock_ok();
            if c.stopped {
                return;
            }
            let logged = std::mem::replace(&mut c.no_location, no_location.is_some());
            let to_log = no_location.filter(|_| !logged);
            // (Machines' parts no program there has told the folders of; here, Voice's
            // recordings once they go to a storage location.)
            let mut untold: Vec<(String, String)> = untold_parts(&status)
                .into_iter()
                .filter(|p| p == VOICE_JOB)
                .map(|p| (own.clone(), p))
                .collect();
            // (Nor those of this machine's programs before its Node handed any over: the
            // site put back from a backup, its Node not started yet.)
            if followed && !self.cloud.here.told() {
                let parts = [Part::Recordings, Part::Settings];
                untold.extend(parts.map(|p| (own.clone(), p.name().to_owned())));
            }
            let mut known: Vec<(String, Vec<Observed>)> = Vec::new();
            if followed && (broken.is_none() || !here.is_empty()) {
                known.push((own.clone(), here));
            }
            for (fp, m) in &c.machines {
                // (Only an answer saying how its copy does: not one that failed.)
                let Some(b) = m
                    .answer
                    .get("backup")
                    .filter(|_| m.answer["error"].is_null())
                else {
                    continue;
                };
                // (Nor one whose copy is held for a restore there: it makes none for
                // now, which is not "holds no files".)
                if copy_held(&m.answer) {
                    continue;
                }
                // (Nor one with files and no plan to copy them by, if it is to have one.)
                let to_have = broken.is_some() || wanted.machines.contains_key(fp);
                if to_have && without_plan(&m.answer, s) {
                    continue;
                }
                let name = devices
                    .iter()
                    .find(|(f, _)| f == fp)
                    .map(|(_, n)| n.clone())
                    .or_else(|| b["machine"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| fp.clone());
                let mut makes = observed_own(b, fp, &name, &wanted);
                drop_empty_library(&mut makes, &m.answer);
                known.push((fp.clone(), makes));
                untold.extend(untold_parts(b).into_iter().map(|p| (fp.clone(), p)));
            }
            let rec = c.record.get_or_insert_default();
            let before = rec.clone();
            let mut said = let_go_untold(rec, &untold);
            said.extend(without_location(
                rec,
                no_location,
                s.on,
                (own.as_str(), host.as_str()),
                now,
            ));
            said.extend(step(
                rec,
                &known,
                &members,
                &wanted,
                s.on,
                now,
                s.overdue_days,
            ));
            let changed = (*rec != before).then(|| rec.to_json());
            (said, changed, clocks_ahead(&before, rec), to_log)
        };
        if let Some(why) = to_log {
            self.log_named(&format!("cloud backup: nothing is copied: {why}"));
        }
        for line in ahead {
            self.log_named(&line);
        }
        if let Some(v) = changed {
            store_record(&self.dir, &v, self.log_name.as_deref());
        }
        for x in said {
            self.watch.events.emit(x.name, x.level, &x.text, x.fields);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::settings::NO_LOCATION;

    /// A record that can't be read (a folder in its place) is not an empty one, which would be
    /// saved over it.
    #[test]
    fn a_record_that_cant_be_read_is_not_none() {
        let dir = idn_common::testing::TempDir::new("cloud-watch-unread");
        let file = dir.join(WATCH_FILE);
        std::fs::create_dir(&file).unwrap();
        assert!(load_record(&dir, None).is_none());
        assert!(file.is_dir());
        std::fs::remove_dir(&file).unwrap();
        assert!(load_record(&dir, None).is_some());
    }

    #[test]
    fn a_library_with_no_files_is_not_a_copy_made() {
        let status = json!({"jobs": [
            {"name": "library", "folder": "IDN/library/Stage PC (3fa9c1)", "last_ok": 5},
            {"name": "recordings-desk", "folder": "IDN/recordings-desk/Stage PC (3fa9c1)",
             "last_ok": 5}]});
        let mut makes = observed(&status, FP, "Stage PC");
        drop_empty_library(&mut makes, &json!({"has": {"library": true}}));
        assert_eq!(makes.len(), 2);
        drop_empty_library(&mut makes, &json!({}));
        assert_eq!(makes.len(), 2);
        drop_empty_library(
            &mut makes,
            &json!({"has": {"library": false, "recordings": true}}),
        );
        assert_eq!(makes.len(), 1);
        assert_eq!(makes[0].job, "recordings-desk");
        // (So a copy that finished before is kept, failing: its machine holds no files.)
        assert_eq!(
            made(
                &[(FP.to_owned(), makes)],
                FP,
                "IDN/library/Stage PC (3fa9c1)"
            ),
            Some(false)
        );
    }

    #[test]
    fn a_copy_no_program_has_told_the_folder_of_is_let_go_not_failing() {
        let status = json!({"jobs": [
            {"name": "recordings", "folder": "", "note": "nothing to copy: no program"},
            {"name": "library", "folder": "IDN/library/Stage PC (3fa9c1)", "last_ok": 5}]});
        assert_eq!(untold_parts(&status), ["recordings"]);
        assert!(untold_parts(&json!({"jobs": [{"name": "library", "folder": "x"}]})).is_empty());
        let mut rec = Record::default();
        for (job, failing) in [
            ("recordings-desk", true),
            ("library", false),
            ("recordings", false),
        ] {
            let folder = format!("IDN/{job}/Stage PC (3fa9c1)");
            let s = Seen::from_json(&json!({"job": job, "machine": "Stage PC",
                "fingerprint": FP, "last_ok": 5, "failing": failing}));
            rec.copies.insert(folder, s);
        }
        let untold = [(FP.to_owned(), "recordings".to_owned())];
        let said = let_go_untold(&mut rec, &untold);
        let left: Vec<&str> = rec.copies.values().map(|s| s.job.as_str()).collect();
        assert_eq!(left, ["library", "recordings"], "only that part's jobs");
        // What was said of it failing is ended.
        assert_eq!(said.len(), 1);
        assert_eq!((said[0].name, said[0].level), (FAILED, "ok"));
        assert_eq!(said[0].fields["gone"], true);
        // Another machine's are kept.
        assert!(let_go_untold(&mut rec, &[("other".to_owned(), "library".to_owned())]).is_empty());
        assert_eq!(rec.copies.len(), 2);
    }

    /// Voice's recordings, copied before, sent to a storage location since: their copy is
    /// let go of, a failure said of it ended.
    #[test]
    fn voices_recordings_sent_to_a_location_are_let_go_not_failing() {
        let status = json!({"jobs": [{"name": VOICE_JOB, "folder": "",
            "note": "nothing to copy: Voice sends its recordings to a storage location"}]});
        let untold: Vec<(String, String)> = untold_parts(&status)
            .into_iter()
            .map(|p| (FP.to_owned(), p))
            .collect();
        let mut rec = Record::default();
        for job in [VOICE_JOB, "recordings-desk"] {
            let s = Seen::from_json(&json!({"job": job, "machine": "Stage PC",
                "fingerprint": FP, "last_ok": 5, "failing": true}));
            rec.copies.insert(format!("IDN/{job}/Stage PC (3fa9c1)"), s);
        }
        let said = let_go_untold(&mut rec, &untold);
        assert_eq!(said.len(), 1);
        assert!(
            said[0].text.contains("storage location"),
            "{}",
            said[0].text
        );
        let left: Vec<&str> = rec.copies.values().map(|s| s.job.as_str()).collect();
        assert_eq!(left, ["recordings-desk"]);
    }

    #[test]
    fn a_copy_held_for_a_restore_is_not_one_with_no_files() {
        let held = json!({"backup": null, "restore": {"running": {"do": "start",
            "job": "library", "mode": "replace"}, "last": null}});
        assert!(copy_held(&held));
        let look = json!({"backup": null, "restore": {"running": {"do": "look",
            "job": "library", "mode": null}, "last": null}});
        assert!(!copy_held(&look));
        assert!(!copy_held(
            &json!({"backup": null, "restore": {"running": null}})
        ));
    }

    const FP: &str = "3fa9c1aa";
    const FOLDER: &str = "IDN/library/Stage PC (3fa9c1)";

    fn members() -> BTreeSet<String> {
        [FP.to_owned()].into()
    }

    /// A machine's status with its library job, as `idn_cloud::Backup::status` gives it.
    fn status(last_ok: u64, failed_at: u64, error: &str) -> Value {
        json!({"location": "loc-1", "machine": "Stage PC (3fa9c1)", "jobs": [
            {"name": "library", "folder": FOLDER, "running": false, "last_ok": last_ok,
                "last_error": error, "location_failed": false, "failed_at": failed_at,
                "bytes": 0, "files": 0, "retry_at": 0, "warning": ""}]})
    }

    /// The settings copying the library and recordings into `IDN`.
    fn wanted() -> Wanted {
        Wanted {
            folder: Some("IDN".into()),
            parts: Parts::default(),
            machines: [(FP.to_owned(), "Stage PC (3fa9c1)".to_owned())].into(),
        }
    }

    fn look(rec: &mut Record, st: &Value, now: u64, days: u32) -> Vec<Said> {
        let known = vec![(FP.to_owned(), observed(st, FP, "Stage PC"))];
        step(rec, &known, &members(), &wanted(), true, now, days)
    }

    /// The machine says it makes no copy (it holds nothing: no plan, no jobs).
    fn holds_nothing(rec: &mut Record, w: &Wanted, now: u64, days: u32) -> Vec<Said> {
        step(
            rec,
            &[(FP.to_owned(), vec![])],
            &members(),
            w,
            true,
            now,
            days,
        )
    }

    fn names(said: &[Said]) -> Vec<(&str, &str)> {
        said.iter().map(|s| (s.name, s.level)).collect()
    }

    #[test]
    fn a_failure_said_once_and_its_end_when_it_finishes() {
        let mut rec = Record::default();
        let t = 1_000_000;
        assert!(look(&mut rec, &status(t - 100, 0, ""), t, 2).is_empty());
        // It fails: said, with the reason.
        let said = look(
            &mut rec,
            &status(t - 100, t + 10, "the location: 403 Forbidden"),
            t + 20,
            2,
        );
        assert_eq!(names(&said), [(FAILED, "error")]);
        assert_eq!(said[0].fields["error"], "the location: 403 Forbidden");
        assert_eq!(said[0].fields["folder"], FOLDER);
        assert_eq!(said[0].fields["machine"], "Stage PC");
        assert!(said[0].text.contains("403 Forbidden"), "{}", said[0].text);
        // Its retries failing again: not said again.
        assert!(
            look(
                &mut rec,
                &status(t - 100, t + 80, "the location: 403 Forbidden"),
                t + 90,
                2
            )
            .is_empty()
        );
        assert!(look(&mut rec, &status(t - 100, t + 200, "timed out"), t + 210, 2).is_empty());
        assert_eq!(rec.copies[FOLDER].error, "timed out");
        // It finishes: the end said, once.
        let said = look(&mut rec, &status(t + 300, 0, ""), t + 310, 2);
        assert_eq!(names(&said), [(FAILED, "ok")]);
        assert_eq!(said[0].fields["over"], true);
        assert!(look(&mut rec, &status(t + 300, 0, ""), t + 320, 2).is_empty());
        // Its last failure kept for the status.
        let all = rec.copies_json();
        let c = &all[0];
        assert_eq!(
            (c["failing"].clone(), c["failed_at"].clone()),
            (json!(false), json!(t + 10))
        );
    }

    /// The location's outage is the location's to say: no copy fails for it, though each
    /// goes overdue in the end.
    #[test]
    fn a_locations_outage_is_no_copys_failure() {
        let mut rec = Record::default();
        let t = 20 * DAY;
        let mut st = status(t - 100, t + 10, "the location: not reached");
        st["jobs"][0]["location_failed"] = json!(true);
        assert!(look(&mut rec, &st, t + 20, 2).is_empty());
        assert!(!rec.copies[FOLDER].failing);
        let said = look(&mut rec, &st, t + 2 * DAY, 2);
        assert_eq!(names(&said), [(OVERDUE, "warning")]);
    }

    #[test]
    fn no_location_to_copy_to_is_said_once_and_its_end() {
        let mut rec = Record::default();
        let of = (FP, "Stage PC");
        look(&mut rec, &status(5, 0, ""), 6, 2);
        assert!(without_location(&mut rec, None, true, of, 7).is_none());
        let said = without_location(&mut rec, Some(NO_LOCATION), true, of, 8).unwrap();
        assert_eq!((said.name, said.level), (FAILED, "error"));
        assert_eq!(
            said.fields,
            json!({"machine": "Stage PC", "fingerprint": FP, "job": "", "folder": "",
                "last_ok": 5, "error": NO_LOCATION, "failed_at": 8, "retry_at": 0})
        );
        // Not again, a restart between or not.
        let mut rec = Record::from_json(&rec.to_json());
        assert!(without_location(&mut rec, Some(NO_LOCATION), true, of, 9).is_none());
        // One set: its end. Turned off: that, too, and `gone`.
        for on in [true, false] {
            let said = without_location(&mut rec, None, on, of, 10).unwrap();
            assert_eq!((said.name, said.level), (FAILED, "ok"));
            assert_eq!(said.fields["over"], true);
            assert_eq!(said.fields["gone"] == true, !on);
            assert!(without_location(&mut rec, None, on, of, 11).is_none());
            without_location(&mut rec, Some("gone"), true, of, 12).unwrap();
        }
    }

    /// A machine that says another's copy finished isn't heard on it: the other's failure
    /// stays, and it goes overdue.
    #[test]
    fn a_machine_has_no_say_on_anothers_copy() {
        const LOBBY: &str = "aaaaaabb";
        let mut w = wanted();
        w.machines.insert(LOBBY.into(), "Lobby (aaaaaa)".into());
        let members = [FP.to_owned(), LOBBY.to_owned()].into();
        let t = 20 * DAY;
        let theirs = json!({"jobs": [
            {"name": "library", "folder": FOLDER, "last_ok": t + 60},
            {"name": "library", "folder": "IDN/library/Lobby (aaaaaa)", "last_ok": t + 50}]});
        let mut rec = Record::default();
        let mut at = |now: u64| {
            let mine = status(t - 100, t + 10, "403 Forbidden");
            let known = [
                (FP.to_owned(), observed_own(&mine, FP, "Stage PC", &w)),
                (LOBBY.to_owned(), observed_own(&theirs, LOBBY, "Lobby", &w)),
            ];
            let said = step(&mut rec, &known, &members, &w, true, now, 2);
            (said, rec.copies[FOLDER].clone())
        };
        let (said, copy) = at(t + 70);
        assert_eq!(names(&said), [(FAILED, "error")]);
        assert_eq!(said[0].fields["fingerprint"], FP);
        assert_eq!((copy.fingerprint.as_str(), copy.last_ok), (FP, t - 100));
        let (said, copy) = at(t + 2 * DAY);
        assert!(copy.failing);
        assert_eq!(names(&said), [(OVERDUE, "warning")]);
        assert_eq!(said[0].fields["fingerprint"], FP);
        // Its own is heard.
        assert_eq!(rec.copies["IDN/library/Lobby (aaaaaa)"].last_ok, t + 50);
        // A folder of its name anywhere but in a job's of the plan is none of its copies.
        for (folder, own) in [
            ("IDN/recordings-desk/Lobby (aaaaaa)", true),
            ("Other/library/Lobby (aaaaaa)", false),
            ("IDN/library/x/Lobby (aaaaaa)", false),
            ("IDN/Lobby (aaaaaa)", false),
            ("Lobby (aaaaaa)", false),
        ] {
            assert_eq!(w.owns(LOBBY, folder), own, "{folder}");
        }
        assert!(!w.owns("cccccccc", FOLDER), "one with no folder kept");
        w.folder = Some(String::new());
        assert!(w.owns(LOBBY, "library/Lobby (aaaaaa)"), "at the top");
    }

    /// A finished run still to come (the machine's clock is ahead) counts as finished when it
    /// was heard of, and no later: the copy fails and goes overdue as any other.
    #[test]
    fn a_finished_run_still_to_come_is_held_to_now() {
        let year = 365 * DAY;
        let mut rec = Record::default();
        let t = 20 * DAY;
        assert!(look(&mut rec, &status(t + year, 0, ""), t, 2).is_empty());
        assert_eq!(rec.copies[FOLDER].last_ok, t);
        // Said in the log once, a restart between or not.
        let first = clocks_ahead(&Record::default(), &rec);
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("library on Stage PC"), "{first:?}");
        let mut rec = Record::from_json(&rec.to_json());
        let before = rec.clone();
        assert!(look(&mut rec, &status(t + year, 0, ""), t + DAY, 2).is_empty());
        assert_eq!(rec.copies[FOLDER].last_ok, t, "the same run, no later one");
        assert!(clocks_ahead(&before, &rec).is_empty());
        let said = look(&mut rec, &status(t + year, 0, ""), t + 2 * DAY, 2);
        assert_eq!(names(&said), [(OVERDUE, "warning")]);
        // It fails, by the same clock: said, and not still to come.
        let now = t + 2 * DAY + 60;
        let failed = status(t + year, now + year, "403 Forbidden");
        let said = look(&mut rec, &failed, now, 2);
        assert_eq!(names(&said), [(FAILED, "error")]);
        assert_eq!(said[0].fields["failed_at"], now);
        // Its next finished run ends both.
        let said = look(&mut rec, &status(now + year + 60, 0, ""), now + 60, 2);
        assert_eq!(names(&said), [(FAILED, "ok"), (OVERDUE, "ok")]);
        assert_eq!(rec.copies[FOLDER].last_ok, now + 60);
        // Its clock put right: its failures and runs count as before.
        let said = look(&mut rec, &status(0, now + 90, "403"), now + 100, 2);
        assert_eq!(names(&said), [(FAILED, "error")]);
        look(&mut rec, &status(now + 200, 0, ""), now + 210, 2);
        let s = &rec.copies[FOLDER];
        assert_eq!((s.last_ok, s.ahead, s.failing), (now + 200, 0, false));
        // A little ahead: held too, not worth a line.
        let before = rec.clone();
        look(&mut rec, &status(now + 400, 0, ""), now + 390, 2);
        assert_eq!(rec.copies[FOLDER].last_ok, now + 390);
        assert!(clocks_ahead(&before, &rec).is_empty());
    }

    #[test]
    fn overdue_said_once_a_spell() {
        let mut rec = Record::default();
        let t = 10 * DAY;
        assert!(look(&mut rec, &status(t - DAY, 0, ""), t, 2).is_empty());
        // Two days after its last finished run: overdue, once.
        let said = look(&mut rec, &status(t - DAY, 0, ""), t + DAY, 2);
        assert_eq!(names(&said), [(OVERDUE, "warning")]);
        assert_eq!(said[0].fields["days"], 2);
        assert!(
            said[0].text.contains("none finished for 2 days"),
            "{}",
            said[0].text
        );
        assert!(look(&mut rec, &status(t - DAY, 0, ""), t + DAY + 60, 2).is_empty());
        // A restart: the record read back keeps it said, and the last run.
        let mut back = Record::from_json(&rec.to_json());
        assert_eq!(back, rec);
        assert!(look(&mut back, &status(0, 0, ""), t + DAY + 120, 2).is_empty());
        assert_eq!(back.copies[FOLDER].last_ok, t - DAY);
        // It finishes: over.
        let said = look(&mut back, &status(t + 2 * DAY, 0, ""), t + 2 * DAY + 5, 2);
        assert_eq!(names(&said), [(OVERDUE, "ok")]);
        assert!(said[0].text.ends_with("finished"), "{}", said[0].text);
        // 0: not looked at.
        let mut rec = Record::default();
        look(&mut rec, &status(1, 0, ""), 1, 0);
        assert!(look(&mut rec, &status(1, 0, ""), 100 * DAY, 0).is_empty());
    }

    #[test]
    fn a_copy_that_never_finished_goes_overdue_from_its_start() {
        let mut rec = Record::default();
        let t = 5 * DAY;
        assert!(look(&mut rec, &status(0, 0, ""), t, 3).is_empty());
        assert!(look(&mut rec, &status(0, 0, ""), t + 2 * DAY, 3).is_empty());
        let said = look(&mut rec, &status(0, 0, ""), t + 3 * DAY, 3);
        assert_eq!(names(&said), [(OVERDUE, "warning")]);
        assert!(said[0].text.contains("since it began"), "{}", said[0].text);
    }

    #[test]
    fn a_machine_offline_keeps_its_copies_and_one_gone_is_let_go_of() {
        let mut rec = Record::default();
        let t = 20 * DAY;
        look(&mut rec, &status(t, t + 1, "unreachable"), t + 2, 2);
        assert!(rec.copies[FOLDER].failing);
        // Not heard from (offline since a restart): kept, and goes overdue.
        let said = step(&mut rec, &[], &members(), &wanted(), true, t + 2 * DAY, 2);
        assert_eq!(names(&said), [(OVERDUE, "warning")]);
        assert!(!rec.copies[FOLDER].no_files);
        // It says it no longer makes that copy, the settings no longer copying its
        // library: what was said ends, `gone`.
        let off = Wanted {
            parts: Parts {
                library: false,
                ..Default::default()
            },
            ..wanted()
        };
        let said = holds_nothing(&mut rec, &off, t + 2 * DAY + 5, 2);
        assert_eq!(names(&said), [(FAILED, "ok"), (OVERDUE, "ok")]);
        assert!(said.iter().all(|s| s.fields["gone"] == true));
        assert!(rec.copies.is_empty());
        // A machine that left the site; the backup turned off.
        let t = t + 3 * DAY;
        assert!(look(&mut rec, &status(t, 0, ""), t, 2).is_empty());
        assert_eq!(rec.copies.len(), 1);
        assert!(step(&mut rec, &[], &BTreeSet::new(), &wanted(), true, t, 2).is_empty());
        assert!(rec.copies.is_empty());
        look(&mut rec, &status(t, t + 1, "unreachable"), t + 2, 2);
        let said = step(&mut rec, &[], &members(), &wanted(), false, t + 3, 2);
        assert_eq!(names(&said), [(FAILED, "ok")]);
        assert!(
            said[0].text.contains("the backup is off"),
            "{}",
            said[0].text
        );
        assert!(rec.copies.is_empty());
        // One not heard of for long: let go of; one heard of now never is.
        look(&mut rec, &status(t, 0, ""), t, 0);
        assert!(look(&mut rec, &status(t, 0, ""), t + FORGET_AFTER, 0).is_empty());
        assert_eq!(rec.copies.len(), 1);
        step(
            &mut rec,
            &[],
            &members(),
            &wanted(),
            true,
            t + 2 * FORGET_AFTER,
            0,
        );
        assert!(rec.copies.is_empty());
    }

    #[test]
    fn a_machine_that_lost_its_files_keeps_its_copy_failing() {
        let mut rec = Record::default();
        let t = 30 * DAY;
        assert!(look(&mut rec, &status(t - 100, 0, ""), t, 2).is_empty());
        // Its library gone (a disk not attached): no job listed, the copy kept, failing
        // with the reason, said once.
        let said = holds_nothing(&mut rec, &wanted(), t + 10, 2);
        assert_eq!(names(&said), [(FAILED, "error")]);
        let why = "Stage PC holds no files for library now (its copy has some): a disk not \
                   attached, or the folder emptied?";
        assert_eq!(said[0].fields["error"], why);
        assert_eq!(said[0].fields["no_files"], true);
        assert_eq!(said[0].fields["failed_at"], t + 10);
        assert_eq!(said[0].fields["last_ok"], t - 100);
        assert_eq!(said[0].fields["folder"], FOLDER);
        let all = rec.copies_json();
        let c = &all[0];
        assert_eq!(c["failing"], true);
        assert_eq!(c["no_files"], true);
        assert_eq!(c["last_error"], why);
        assert_eq!(c["last_ok"], t - 100);
        assert_eq!(c["since"], t);
        // Still so: not said again, the record unchanged (not written at each look).
        let before = rec.clone();
        assert!(holds_nothing(&mut rec, &wanted(), t + 20, 2).is_empty());
        assert_eq!(rec, before);
        // A restart of the Site Manager: read back, nothing said again.
        let mut rec = Record::from_json(&rec.to_json());
        assert_eq!(rec, before);
        assert!(holds_nothing(&mut rec, &wanted(), t + 30, 2).is_empty());
        // It goes overdue as any other.
        let said = holds_nothing(&mut rec, &wanted(), t - 100 + 2 * DAY, 2);
        assert_eq!(names(&said), [(OVERDUE, "warning")]);
        // Its files back, the copy listed again (a new copy knows no run of before):
        // still failing until a run finishes.
        let back = t + 2 * DAY;
        assert!(look(&mut rec, &status(0, 0, ""), back, 2).is_empty());
        assert!(!rec.copies[FOLDER].no_files);
        assert!(rec.copies[FOLDER].failing);
        assert_eq!(rec.copies[FOLDER].last_ok, t - 100);
        let said = look(&mut rec, &status(back + 60, 0, ""), back + 70, 2);
        assert_eq!(names(&said), [(FAILED, "ok"), (OVERDUE, "ok")]);
        assert!(said.iter().all(|s| s.fields["over"] == true));
        assert!(said.iter().all(|s| s.fields.get("gone").is_none()));
        assert!(!rec.copies[FOLDER].failing);
    }

    #[test]
    fn a_copy_never_finished_or_not_copied_any_more_is_let_go_of() {
        let t = 40 * DAY;
        // A machine that never had a copy and holds nothing: not listed.
        let mut rec = Record::default();
        assert!(holds_nothing(&mut rec, &wanted(), t, 2).is_empty());
        assert!(rec.copies.is_empty());
        // One that never finished: let go of, as before.
        assert!(look(&mut rec, &status(0, 0, ""), t, 2).is_empty());
        assert!(holds_nothing(&mut rec, &wanted(), t + 5, 2).is_empty());
        assert!(rec.copies.is_empty());
        // One that finished, failing for its files gone: let go of when the settings no
        // longer copy it (its job off, or the plan's folder changed), what was said
        // ended.
        for w in [
            Wanted {
                parts: Parts {
                    library: false,
                    ..Default::default()
                },
                ..wanted()
            },
            Wanted {
                folder: Some("Backups".into()),
                ..wanted()
            },
            Wanted {
                folder: None,
                ..wanted()
            },
        ] {
            look(&mut rec, &status(t, 0, ""), t + 10, 2);
            let said = holds_nothing(&mut rec, &wanted(), t + 20, 2);
            assert_eq!(names(&said), [(FAILED, "error")]);
            let said = holds_nothing(&mut rec, &w, t + 30, 2);
            assert_eq!(names(&said), [(FAILED, "ok")], "{w:?}");
            assert_eq!(said[0].fields["gone"], true);
            assert!(rec.copies.is_empty());
        }
        // Not heard of for long: let go of.
        look(&mut rec, &status(t, 0, ""), t + 10, 0);
        holds_nothing(&mut rec, &wanted(), t + 20, 0);
        assert_eq!(rec.copies.len(), 1);
        let said = holds_nothing(&mut rec, &wanted(), t + 10 + FORGET_AFTER, 0);
        assert_eq!(names(&said), [(FAILED, "ok")]);
        assert!(
            said[0].text.contains("no files on its machine for long"),
            "{}",
            said[0].text
        );
        assert!(rec.copies.is_empty());
    }

    /// A machine that holds files and makes no copy has no plan it can use (none sent yet, or
    /// its location not there): its files aren't gone.
    #[test]
    fn a_machine_without_a_plan_has_not_lost_its_files() {
        let s = Settings::default();
        assert!(without_plan(
            &json!({"backup": null, "has": {"library": true}}),
            &s
        ));
        assert!(!without_plan(
            &json!({"backup": null, "has": {"library": false}}),
            &s
        ));
        assert!(!without_plan(
            &json!({"backup": {"jobs": []}, "has": {"library": true}}),
            &s
        ));
    }

    #[test]
    fn the_settings_say_which_copies_they_make() {
        let w = wanted();
        let copy = |job: &str, fp: &str| Seen {
            job: job.into(),
            fingerprint: fp.into(),
            ..Default::default()
        };
        assert!(w.wants(&copy("library", FP), FOLDER));
        assert!(w.wants(
            &copy("recordings-desk", FP),
            "IDN/recordings-desk/Stage PC (3fa9c1)"
        ));
        // Another machine's folder, a machine without one, the site's backups.
        assert!(!w.wants(&copy("library", FP), "IDN/library/Lobby (aaaaaa)"));
        assert!(!w.wants(&copy("library", "bbbbbbbb"), FOLDER));
        assert!(!w.wants(&copy("site", FP), "IDN/site/Stage PC (3fa9c1)"));
        let off = Wanted {
            parts: Parts {
                recordings: false,
                ..Default::default()
            },
            ..wanted()
        };
        assert!(!off.wants(
            &copy("recordings-desk", FP),
            "IDN/recordings-desk/Stage PC (3fa9c1)"
        ));
    }
}
