//! A restore from the cloud backup (idn-site-manager.md §SM.8.2): `cloud_backup_restore
//! {do, job, machine?, mode?, as_of?}` brings one copy back ([`idn_cloud::restore`]).
//!
//! - **The site's backups** (job `site`): restored here, on a thread of its own, one at a
//!   time, into the scheduled backups' folder; the files fetched are site backups like any
//!   other, applied only by a site restore (`POST /api/v1/restore`). What a replace puts
//!   aside goes into [`REPLACED_DIR`] there, which the copies and the backups' list leave
//!   out. While it runs, the copy of that folder to the cloud waits ([`Restoring::hold`]).
//!   The last one is kept in [`RESTORE_FILE`]; its rclone, if one is needed, works in
//!   [`RESTORE_WORK`], removed after. The Site Manager's stop stops it.
//! - **A machine's copy** (its library, its recordings): passed on to that machine as a
//!   [`idn_cloud::LINK_CLOUD`] item `{"restore": {…}}` ([`relay_body`]), which does it
//!   itself; each answer it gives carries its `restore`, kept with its other answers. The
//!   item of a look or a start carries the plan, its sign-in with it, for that one alone
//!   (the machine doesn't keep it): a machine that holds nothing yet was sent none.
//! - Voice's recordings are not restored this way: Voice only keeps recordings its
//!   database knows, so they come back with a restore of the site.
//!
//! A restore that ended is said once ([`event_of`]): `cloud_backup_restored`, or
//! `cloud_backup_restore_failed` when it couldn't be done or some files couldn't; a look,
//! or one stopped, is not said.

use super::*;
use idn_cloud::restore::{Ask, LibraryHost, Mode, Plain, Progress, REPLACED_DIR};

/// The last restore here, in the Site Manager's folder.
pub(super) const RESTORE_FILE: &str = "cloud-backup-restore.json";
/// The restore's rclone's working folder in the Site Manager's folder: made for each run
/// and removed after; left out of site backups (and, by its ending, of the store).
pub(crate) const RESTORE_WORK: &str = "cloud-restore.tmp";
/// The job of the site's backups.
pub(super) const SITE_JOB: &str = "site";
/// The jobs a machine copies, which it restores itself.
const MACHINE_JOBS: [&str; 3] = [
    idn_cloud::backup::LIBRARY_JOB,
    "recordings-switcher",
    "recordings-desk",
];
/// Why Voice's recordings are not restored here.
const VOICE_REFUSED: &str = "Voice's recordings come back with a restore of the site: Voice only \
                             keeps recordings its database knows";

/// The `site` job: the scheduled backups' folder `source`, without a backup being written
/// nor what a restore put aside.
pub(super) fn site_job(source: PathBuf) -> Job {
    Job {
        name: SITE_JOB.into(),
        source,
        exclude: vec!["*.part".into(), format!("/{REPLACED_DIR}/**")],
    }
}

/// What a restore is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Look,
    Start,
    Stop,
}

impl Act {
    fn name(self) -> &'static str {
        match self {
            Act::Look => "look",
            Act::Start => "start",
            Act::Stop => "stop",
        }
    }
}

/// A `cloud_backup_restore` as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Asked {
    act: Act,
    job: String,
    /// A machine's fingerprint or folder's name; "" none.
    machine: String,
    /// Starting only.
    mode: Option<Mode>,
    as_of: Option<String>,
}

/// Whether `s` is a day written `YYYY-MM-DD`.
fn day_ok(s: &str) -> bool {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !(digits(0..4) && digits(5..7) && digits(8..10)) {
        return false;
    }
    let m: u32 = s[5..7].parse().unwrap_or(0);
    let d: u32 = s[8..10].parse().unwrap_or(0);
    (1..=12).contains(&m) && (1..=31).contains(&d)
}

/// The command's body read and checked.
fn parse(v: &Value) -> Result<Asked, String> {
    let text = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
    let act = match text("do").as_str() {
        "look" => Act::Look,
        "start" => Act::Start,
        "stop" => Act::Stop,
        _ => return Err("do: look, start or stop".into()),
    };
    let mode = match act {
        Act::Start => Some(
            Mode::from_name(&text("mode"))
                .ok_or("mode: merge or replace (what becomes of what is here)")?,
        ),
        _ => None,
    };
    let as_of = match text("as_of") {
        d if d.is_empty() => None,
        d if day_ok(&d) => Some(d),
        _ => return Err("as_of: a day, written YYYY-MM-DD".into()),
    };
    let job = text("job");
    if job.is_empty() && act != Act::Stop {
        return Err(format!(
            "job: the copy to restore ({SITE_JOB}, {})",
            MACHINE_JOBS.join(", ")
        ));
    }
    Ok(Asked {
        act,
        job,
        machine: text("machine"),
        mode,
        as_of,
    })
}

/// Whether `a` is done here (the site's backups, the library served with the Site
/// Manager) rather than by a machine.
fn is_here(a: &Asked) -> Result<bool, String> {
    if a.job == SITE_JOB || (a.job.is_empty() && a.machine.is_empty()) {
        return Ok(true);
    }
    if a.job == "recordings-voice" {
        return Err(VOICE_REFUSED.into());
    }
    if !a.job.is_empty() && !MACHINE_JOBS.contains(&a.job.as_str()) {
        return Err(format!(
            "job: {} is no copy that can be restored ({SITE_JOB}, {})",
            a.job,
            MACHINE_JOBS.join(", ")
        ));
    }
    if a.machine.is_empty() {
        // (A library with no machine named: the one served with the Site Manager.)
        if a.job == idn_cloud::backup::LIBRARY_JOB {
            return Ok(true);
        }
        return Err(
            "machine: the machine whose copy it is (its folder's name or its fingerprint)".into(),
        );
    }
    Ok(false)
}

/// The machine named `name` (its fingerprint or its folder's name) among the machines'
/// folders: (fingerprint, folder).
fn machine_of(machines: &BTreeMap<String, String>, name: &str) -> Option<(String, String)> {
    if let Some(f) = machines.get(name) {
        return Some((name.to_owned(), f.clone()));
    }
    machines
        .iter()
        .find(|(_, f)| f.as_str() == name)
        .or_else(|| machines.iter().find(|(_, f)| f.eq_ignore_ascii_case(name)))
        .map(|(fp, f)| (fp.clone(), f.clone()))
}

/// The item a machine is sent for `a`; `plan`: where the copy is, with the sign-in, for a
/// look or a start (`None`: the machine uses the plan it holds).
fn relay_body(a: &Asked, plan: Option<&Plan>) -> Value {
    let mut r = match a.act {
        Act::Look => json!({"do": "look", "job": a.job, "as_of": a.as_of}),
        Act::Start => json!({"do": "start", "job": a.job,
            "mode": a.mode.map(Mode::name), "as_of": a.as_of}),
        Act::Stop => json!({"do": "stop"}),
    };
    if a.act != Act::Stop
        && let Some(p) = plan
    {
        r["plan"] = p.to_json();
    }
    json!({ "restore": r })
}

/// `body` sent to machine `fp`: its answer, or the sentence it refused with.
fn relay(link: &dyn crate::machine_ops::LinkSide, fp: &str, body: &Value) -> Result<Value, String> {
    match link.request(
        fp,
        idn_cloud::LINK_CLOUD,
        body.to_string().into_bytes(),
        MACHINE_WAIT,
    ) {
        Ok((st, b)) if st == idn_link::wire::ST_OK => {
            Ok(serde_json::from_slice(&b).unwrap_or(Value::Null))
        }
        Ok((_, b)) => {
            let why = String::from_utf8_lossy(&b).trim().to_owned();
            Err(if why.is_empty() {
                "the machine refused".into()
            } else {
                why
            })
        }
        Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(
            "no answer in time: the machine may have just gone (it shows as offline within a \
             minute)"
                .into(),
        ),
        Err(e) => Err(e.to_string()),
    }
}

/// Whether a machine's answer says a restore (or a look) runs there.
pub(super) fn restore_running(answer: &Value) -> bool {
    answer["restore"]["running"].is_object()
}

/// A machine's answer taken in: its `restore`, and the rest as a periodic one's when it
/// carries the backup's status too (an answer without it leaves that as it was).
pub(super) fn take_answer(m: &mut Machine, answer: Value) {
    if answer.get("backup").is_some() {
        if answer["has"].is_object() {
            m.has = answer["has"].clone();
        }
        m.answer = answer;
    } else if let Some(r) = answer.get("restore") {
        if !m.answer.is_object() {
            m.answer = json!({});
        }
        m.answer["restore"] = r.clone();
    }
}

/// The last restore a machine's `answer` says, when it is news: one that ended (its
/// `ended` changed) since the last answer seen (`seen`, which is updated); with none seen
/// before, only one that ended once this Site Manager ran (`since`).
pub(super) fn restore_news(seen: &mut Option<u64>, since: u64, answer: &Value) -> Option<Value> {
    let r = answer.get("restore").filter(|r| r.is_object())?;
    let last = &r["last"];
    let ended = last["ended"].as_u64().unwrap_or(0);
    let before = seen.replace(ended);
    if ended == 0 || before == Some(ended) || (before.is_none() && ended < since) {
        return None;
    }
    Some(last.clone())
}

/// The event for a restore's `last` (the machine's folder's name, "" here; its
/// fingerprint): none for a look or one stopped.
fn event_of(
    last: &Value,
    machine: &str,
    fp: &str,
) -> Option<(&'static str, &'static str, String, Value)> {
    let done = &last["done"];
    if last["do"] != "start" || last["stopped"] == true || done["stopped"] == true {
        return None;
    }
    let n = |k: &str| done[k].as_u64().unwrap_or(0);
    let count = |k: &str| {
        done[format!("{k}_count").as_str()]
            .as_u64()
            .unwrap_or_else(|| done[k].as_array().map_or(0, |a| a.len() as u64))
    };
    let error = last["error"].as_str().unwrap_or("").to_owned();
    let (failed, beside) = (count("failed"), count("beside"));
    let f = json!({"job": last["job"], "machine": machine, "fingerprint": fp,
        "mode": last["mode"], "as_of": last["as_of"], "fetched": n("fetched"),
        "bytes": n("bytes"), "aside": n("aside"), "beside_count": beside,
        "failed_count": failed, "error": error});
    let job = last["job"].as_str().unwrap_or("");
    let who = if machine.is_empty() {
        "the Site Manager"
    } else {
        machine
    };
    if !error.is_empty() {
        let text = format!("cloud restore of {job} on {who} failed: {error}");
        return Some(("cloud_backup_restore_failed", "error", text, f));
    }
    if failed > 0 {
        let text = format!(
            "cloud restore of {job} on {who}: {failed} files couldn't be restored ({} fetched)",
            n("fetched")
        );
        return Some(("cloud_backup_restore_failed", "error", text, f));
    }
    let text = format!(
        "cloud restore of {job} on {who} ({}): {} files fetched ({} bytes), {} put aside, {} \
         beside files here",
        last["mode"].as_str().unwrap_or(""),
        n("fetched"),
        n("bytes"),
        n("aside"),
        beside
    );
    Some(("cloud_backup_restored", "info", text, f))
}

/// `cloud.restore` for the status: `{"site": the one here, "machines": {folder: that
/// machine's restore}}`, only machines that say one.
fn status_of<'a>(site: Value, machines: impl Iterator<Item = (String, &'a Value)>) -> Value {
    let m: serde_json::Map<String, Value> = machines
        .filter_map(|(folder, answer)| {
            let r = answer.get("restore").filter(|r| r.is_object())?;
            (!r["running"].is_null() || !r["last"].is_null()).then(|| (folder, r.clone()))
        })
        .collect();
    json!({ "site": site, "machines": m })
}

/// The restore `ask` of job `job` here (`act` look or start, begun at `started`), into
/// the open `library` when it is one's: its `last` as the status says it. `stop` ends it
/// promptly.
#[allow(clippy::too_many_arguments)]
fn run_here(
    work: &Path,
    ask: &Ask,
    job: &str,
    library: Option<&LibraryServer>,
    act: Act,
    started: u64,
    stop: &AtomicBool,
    progress: &Mutex<Progress>,
) -> Value {
    let mut last = json!({"do": act.name(), "job": job,
        "mode": (act == Act::Start).then(|| ask.mode.name()), "as_of": ask.as_of,
        "started": started, "ended": 0, "stopped": false, "error": "", "preview": null,
        "days": null, "done": null});
    let (library_host, plain);
    let r = match act {
        Act::Look => idn_cloud::restore::look(work, ask, stop).map(|(p, days)| {
            last["preview"] = p.to_json();
            last["days"] = json!(days);
        }),
        _ => idn_cloud::restore::run(
            work,
            ask,
            match library {
                Some(l) => {
                    library_host = LibraryHost::new(l, "cloud restore");
                    &library_host
                }
                None => {
                    plain = Plain::new(&ask.target);
                    &plain
                }
            },
            stop,
            &mut |p: &Progress| {
                *progress.lock_ok() = p.clone();
            },
        )
        .map(|d| {
            last["preview"] = d.preview.to_json();
            last["stopped"] = json!(d.stopped);
            last["done"] = d.to_json();
        }),
    };
    if let Err(e) = r {
        if e.kind() == io::ErrorKind::Interrupted || stop.load(Ordering::Relaxed) {
            last["stopped"] = json!(true);
        } else {
            last["error"] = json!(ask.remote.hide(&e.to_string()));
        }
    }
    let _ = std::fs::remove_dir_all(work);
    last["ended"] = json!(idn_common::epoch::secs());
    last
}

/// A restore here and the last one's `last`, and the hold on the copy of the site's
/// backups.
pub(super) struct Restoring {
    run: Option<Run>,
    last: Option<Value>,
    /// Set while a restore of the site's backups runs: the copy of that folder waits.
    pub(super) hold: Arc<AtomicBool>,
    /// When this Site Manager started (Unix seconds): a machine's restore that ended
    /// before it, first heard of since, is not said.
    pub(super) since: u64,
}

impl Default for Restoring {
    fn default() -> Self {
        Restoring {
            run: None,
            last: None,
            hold: Arc::default(),
            since: idn_common::epoch::secs(),
        }
    }
}

/// A restore running here.
struct Run {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    act: Act,
    job: String,
    mode: Option<Mode>,
    as_of: Option<String>,
    started: u64,
    progress: Arc<Mutex<Progress>>,
    done: Arc<Mutex<Option<Value>>>,
}

/// The hold on the copy of the site's backups, let go of when dropped.
struct Held(Arc<AtomicBool>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// Before the copy of the site's backups runs (the backup's own thread): waits while a
/// restore of that folder runs.
pub(super) fn wait_while_held(hold: &AtomicBool) {
    while hold.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// A restore told to stop ([`Restoring::stop`]), still ending.
pub(super) struct RestoreStopping(Option<std::thread::JoinHandle<()>>);

impl RestoreStopping {
    /// Waits up to `most` for its end: whether it ended.
    pub(super) fn wait_for(mut self, most: Duration) -> bool {
        let end = std::time::Instant::now() + most;
        loop {
            let finished = match self.0.as_ref() {
                None => return true,
                Some(t) => t.is_finished(),
            };
            if finished {
                if let Some(t) = self.0.take() {
                    let _ = t.join();
                }
                return true;
            }
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Restoring {
    /// One that ended: its `last` taken.
    fn settle(&mut self) {
        let ended = self
            .run
            .as_ref()
            .is_some_and(|r| r.thread.as_ref().is_none_or(|t| t.is_finished()));
        if !ended {
            return;
        }
        if let Some(mut r) = self.run.take() {
            if let Some(t) = r.thread.take() {
                let _ = t.join();
            }
            if let Some(l) = r.done.lock_ok().take() {
                self.last = Some(l);
            }
        }
    }

    /// The one running told to stop (the Site Manager stopping), not waited for.
    pub(super) fn stop(&mut self) -> Option<RestoreStopping> {
        let mut r = self.run.take()?;
        r.stop.store(true, Ordering::Relaxed);
        Some(RestoreStopping(r.thread.take()))
    }
}

impl State {
    /// `cloud_backup_restore {do, job, machine?, mode?, as_of?}` (admins): a copy looked at
    /// or restored (or that stopped), here for the site's backups, else by the machine:
    /// `{"ok": true, "restore": {running, last}}`.
    pub(crate) fn cloud_backup_restore(&self, v: &Value) -> Result<Value, String> {
        let a = parse(v)?;
        let here = is_here(&a)?;
        let s = load(&self.dir, self.log_name.as_deref());
        if a.act != Act::Stop && s.sealed.is_empty() {
            return Err("no remote set (cloud_backup's remote, or a Google Drive sign-in)".into());
        }
        if self.cloud.lock_ok().stopped {
            return Err("the Site Manager is stopping".into());
        }
        if here {
            self.restore_here(&s, a)
        } else {
            self.restore_on_machine(&s, &a)
        }
    }

    /// `a` passed on to its machine.
    fn restore_on_machine(&self, s: &Settings, a: &Asked) -> Result<Value, String> {
        let (fp, folder) = machine_of(&s.machines, &a.machine).ok_or_else(|| {
            format!(
                "machine: {} is no machine of the cloud backup (its folder's name or its \
                 fingerprint)",
                a.machine
            )
        })?;
        let link = self
            .link_side
            .lock_ok()
            .clone()
            .ok_or("the link isn't running")?;
        let member = self
            .authority
            .devices()
            .into_iter()
            .any(|d| d.fingerprint == fp && !d.revoked);
        if !member || !link.online(&fp) {
            return Err(format!("{folder} isn't connected"));
        }
        // (A sign-in that can't be opened here: the machine may hold a plan still.)
        let plan = match a.act {
            Act::Stop => None,
            _ => self
                .remote_of(s)
                .ok()
                .flatten()
                .map(|r| plan_with(s, r, folder.clone())),
        };
        let answer = relay(link.as_ref(), &fp, &relay_body(a, plan.as_ref()))?;
        let news = {
            let mut c = self.cloud.lock_ok();
            let since = c.restore.since;
            let m = c.machines.entry(fp.clone()).or_default();
            take_answer(m, answer.clone());
            let news = restore_news(&mut m.restore_seen, since, &m.answer);
            // (Followed soon while it runs.)
            if restore_running(&answer) {
                let now = idn_common::epoch::secs();
                let at = now + ASK_WHILE_RESTORING;
                if c.ask_at <= now || c.ask_at > at {
                    c.ask_at = at;
                }
            }
            news
        };
        if let Some(last) = news {
            self.restore_said(&last, &folder, &fp);
        }
        self.log(&format!(
            "cloud backup: restore {} of {} sent to {folder}",
            a.act.name(),
            if a.job.is_empty() {
                "-"
            } else {
                a.job.as_str()
            }
        ));
        Ok(json!({"ok": true, "restore": answer["restore"]}))
    }

    /// The event for `last` of machine `folder` (`fp`), if it says one.
    pub(super) fn restore_said(&self, last: &Value, folder: &str, fp: &str) {
        if let Some((name, level, text, fields)) = event_of(last, folder, fp) {
            self.watch.events.emit(name, level, &text, fields);
        }
    }

    /// `a` for the site's backups, here.
    fn restore_here(&self, s: &Settings, a: Asked) -> Result<Value, String> {
        if a.act == Act::Stop {
            let mut c = self.cloud.lock_ok();
            c.restore.settle();
            if let Some(r) = &c.restore.run {
                r.stop.store(true, Ordering::Relaxed);
            }
            let st = self.restore_site_state(&mut c.restore);
            return Ok(json!({"ok": true, "restore": st}));
        }
        let of_library = a.job == idn_cloud::backup::LIBRARY_JOB;
        let library = match of_library {
            true => Some(served_library(&self.dir).ok_or(
                "no library is served with this Site Manager (a machine's library: name the \
                 machine)",
            )?),
            false => None,
        };
        if !of_library && crate::backups::on_postgres(&self.dir) {
            return Err(
                "nothing to restore here: the site's state is in Postgres, backed up with the \
                 database"
                    .into(),
            );
        }
        // The copy's folder: this Site Manager's, or another one's named (a machine taking
        // over from one whose folder it isn't).
        let machine = if a.machine.is_empty() || of_library {
            self.own_folder(s)
        } else if let Some(f) = s.machines.get(&a.machine) {
            f.clone()
        } else if idn_cloud::backup::folder_name_ok(&a.machine) {
            a.machine.clone()
        } else {
            return Err("machine: a Site Manager's folder's name in the remote".into());
        };
        let remote = self
            .remote_of(s)?
            .ok_or("no remote set (cloud_backup's remote, or a Google Drive sign-in)")?;
        let job = match &library {
            Some(l) => Job {
                name: idn_cloud::backup::LIBRARY_JOB.into(),
                source: l.dir().to_owned(),
                // (With the recordings being made, left as they are.)
                exclude: idn_cloud::LIBRARY_EXCLUDE
                    .iter()
                    .map(|s| (*s).to_owned())
                    .chain(idn_cloud::restore::library_skips(l))
                    .collect(),
            },
            None => site_job(self.backups_folder()),
        };
        let plan = Plan {
            folder: s.folder.clone(),
            machine,
            ..Default::default()
        };
        let folder = idn_cloud::backup::job_folders(std::slice::from_ref(&job))
            .pop()
            .unwrap_or_else(|| job.name.clone());
        let ask = Ask {
            remote,
            base: plan.job_path(&folder),
            target: job.source.clone(),
            exclude: job.exclude.clone(),
            mode: a.mode.unwrap_or(Mode::Merge),
            as_of: a.as_of.clone(),
            limit: s.limit.clone(),
            owed: Some(idn_cloud::restore::owed_file(&self.dir, &job.name)),
        };
        let mut c = self.cloud.lock_ok();
        if c.stopped {
            return Err("the Site Manager is stopping".into());
        }
        c.restore.settle();
        if c.restore.run.is_some() {
            return Err("a restore is running here (the status's cloud.restore.site)".into());
        }
        let copying = c.backup.as_ref().is_some_and(|(_, b)| {
            b.status()["jobs"].as_array().is_some_and(|j| {
                j.iter()
                    .any(|j| j["name"] == job.name.as_str() && j["running"] == true)
            })
        });
        if a.act == Act::Start && copying {
            return Err(format!(
                "{} being copied to the cloud: start the restore once that ends",
                if of_library {
                    "the library is"
                } else {
                    "the site's backups are"
                }
            ));
        }
        // (Held from here: the copy of the folder waits until the thread lets go.)
        let held = (a.act == Act::Start).then(|| {
            c.restore.hold.store(true, Ordering::Relaxed);
            Held(c.restore.hold.clone())
        });
        let started = idn_common::epoch::secs();
        let stop = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(Progress::default()));
        let done = Arc::new(Mutex::new(None));
        let thread = {
            let (stop, progress, done) = (stop.clone(), progress.clone(), done.clone());
            let dir = self.dir.clone();
            let log_name = self.log_name.clone();
            let events = self.watch.events.clone();
            let (act, job_name) = (a.act, job.name.clone());
            std::thread::Builder::new()
                .name("idn-cloud-restore".into())
                .spawn(move || {
                    let _held = held;
                    let last = run_here(
                        &dir.join(RESTORE_WORK),
                        &ask,
                        &job_name,
                        library.as_deref(),
                        act,
                        started,
                        &stop,
                        &progress,
                    );
                    let r = serde_json::to_vec_pretty(&last)
                        .map_err(io::Error::other)
                        .and_then(|b| {
                            idn_common::fsutil::write_private(&dir.join(RESTORE_FILE), &b)
                        });
                    match r {
                        Ok(()) => crate::files::changed(&dir),
                        Err(e) => crate::link::server::log_as(
                            log_name.as_deref(),
                            &format!("cloud backup: {RESTORE_FILE}: {e}"),
                        ),
                    }
                    if let Some((name, level, text, fields)) = event_of(&last, "", "") {
                        events.emit(name, level, &text, fields);
                    }
                    *done.lock_ok() = Some(last);
                })
                .map_err(|e| format!("the restore couldn't start: {e}"))?
        };
        c.restore.run = Some(Run {
            stop,
            thread: Some(thread),
            act: a.act,
            job: job.name.clone(),
            mode: a.mode,
            as_of: a.as_of.clone(),
            started,
            progress,
            done,
        });
        let st = self.restore_site_state(&mut c.restore);
        drop(c);
        self.log(&format!(
            "cloud backup: a restore {} of {} began{}",
            a.act.name(),
            if of_library {
                "the library served here"
            } else {
                "the site's backups"
            },
            a.mode
                .map(|m| format!(" ({})", m.name()))
                .unwrap_or_default()
        ));
        Ok(json!({"ok": true, "restore": st}))
    }

    /// The restore here for the status: `{running: null | {do, job, mode, as_of, started,
    /// bytes, file}, last}`.
    pub(super) fn restore_site_state(&self, r: &mut Restoring) -> Value {
        r.settle();
        let last = r
            .last
            .get_or_insert_with(|| {
                idn_common::fsutil::load_json::<Value>(&self.dir.join(RESTORE_FILE))
                    .ok()
                    .flatten()
                    .unwrap_or(Value::Null)
            })
            .clone();
        let running = r.run.as_ref().map(|r| {
            let p = r.progress.lock_ok().clone();
            json!({"do": r.act.name(), "job": r.job, "mode": r.mode.map(Mode::name),
                "as_of": r.as_of, "started": r.started, "bytes": p.bytes, "file": p.file})
        });
        json!({ "running": running, "last": last })
    }

    /// `cloud.restore` for the status (`members`: the site's machines, revoked ones left
    /// out).
    pub(super) fn restore_state(
        &self,
        c: &mut Running,
        s: &Settings,
        members: &BTreeMap<String, bool>,
    ) -> Value {
        let site = self.restore_site_state(&mut c.restore);
        let machines = c
            .machines
            .iter()
            .filter(|(fp, _)| members.contains_key(*fp))
            .map(|(fp, m)| {
                let folder = s.machines.get(fp).cloned().unwrap_or_else(|| fp.clone());
                (folder, &m.answer)
            });
        status_of(site, machines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn put(dir: &Path, rel: &str, body: &str, modified: u64) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(modified))
            .unwrap();
    }

    /// 2030-01-02 00:00:00, in seconds.
    const JAN2: u64 = 21_916 * 86_400;

    #[test]
    fn a_restore_is_asked_plainly() {
        let a = parse(
            &json!({"do": "start", "job": "library", "machine": "Stage PC (3fa9c1)",
            "mode": "replace", "as_of": "2030-01-02"}),
        )
        .unwrap();
        assert_eq!(
            (a.act, a.mode, a.as_of.as_deref()),
            (Act::Start, Some(Mode::Replace), Some("2030-01-02"))
        );
        assert_eq!(is_here(&a), Ok(false));
        // A start says what becomes of what is here: no mode, no start.
        assert!(parse(&json!({"do": "start", "job": "site"})).is_err());
        assert!(
            parse(&json!({"do": "start", "job": "site", "mode": "both"}))
                .unwrap_err()
                .starts_with("mode:")
        );
        assert!(parse(&json!({"do": "go", "job": "site"})).is_err());
        assert!(
            parse(&json!({"do": "look"}))
                .unwrap_err()
                .starts_with("job:")
        );
        for bad in ["last week", "2030-13-01", "2030-1-2", "20300102"] {
            assert!(
                parse(&json!({"do": "look", "job": "site", "as_of": bad})).is_err(),
                "{bad}"
            );
        }
        // A look needs no mode; the site's backups are here.
        let a = parse(&json!({"do": "look", "job": "site", "as_of": ""})).unwrap();
        assert_eq!((a.mode, a.as_of.clone()), (None, None));
        assert_eq!(is_here(&a), Ok(true));
        assert_eq!(is_here(&parse(&json!({"do": "stop"})).unwrap()), Ok(true));
        assert_eq!(
            is_here(&parse(&json!({"do": "stop", "machine": "ab"})).unwrap()),
            Ok(false)
        );
        // Voice's recordings: with the site; a machine's job needs the machine.
        let e = is_here(&parse(&json!({"do": "look", "job": "recordings-voice"})).unwrap());
        assert!(e.unwrap_err().contains("restore of the site"));
        let e = is_here(&parse(&json!({"do": "look", "job": "recordings-desk"})).unwrap());
        assert!(e.unwrap_err().starts_with("machine:"));
        // A library with no machine: the one served with the Site Manager.
        assert_eq!(
            is_here(&parse(&json!({"do": "look", "job": "library"})).unwrap()),
            Ok(true)
        );
        let e = is_here(&parse(&json!({"do": "look", "job": "x", "machine": "ab"})).unwrap());
        assert!(e.unwrap_err().contains("no copy that can be restored"));
    }

    #[test]
    fn a_machine_is_named_by_its_fingerprint_or_its_folder() {
        let m: BTreeMap<String, String> = [("3fa9c1aa".to_owned(), "Stage PC (3fa9c1)".to_owned())]
            .into_iter()
            .collect();
        let want = Some(("3fa9c1aa".to_owned(), "Stage PC (3fa9c1)".to_owned()));
        assert_eq!(machine_of(&m, "3fa9c1aa"), want);
        assert_eq!(machine_of(&m, "Stage PC (3fa9c1)"), want);
        assert_eq!(machine_of(&m, "stage pc (3FA9C1)"), want);
        assert_eq!(machine_of(&m, "Lobby"), None);
    }

    #[test]
    fn a_machine_is_sent_the_restore_as_written() {
        let body = |v: Value| relay_body(&parse(&v).unwrap(), None);
        assert_eq!(
            body(json!({"do": "look", "job": "library", "machine": "ab"})),
            json!({"restore": {"do": "look", "job": "library", "as_of": null}})
        );
        assert_eq!(
            body(
                json!({"do": "start", "job": "recordings-desk", "machine": "ab",
                "mode": "merge", "as_of": "2030-01-02"})
            ),
            json!({"restore": {"do": "start", "job": "recordings-desk", "mode": "merge",
                "as_of": "2030-01-02"}})
        );
        assert_eq!(
            body(json!({"do": "stop", "job": "library", "machine": "ab"})),
            json!({"restore": {"do": "stop"}})
        );
    }

    /// The plan, its sign-in with it, goes with a look and a start; a stop needs none.
    #[test]
    fn a_machine_is_sent_the_sign_in_with_the_restore() {
        let remote = json!({"kind": "s3", "provider": "Minio",
            "endpoint": "http://s3.example.invalid:9000", "region": "us-east-1",
            "bucket": "copies", "path": "", "access_key": "AKIAEXAMPLEKEY7890",
            "secret_key": "s3-secret-example-0123456789"});
        let s = Settings::from_json(&json!({"folder": "Church"}));
        let plan = plan_with(
            &s,
            Remote::from_json(&remote).unwrap(),
            "Stage PC (3fa9c1)".into(),
        );
        for v in [
            json!({"do": "look", "job": "library", "machine": "ab"}),
            json!({"do": "start", "job": "library", "machine": "ab", "mode": "merge"}),
        ] {
            let sent = relay_body(&parse(&v).unwrap(), Some(&plan));
            assert_eq!(
                Plan::from_json(&sent["restore"]["plan"]).as_ref(),
                Ok(&plan)
            );
        }
        let stop = parse(&json!({"do": "stop", "job": "library", "machine": "ab"})).unwrap();
        assert_eq!(
            relay_body(&stop, Some(&plan)),
            json!({"restore": {"do": "stop"}})
        );
    }

    /// A link standing in for the real one: answers each item with `answer`.
    struct FakeLink {
        answer: io::Result<(u8, Vec<u8>)>,
        sent: Mutex<Vec<(String, String, Value)>>,
    }

    impl crate::machine_ops::LinkSide for FakeLink {
        fn online(&self, _fp: &str) -> bool {
            true
        }
        fn request(
            &self,
            fp: &str,
            kind: &str,
            payload: Vec<u8>,
            _timeout: Duration,
        ) -> io::Result<(u8, Vec<u8>)> {
            let body: Value = serde_json::from_slice(&payload).unwrap_or_default();
            self.sent
                .lock_ok()
                .push((fp.to_owned(), kind.to_owned(), body));
            match &self.answer {
                Ok(a) => Ok(a.clone()),
                Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
            }
        }
    }

    #[test]
    fn a_machines_answer_or_refusal_passed_on() {
        let running = json!({"restore": {"running": {"do": "start", "job": "library",
            "mode": "merge", "as_of": null, "started": 5, "bytes": 10, "file": "a.mp4"},
            "last": null}});
        let link = FakeLink {
            answer: Ok((idn_link::wire::ST_OK, serde_json::to_vec(&running).unwrap())),
            sent: Mutex::default(),
        };
        let body = json!({"restore": {"do": "stop"}});
        assert_eq!(relay(&link, "ab", &body), Ok(running.clone()));
        assert_eq!(
            link.sent.lock_ok().clone(),
            [(
                "ab".to_owned(),
                idn_cloud::LINK_CLOUD.to_owned(),
                body.clone()
            )]
        );
        assert!(restore_running(&running));
        // A refusal: its sentence.
        let link = FakeLink {
            answer: Ok((1, b"a restore is running".to_vec())),
            sent: Mutex::default(),
        };
        assert_eq!(
            relay(&link, "ab", &body),
            Err("a restore is running".to_owned())
        );
        let link = FakeLink {
            answer: Err(io::Error::new(io::ErrorKind::TimedOut, "late")),
            sent: Mutex::default(),
        };
        assert!(relay(&link, "ab", &body).unwrap_err().contains("in time"));
        // An answer of its restore alone leaves the backup's status as it was.
        let mut m = Machine {
            answer: json!({"backup": {"jobs": []}, "has": {"library": true}}),
            ..Default::default()
        };
        take_answer(&mut m, running.clone());
        assert_eq!(m.answer["backup"], json!({"jobs": []}));
        assert_eq!(m.answer["restore"], running["restore"]);
        take_answer(&mut m, json!({"backup": null, "has": {"library": false}}));
        assert_eq!(m.has["library"], false);
    }

    fn ended(do_: &str, at: u64, stopped: bool, error: &str, failed: u64) -> Value {
        json!({"restore": {"running": null, "last": {"do": do_, "job": "library",
            "mode": "merge", "as_of": null, "started": at - 5, "ended": at,
            "stopped": stopped, "error": error, "preview": null, "days": null,
            "done": {"fetched": 3, "bytes": 30, "aside": 0, "beside": [["a", "a (2)"]],
                "beside_count": 1, "failed": [], "failed_count": failed, "stopped": stopped}}}})
    }

    #[test]
    fn a_restore_that_ended_is_said_once() {
        let since = 1000;
        let mut seen = None;
        // One that ended before this Site Manager started, first heard of: not said.
        assert!(restore_news(&mut seen, since, &ended("start", 900, false, "", 0)).is_none());
        assert_eq!(seen, Some(900));
        // Another that ended since: said, once.
        let a = ended("start", 1100, false, "", 0);
        let last = restore_news(&mut seen, since, &a).unwrap();
        assert!(restore_news(&mut seen, since, &a).is_none());
        let (name, level, text, f) = event_of(&last, "Stage PC (3fa9c1)", "3fa9c1aa").unwrap();
        assert_eq!((name, level), ("cloud_backup_restored", "info"));
        assert!(text.contains("3 files fetched"), "{text}");
        assert_eq!(
            f,
            json!({"job": "library", "machine": "Stage PC (3fa9c1)", "fingerprint": "3fa9c1aa",
                "mode": "merge", "as_of": null, "fetched": 3, "bytes": 30, "aside": 0,
                "beside_count": 1, "failed_count": 0, "error": ""})
        );
        // An answer without it (an error) changes nothing.
        assert!(restore_news(&mut seen, since, &json!({"error": "late"})).is_none());
        assert_eq!(seen, Some(1100));
        // First heard of after the start, ended after it: said.
        let mut fresh = None;
        assert!(restore_news(&mut fresh, since, &ended("start", 1200, false, "", 0)).is_some());
        // A failure, files that couldn't be restored: the failure.
        let l = restore_news(&mut seen, since, &ended("start", 1300, false, "403", 0)).unwrap();
        assert_eq!(
            event_of(&l, "x", "").unwrap().0,
            "cloud_backup_restore_failed"
        );
        let l = restore_news(&mut seen, since, &ended("start", 1400, false, "", 2)).unwrap();
        let (name, level, _, f) = event_of(&l, "x", "").unwrap();
        assert_eq!((name, level), ("cloud_backup_restore_failed", "error"));
        assert_eq!(f["failed_count"], 2);
        // A look, or one stopped: news, but nothing said.
        let l = restore_news(&mut seen, since, &ended("look", 1500, false, "", 0)).unwrap();
        assert!(event_of(&l, "x", "").is_none());
        let l = restore_news(&mut seen, since, &ended("start", 1600, true, "", 0)).unwrap();
        assert!(event_of(&l, "x", "").is_none());
    }

    #[test]
    fn the_status_says_the_restores() {
        let site = json!({"running": null, "last": null});
        let a = ended("start", 1100, false, "", 0);
        let none = json!({"restore": {"running": null, "last": null}});
        let old = json!({"backup": null});
        let st = status_of(
            site.clone(),
            [
                ("Stage PC (3fa9c1)".to_owned(), &a),
                ("Lobby (cc11dd)".to_owned(), &none),
                ("Booth (aa00bb)".to_owned(), &old),
            ]
            .into_iter(),
        );
        assert_eq!(st["site"], site);
        assert_eq!(
            st["machines"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["Stage PC (3fa9c1)"]
        );
        assert_eq!(st["machines"]["Stage PC (3fa9c1)"], a["restore"]);
    }

    /// The library served here restored from its copy: a file missing here comes in as
    /// an item of the open library.
    #[test]
    fn the_library_served_here_merged_from_its_copy() {
        let d = idn_common::testing::TempDir::new("idn-sm-restore-library");
        let dir = d.join("library");
        put(&dir, "a/here.wav", "here", JAN2);
        let library = LibraryServer::open(&dir, "Lib").unwrap();
        let dest = d.join("dest");
        let base = "IDN/library/Office (aaaaaa)";
        put(&dest.join(base), "current/a/here.wav", "here", JAN2);
        put(&dest.join(base), "current/a/lost.wav", "lost!", JAN2 - 10);
        put(&dest.join(base), "current/.library/facts.json", "{}", JAN2);
        let ask = Ask {
            remote: Remote::Folder {
                path: dest.to_string_lossy().into_owned(),
                mount: None,
                create: false,
            },
            base: base.into(),
            target: dir.clone(),
            exclude: idn_cloud::restore::library_skips(&library),
            mode: Mode::Merge,
            as_of: None,
            limit: String::new(),
            owed: None,
        };
        let (stop, progress) = (AtomicBool::new(false), Mutex::new(Progress::default()));
        let last = run_here(
            &d.join("work"),
            &ask,
            "library",
            Some(&library),
            Act::Start,
            7,
            &stop,
            &progress,
        );
        assert_eq!(last["error"], "", "{last}");
        assert_eq!(last["done"]["fetched"], 1, "{last}");
        // (Looked at when the restore ended: an item at once.)
        assert!(library.id_of("a/lost.wav").is_some());
        // (The library's own folder in the copy is not fetched.)
        assert!(!dir.join(".library/facts.json").exists());
    }

    /// The site's backups' copy (`BASE/current`, a day's `removed`) and a folder here.
    fn site_copy(d: &Path) -> (Ask, PathBuf) {
        let dest = d.join("dest");
        let base = "IDN/site/Office (aaaaaa)";
        let b = dest.join(base);
        put(&b, "current/site-backup-a.idnsite", "one", JAN2 - 10);
        put(
            &b,
            "current/site-backup-b.idnsite",
            "two!!",
            JAN2 + 2 * 86_400,
        );
        put(
            &b,
            "removed/2030-01-04/030405/site-backup-b.idnsite",
            "2",
            JAN2 - 20,
        );
        let target = d.join("backups");
        put(&target, "site-backup-b.idnsite", "mine!", JAN2 + 9 * 86_400);
        put(&target, "site-backup-c.idnsite", "c", JAN2 + 9 * 86_400);
        let job = site_job(target.clone());
        let ask = Ask {
            remote: Remote::Folder {
                path: dest.to_string_lossy().into_owned(),
                mount: None,
                create: false,
            },
            base: base.into(),
            target: target.clone(),
            exclude: job.exclude,
            mode: Mode::Merge,
            as_of: None,
            limit: String::new(),
            owed: None,
        };
        (ask, target)
    }

    #[test]
    fn the_site_backups_looked_at_and_merged_here() {
        let d = idn_common::testing::TempDir::new("idn-sm-cloud-restore-merge");
        let (ask, target) = site_copy(&d);
        let stop = AtomicBool::new(false);
        let progress = Mutex::new(Progress::default());
        let work = d.join(RESTORE_WORK);
        let last = run_here(&work, &ask, SITE_JOB, None, Act::Look, 7, &stop, &progress);
        assert_eq!(last["error"], "", "{last}");
        assert_eq!(
            (last["do"].as_str(), last["mode"].is_null()),
            (Some("look"), true)
        );
        let p = &last["preview"];
        assert_eq!(
            (
                &p["copy_files"],
                &p["here_files"],
                &p["missing"],
                &p["differing"],
                &p["only_here"]
            ),
            (&json!(2), &json!(2), &json!(1), &json!(1), &json!(1))
        );
        assert_eq!(last["days"], json!(["2030-01-03"]));
        assert!(last["ended"].as_u64().unwrap() > 0);
        // A look changes nothing; it is no restore to say.
        assert!(!target.join("site-backup-a.idnsite").exists());
        assert!(event_of(&last, "", "").is_none());
        // Merged: the missing one fetched, the differing one beside the one here.
        let last = run_here(&work, &ask, SITE_JOB, None, Act::Start, 7, &stop, &progress);
        assert_eq!(last["error"], "", "{last}");
        assert_eq!(last["mode"], "merge");
        assert_eq!(last["done"]["fetched"], 2);
        assert_eq!(
            std::fs::read_to_string(target.join("site-backup-a.idnsite")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("site-backup-b.idnsite")).unwrap(),
            "mine!"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("site-backup-b (2).idnsite")).unwrap(),
            "two!!"
        );
        assert!(!work.exists());
        assert!(progress.lock_ok().bytes >= 8);
        let (name, _, _, f) = event_of(&last, "", "").unwrap();
        assert_eq!(name, "cloud_backup_restored");
        assert_eq!(
            (f["machine"].as_str(), f["beside_count"].as_u64()),
            (Some(""), Some(1))
        );
    }

    #[test]
    fn the_site_backups_replaced_here_keep_what_they_replace() {
        let d = idn_common::testing::TempDir::new("idn-sm-cloud-restore-replace");
        let (mut ask, target) = site_copy(&d);
        ask.mode = Mode::Replace;
        ask.as_of = Some("2030-01-02".into());
        let stop = AtomicBool::new(false);
        let progress = Mutex::new(Progress::default());
        let last = run_here(
            &d.join(RESTORE_WORK),
            &ask,
            SITE_JOB,
            None,
            Act::Start,
            7,
            &stop,
            &progress,
        );
        assert_eq!(last["error"], "", "{last}");
        assert_eq!(last["done"]["aside"], 2);
        // As of the end of the 2nd: the b of then.
        assert_eq!(
            std::fs::read_to_string(target.join("site-backup-b.idnsite")).unwrap(),
            "2"
        );
        assert!(!target.join("site-backup-c.idnsite").exists());
        // What it replaced: kept aside, which the next look leaves out.
        assert!(target.join(REPLACED_DIR).is_dir());
        ask.mode = Mode::Merge;
        let last = run_here(
            &d.join(RESTORE_WORK),
            &ask,
            SITE_JOB,
            None,
            Act::Look,
            7,
            &stop,
            &progress,
        );
        assert_eq!(last["preview"]["only_here"], 0, "{last}");
        assert_eq!(last["preview"]["same"], 2, "{last}");
    }

    #[test]
    fn a_restore_here_that_cant_be_done_says_why() {
        let d = idn_common::testing::TempDir::new("idn-sm-cloud-restore-none");
        let (mut ask, _) = site_copy(&d);
        ask.base = "IDN/site/Other (bbbbbb)".into();
        let stop = AtomicBool::new(false);
        let progress = Mutex::new(Progress::default());
        let last = run_here(
            &d.join(RESTORE_WORK),
            &ask,
            SITE_JOB,
            None,
            Act::Start,
            7,
            &stop,
            &progress,
        );
        assert!(
            last["error"].as_str().unwrap().contains("no copy"),
            "{last}"
        );
        let (name, level, _, _) = event_of(&last, "", "").unwrap();
        assert_eq!((name, level), ("cloud_backup_restore_failed", "error"));
        // Stopped before it began: stopped, not said.
        ask.base = "IDN/site/Office (aaaaaa)".into();
        stop.store(true, Ordering::Relaxed);
        let last = run_here(
            &d.join(RESTORE_WORK),
            &ask,
            SITE_JOB,
            None,
            Act::Start,
            7,
            &stop,
            &progress,
        );
        assert_eq!(last["stopped"], true, "{last}");
        assert!(event_of(&last, "", "").is_none());
    }

    #[test]
    fn the_hold_on_the_copy_is_let_go_of() {
        let hold = Arc::new(AtomicBool::new(true));
        let h = Held(hold.clone());
        let waiter = {
            let hold = hold.clone();
            std::thread::spawn(move || wait_while_held(&hold))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished());
        drop(h);
        waiter.join().unwrap();
        assert!(!hold.load(Ordering::Relaxed));
        // Stopping one that runs ends it.
        let mut r = Restoring::default();
        assert!(r.stop().is_none());
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let t = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        r.run = Some(Run {
            stop: stop.clone(),
            thread: Some(t),
            act: Act::Start,
            job: SITE_JOB.into(),
            mode: Some(Mode::Merge),
            as_of: None,
            started: 1,
            progress: Default::default(),
            done: Default::default(),
        });
        assert!(r.stop().unwrap().wait_for(Duration::from_secs(5)));
        assert!(stop.load(Ordering::Relaxed));
    }
}
