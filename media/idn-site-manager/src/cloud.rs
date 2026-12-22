//! Backup to the cloud (idn-site-manager.md §SM.8.2): set up once here for the whole site,
//! each machine doing its part through rclone (`idn_cloud`): this Site Manager copies its
//! scheduled site backups' folder (§N.42), the library its hosting program serves here
//! ([`library_served`]) and Voice's recordings; each machine that holds files in its media
//! library or recordings is sent the plan ([`idn_cloud::LINK_CLOUD`]) and copies those ([`machine_item`]: what it holds is in its
//! answer; until that is known it is only asked, and one holding nothing is told none).
//! Copies are readable without IDN (files under their names; site backups as the
//! `.idnsite` files they are; a library with its index as JSON).
//!
//! Each machine copies into folders of its own (`JOB/MACHINE`, [`idn_cloud::backup`]): the
//! name of each is given here once ([`folder_for`]: the machine's name and the start of its
//! fingerprint) and kept with the settings, so a renamed machine goes on in its folder.
//!
//! Machines are told the plan when it changes and every [`ASK_EVERY`], which also asks how
//! their copies do; a "now" goes to each online machine with the plan, and to a machine
//! that comes online within [`NOW_LATE`] after; machines are asked again [`ASK_AFTER_NOW`]
//! after a "now", then every [`ASK_WHILE_RUNNING`] while one says a copy runs, and every
//! [`ASK_IN_HOURS`] in the plan's hours (a copy may start there without a "now"), and once
//! [`ASK_AFTER_HOURS`] after they end (the copies stopped there). The asking has a thread of
//! its own: a slow machine holds up nothing else.
//!
//! Kept in [`CLOUD_FILE`]: where (its sign-in sealed with this machine's key,
//! [`idn_cloud::Sealed`], the key in [`idn_cloud::sealed::KEY_FILE`], which site backups
//! leave out: a restore to another machine signs in again), when, how fast, what, and the
//! machines' folders.
//!
//! A sign-in that can't be opened here (the site restored without that key) is not a
//! backup turned off ([`Planned::Broken`]): machines are only asked how they do and go on
//! with the plan they hold, the watch keeps its records, and it is said as an event and in
//! the status until the remote is set again.
//!
//! A change of the plan's speed alone is taken by the copy running ([`idn_cloud::Speed`]),
//! not started again.
//!
//! What each copy does is watched ([`watch`]): a copy that fails, or that hasn't finished
//! for the days set, is said as an event, and again when it finishes; so is one that
//! finished before whose machine holds no files for it now (sent no plan, it lists no
//! such copy: the watch keeps it, failing, from its record). A restore rehearsal
//! ([`verify`]) reads the copies in the remote back without restoring them; a restore
//! ([`restore`]) brings one back, here for the site's backups, else on its machine.

mod restore;
mod verify;
mod watch;

pub(crate) use restore::RESTORE_WORK;
pub(crate) use verify::VERIFY_WORK;

use super::*;
use idn_cloud::backup::Stopping;
use idn_cloud::{Backup, Job, Plan, Sealed};
use idn_library::server::LibraryServer;
use idn_rclone::Remote;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Weak;

/// The settings' file in the Site Manager's folder.
pub(super) const CLOUD_FILE: &str = "cloud-backup.json";
/// rclone's working folder (its config and cache), left out of site backups.
pub(super) const CLOUD_WORK: &str = "cloud";
/// A machine is told the plan again, and asked how its copy is doing, this often (s).
const ASK_EVERY: u64 = 300;
/// Machines are asked how their copies do this long after a "now" (s)…
const ASK_AFTER_NOW: u64 = 15;
/// …then this often while one says a copy runs (s).
const ASK_WHILE_RUNNING: u64 = 30;
/// How soon (seconds) machines are asked again while one says a look or a restore runs
/// there: a program waits for a look's answer with a person in front of it.
const ASK_WHILE_RESTORING: u64 = 3;
/// …and this often in the plan's hours, where a copy starts by itself (s)…
const ASK_IN_HOURS: u64 = 60;
/// …and once this long after they end, where the copies stop (s).
const ASK_AFTER_HOURS: u64 = 15;
/// A machine that comes online this long after a "now" is sent it too (s).
const NOW_LATE: u64 = 300;
/// The copy here is made to follow the settings this often (s).
const TICK_EVERY: u64 = 60;
/// How long a machine is waited for.
const MACHINE_WAIT: Duration = Duration::from_secs(10);
/// A Google sign-in not finished in this long is let go of (rclone's sign-in stopped).
const SIGN_IN_LIFE: Duration = Duration::from_secs(15 * 60);
/// How long the Site Manager's stop waits for the copy here to end (a call to rclone
/// under way may take longer: the copy then ends by itself).
const STOP_WAIT: Duration = Duration::from_secs(5);
/// What is asked of a person when the kept sign-in can't be opened here.
const SIGN_IN_AGAIN: &str = "the sign-in can't be opened here: set the remote again";
/// Voice's recordings, in the Site Manager's folder (`voice/rec`, §SM.12).
const VOICE_RECORDINGS: [&str; 2] = ["voice", "rec"];

/// The settings' changes one at a time (an API call, the machines' folders given).
static EDIT: Mutex<()> = Mutex::new(());
/// The copy here changed one at a time ([`State::cloud_tick`]).
static TICK: Mutex<()> = Mutex::new(());

/// The libraries served by the programs hosting a Site Manager
/// (`SiteManager::serve_library`), by the Site Manager's folder.
static SERVED: Mutex<Vec<(PathBuf, Weak<LibraryServer>)>> = Mutex::new(Vec::new());

/// The program hosting the Site Manager whose folder is `dir` serves `library` here: its
/// folder is copied with the site's backup when `library` is on. Not kept alive by this.
pub(crate) fn library_served(dir: &Path, library: &Arc<LibraryServer>) {
    let mut v = SERVED.lock_ok();
    v.retain(|(d, l)| d != dir && l.strong_count() > 0);
    v.push((dir.to_owned(), Arc::downgrade(library)));
}

/// The library served here (`dir` the Site Manager's), while it is open.
fn served_library(dir: &Path) -> Option<Arc<LibraryServer>> {
    SERVED
        .lock_ok()
        .iter()
        .find(|(d, _)| d == dir)
        .and_then(|(_, l)| l.upgrade())
}

/// What runs: the copy here, a sign-in under way, what each machine said.
#[derive(Default)]
pub(super) struct Running {
    backup: Option<(String, Backup)>,
    /// The last copy told to stop with none started after it, still ending: the next
    /// start waits for it (one rclone at a time in its folder).
    ending: Option<Stopping>,
    /// The Site Manager stopped ([`State::cloud_stop`]): nothing is started again.
    stopped: bool,
    sign_in: Option<(std::time::Instant, idn_rclone::drive::SignIn)>,
    machines: BTreeMap<String, Machine>,
    /// The last "now" (Unix seconds; 0 none).
    now_at: u64,
    /// When the machines are asked again out of turn (Unix seconds; 0 not).
    ask_at: u64,
    /// When the copy here last followed the settings (Unix seconds).
    ticked: u64,
    /// The machines are being asked (on a thread of its own).
    asking: bool,
    /// The plan's hours held at the last look ([`Running::hours_now`]).
    in_hours: bool,
    /// The plan's speed the copy here runs at, kept from one copy to the next.
    speed: Option<Arc<idn_cloud::Speed>>,
    /// What each copy last did, and what was said of it ([`watch::Record`]): read from
    /// [`watch::WATCH_FILE`] at the first look.
    record: Option<watch::Record>,
    /// A restore rehearsal running, and the last one's report ([`verify`]).
    verify: verify::Verifying,
    /// A restore here, the last one, the hold on the site's copy ([`restore`]).
    restore: restore::Restoring,
}

/// What a machine was sent and said.
#[derive(Default)]
struct Machine {
    /// The item it was last sent (without `now`), when, and its answer.
    sent: String,
    at: u64,
    answer: Value,
    /// The "now" it was last sent ([`Running::now_at`]).
    now: u64,
    /// What it holds that the plan copies, as it last said (`null`: not known).
    has: Value,
    /// The end of the last restore it said (`restore.last.ended`; `None`: no answer yet).
    restore_seen: Option<u64>,
}

impl Running {
    /// The plan's hours as seen at `now` (`in_hours`): when they have just ended, the
    /// machines are asked [`ASK_AFTER_HOURS`] later (a copy stopped there, its `warning`),
    /// not only at the next round.
    fn hours_now(&mut self, in_hours: bool, now: u64) {
        if self.in_hours && !in_hours {
            let at = now + ASK_AFTER_HOURS;
            // (One still to come sooner is kept.)
            if self.ask_at <= now || self.ask_at > at {
                self.ask_at = at;
            }
        }
        self.in_hours = in_hours;
    }
}

/// The settings as kept.
#[derive(Debug, Clone, Default, PartialEq)]
struct Settings {
    on: bool,
    /// The remote's sign-in sealed ([`Sealed`]); "" none yet.
    sealed: String,
    /// The plan's other parts ([`Plan::to_json`] but `remote` and `machine`).
    folder: String,
    from_hour: u8,
    to_hour: u8,
    limit: String,
    keep_days: u32,
    hold_back_percent: u32,
    site: bool,
    library: bool,
    recordings: bool,
    /// Days a copy may go without finishing before it is said overdue ([`watch`]); 0: not
    /// looked at.
    overdue_days: u32,
    /// Each machine's folder (fingerprint → name), this Site Manager's under the site's
    /// fingerprint ([`folder_for`]).
    machines: BTreeMap<String, String>,
}

impl Settings {
    fn to_json(&self) -> Value {
        json!({"on": self.on, "sealed": self.sealed, "folder": self.folder,
            "from_hour": self.from_hour, "to_hour": self.to_hour, "limit": self.limit,
            "keep_days": self.keep_days, "hold_back_percent": self.hold_back_percent,
            "site": self.site, "library": self.library, "recordings": self.recordings, "overdue_days": self.overdue_days,
            "machines": self.machines})
    }

    fn from_json(v: &Value) -> Settings {
        Settings {
            on: v["on"] == true,
            sealed: v["sealed"].as_str().unwrap_or("").to_owned(),
            folder: v["folder"].as_str().unwrap_or("IDN").to_owned(),
            from_hour: v["from_hour"].as_u64().filter(|h| *h < 24).unwrap_or(1) as u8,
            to_hour: v["to_hour"].as_u64().filter(|h| *h < 24).unwrap_or(5) as u8,
            limit: v["limit"].as_str().unwrap_or("").to_owned(),
            keep_days: v["keep_days"].as_u64().unwrap_or(30).clamp(1, 3650) as u32,
            hold_back_percent: v["hold_back_percent"]
                .as_u64()
                .map_or(idn_cloud::backup::HOLD_BACK_PERCENT, |p| p.min(100) as u32),
            site: v["site"].as_bool().unwrap_or(true),
            library: v["library"].as_bool().unwrap_or(true),
            recordings: v["recordings"].as_bool().unwrap_or(true),
            overdue_days: v["overdue_days"].as_u64().map_or(watch::OVERDUE_DAYS, |d| {
                d.min(u64::from(watch::OVERDUE_DAYS_MOST)) as u32
            }),
            machines: v["machines"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, f)| Some((k.clone(), f.as_str()?.to_owned())))
                        .filter(|(_, f)| idn_cloud::backup::folder_name_ok(f))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

/// The settings kept in `dir`; a file that can't be read said after `log_name` when there
/// is one.
fn load(dir: &Path, log_name: Option<&str>) -> Settings {
    let v: Option<Value> =
        idn_common::fsutil::load_json(&dir.join(CLOUD_FILE)).unwrap_or_else(|e| {
            crate::link::server::log_as(log_name, &format!("cloud backup: {e}"));
            None
        });
    Settings::from_json(&v.unwrap_or_else(|| json!({})))
}

fn store(dir: &Path, s: &Settings) -> io::Result<()> {
    idn_common::fsutil::write_private(
        &dir.join(CLOUD_FILE),
        serde_json::to_vec_pretty(&s.to_json())
            .map_err(io::Error::other)?
            .as_slice(),
    )?;
    crate::files::changed(dir);
    Ok(())
}

/// The folder of machine `fp` (named `name`): the one it was given, else one made
/// ([`idn_cloud::backup::machine_folder`]) and kept in `s`, with more of the fingerprint
/// where it would meet another machine's (letter case aside). `true` with it when made.
fn folder_for(s: &mut Settings, fp: &str, name: &str) -> (String, bool) {
    if let Some(f) = s.machines.get(fp) {
        return (f.clone(), false);
    }
    let mut digits = 6;
    let f = loop {
        let f = idn_cloud::backup::machine_folder(name, fp, digits);
        let taken = s.machines.values().any(|g| g.eq_ignore_ascii_case(&f));
        if !taken || digits >= fp.len() {
            break f;
        }
        digits += 2;
    };
    s.machines.insert(fp.to_owned(), f.clone());
    (f, true)
}

/// Whether a machine's answer says one of its copies runs.
fn copy_running(answer: &Value) -> bool {
    answer["backup"]["jobs"]
        .as_array()
        .is_some_and(|j| j.iter().any(|j| j["running"] == true))
}

/// Whether a machine holding `has` (as its answer says) needs the plan: it holds
/// something the settings copy. `None` while not known (no answer saying it yet).
fn needs_plan(has: &Value, s: &Settings) -> Option<bool> {
    has.is_object().then(|| {
        (s.library && has["library"] == true) || (s.recordings && has["recordings"] == true)
    })
}

/// The plan the settings make.
enum Planned {
    /// The backup is off.
    Off,
    On(Box<Plan>),
    /// On, but the remote's sign-in can't be opened here, and why: nothing can be copied
    /// from here nor a plan sent, and none is taken back either.
    Broken(String),
}

impl Planned {
    fn plan(&self) -> Option<&Plan> {
        match self {
            Planned::On(p) => Some(p),
            _ => None,
        }
    }

    fn broken(&self) -> Option<&str> {
        match self {
            Planned::Broken(why) => Some(why),
            _ => None,
        }
    }
}

/// What a machine holding `has` is sent (without `now`): the plan with its folder when it
/// needs it ([`needs_plan`]); `null` when the backup is off or it holds nothing (a plan it
/// was given is dropped, its sign-in with it); only asked how it does (`status`: a plan it
/// holds is kept) while what it holds isn't known, or the sign-in can't be opened here.
fn machine_item(plan: &Planned, folder: &str, s: &Settings, has: &Value) -> String {
    let plan = match (plan, needs_plan(has, s)) {
        (Planned::Broken(_), _) | (Planned::On(_), None) => {
            return json!({ "status": true }).to_string();
        }
        (Planned::On(p), Some(true)) => {
            let mut p = p.as_ref().clone();
            p.machine = folder.to_owned();
            Some(p.to_json())
        }
        _ => None,
    };
    json!({"plan": plan, "library": s.library, "recordings": s.recordings}).to_string()
}

/// The plan of `s` (no jobs) with its `remote` opened, for the machine whose folder is
/// `machine`.
fn plan_with(s: &Settings, remote: Remote, machine: String) -> Plan {
    Plan {
        remote,
        folder: s.folder.clone(),
        machine,
        jobs: Vec::new(),
        from_hour: s.from_hour,
        to_hour: s.to_hour,
        limit: s.limit.clone(),
        keep_days: s.keep_days,
        hold_back_percent: s.hold_back_percent,
    }
}

impl State {
    fn sealed(&self) -> Result<Sealed, String> {
        Sealed::new(&self.dir).map_err(|e| format!("this machine's key: {e}"))
    }

    /// The remote, its sign-in opened; `None` when none is set.
    fn remote_of(&self, s: &Settings) -> Result<Option<Remote>, String> {
        if s.sealed.is_empty() {
            return Ok(None);
        }
        let plain = self.sealed()?.open(&s.sealed).map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_slice(&plain).map_err(|e| e.to_string())?;
        Remote::from_json(&v).map(Some)
    }

    /// This Site Manager's own folder: kept under the site's fingerprint, else made from
    /// this machine's name.
    fn own_folder(&self, s: &Settings) -> String {
        let fp = self.authority.ca_fingerprint();
        s.machines.get(&fp).cloned().unwrap_or_else(|| {
            idn_cloud::backup::machine_folder(&idn_open_protocol::discovery::hostname(), &fp, 6)
        })
    }

    /// The whole plan (no jobs; this Site Manager's folder), when on.
    fn plan_of(&self, s: &Settings) -> Planned {
        if !s.on {
            return Planned::Off;
        }
        match self.remote_of(s) {
            Ok(Some(remote)) => Planned::On(Box::new(plan_with(s, remote, self.own_folder(s)))),
            Ok(None) => Planned::Broken("no remote is set".into()),
            Err(e) => Planned::Broken(e),
        }
    }

    /// `cloud_backup {on?, remote?, folder?, from_hour?, to_hour?, limit?, keep_days?,
    /// hold_back_percent?, site?, library?, recordings?, overdue_days?}` (admins): the
    /// fields given.
    /// `remote`: `{"kind": "folder"|"smb"|"s3"|"drive"|"rclone", …}` with its sign-in (a
    /// Google Drive here with a service account's key, `service_account`; signed in as a
    /// person: [`State::cloud_drive_finish`]). `overdue_days`: 0 to 365 (0: not looked at).
    /// `hold_back_percent`: 0 to 100 ([`Plan::hold_back_percent`]).
    pub(super) fn cloud_backup(&self, v: &Value) -> Result<(), String> {
        let s = {
            let _one = EDIT.lock_ok();
            let mut s = load(&self.dir, self.log_name.as_deref());
            self.cloud_change(&mut s, v)?;
            store(&self.dir, &s).map_err(|e| e.to_string())?;
            s
        };
        self.log(&format!(
            "cloud backup: {} ({}–{} h{})",
            if s.on { "on" } else { "off" },
            s.from_hour,
            s.to_hour,
            if s.limit.is_empty() {
                String::new()
            } else {
                format!(", at most {}/s", s.limit)
            }
        ));
        // Followed at once: the copy here (what waits tried again), and every machine
        // told again at the next look (within seconds).
        self.cloud_tick();
        let mut c = self.cloud.lock_ok();
        if let Some((_, b)) = &c.backup {
            b.wake();
        }
        for m in c.machines.values_mut() {
            m.sent.clear();
        }
        Ok(())
    }

    /// The fields of `v` changed in `s`, checked.
    fn cloud_change(&self, s: &mut Settings, v: &Value) -> Result<(), String> {
        if !v["remote"].is_null() {
            let r = Remote::from_json(&v["remote"])?;
            if let Remote::Folder { path, .. } = &r
                && !Path::new(path).is_absolute()
            {
                return Err("remote: a folder's full path".into());
            }
            s.sealed = self.sealed()?.seal(r.to_json().to_string().as_bytes());
        }
        if let Some(f) = v["folder"].as_str() {
            let f = f.trim().trim_matches('/');
            if f.contains("..") || f.contains(':') {
                return Err("folder: a plain folder name in the remote".into());
            }
            s.folder = f.to_owned();
        }
        for (k, h) in [("from_hour", &mut s.from_hour), ("to_hour", &mut s.to_hour)] {
            if let Some(x) = v[k].as_u64() {
                if x > 23 {
                    return Err(format!("{k}: 0 to 23"));
                }
                *h = x as u8;
            }
        }
        if let Some(l) = v["limit"].as_str() {
            s.limit = l.trim().to_owned();
        }
        if let Some(d) = v["keep_days"].as_u64() {
            if !(1..=3650).contains(&d) {
                return Err("keep_days: 1 to 3650".into());
            }
            s.keep_days = d as u32;
        }
        if !v["overdue_days"].is_null() {
            match v["overdue_days"].as_u64() {
                Some(d) if d <= u64::from(watch::OVERDUE_DAYS_MOST) => s.overdue_days = d as u32,
                _ => {
                    return Err(format!(
                        "overdue_days: 0 (not looked at) to {}",
                        watch::OVERDUE_DAYS_MOST
                    ));
                }
            }
        }
        if !v["hold_back_percent"].is_null() {
            match v["hold_back_percent"].as_u64() {
                Some(p) if p <= 100 => s.hold_back_percent = p as u32,
                _ => return Err("hold_back_percent: 0 to 100".into()),
            }
        }
        for (k, b) in [
            ("site", &mut s.site),
            ("library", &mut s.library),
            ("recordings", &mut s.recordings),
        ] {
            if let Some(x) = v[k].as_bool() {
                *b = x;
            }
        }
        if let Some(on) = v["on"].as_bool() {
            if on && s.sealed.is_empty() {
                return Err("where to first (remote, or a Google Drive sign-in)".into());
            }
            s.on = on;
        }
        // (Checked as a machine will take it.)
        if s.on {
            let plan = self.plan_of(s);
            Plan::from_json(&plan.plan().ok_or(SIGN_IN_AGAIN)?.to_json())?;
        }
        Ok(())
    }

    /// Copies now, outside the hours too: here, and on every machine (each sent the plan
    /// with it, within seconds; a machine coming online within [`NOW_LATE`] too).
    pub(super) fn cloud_backup_now(&self) -> Result<(), String> {
        let s = load(&self.dir, self.log_name.as_deref());
        if !s.on {
            return Err("cloud backup is off".into());
        }
        if let Some(why) = self.plan_of(&s).broken() {
            return Err(format!("{SIGN_IN_AGAIN} ({why})"));
        }
        self.cloud_tick();
        let now = idn_common::epoch::secs();
        let mut c = self.cloud.lock_ok();
        if let Some((_, b)) = &c.backup {
            b.run_now();
        }
        c.now_at = now;
        c.ask_at = now + ASK_AFTER_NOW;
        Ok(())
    }

    /// `cloud_drive_start {client_id?, client_secret?}` → `{"url"}`: Google's consent page
    /// for a Drive sign-in, to open in the person's browser.
    pub(super) fn cloud_drive_start(&self, v: &Value) -> Result<Value, String> {
        let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        // (One at a time: rclone waits on one port for it.)
        self.cloud.lock_ok().sign_in = None;
        let si = idn_rclone::drive::SignIn::start(&s("client_id"), &s("client_secret"))
            .map_err(|e| e.to_string())?;
        let url = si.consent_url().to_owned();
        self.cloud.lock_ok().sign_in = Some((std::time::Instant::now(), si));
        Ok(json!({ "url": url }))
    }

    /// `cloud_drive_finish {url, folder?, shared_drive?, client_id?, client_secret?}`: the
    /// address the browser went to after agreeing, pasted back: the Drive becomes where
    /// copies go (`shared_drive`: the ID of a shared drive the folder is in; none: the
    /// person's own Drive).
    pub(super) fn cloud_drive_finish(&self, v: &Value) -> Result<(), String> {
        let si = self
            .cloud
            .lock_ok()
            .sign_in
            .take()
            .filter(|(at, _)| at.elapsed() < SIGN_IN_LIFE)
            .map(|(_, si)| si)
            .ok_or("no sign-in under way (start it again)")?;
        let token = si
            .finish(v["url"].as_str().unwrap_or(""))
            .map_err(|e| e.to_string())?;
        let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        let r = Remote::Drive {
            token,
            service_account: String::new(),
            client_id: s("client_id"),
            client_secret: s("client_secret"),
            folder: if s("folder").is_empty() {
                "IDN".into()
            } else {
                s("folder")
            },
            shared_drive: s("shared_drive"),
        };
        self.cloud_backup(&json!({ "remote": r.to_json() }))
    }

    /// The folder the `site` job copies: the scheduled site backups' (§SM.8.1), once
    /// there is one; else why there is nothing to copy for the site (said in the status,
    /// not a copy that fails every night).
    fn site_source(&self) -> Result<PathBuf, &'static str> {
        if crate::backups::on_postgres(&self.dir) {
            return Err(
                "nothing to copy: the site's state is in Postgres, backed up with the database",
            );
        }
        let dir = self.backups_folder();
        if dir.is_dir() {
            Ok(dir)
        } else {
            Err("nothing to copy: no site backups made yet (turn scheduled backups on)")
        }
    }

    /// The jobs here: the site backups' folder, the library served here, Voice's
    /// recordings, each as the settings say and only when there.
    fn jobs_here(&self, s: &Settings) -> Vec<Job> {
        let mut jobs = Vec::new();
        if s.site
            && let Ok(dir) = self.site_source()
        {
            // (A backup being written: copied once it is whole.)
            jobs.push(restore::site_job(dir));
        }
        if s.library
            && let Some(dir) = served_library(&self.dir).map(|l| l.dir().to_owned())
        {
            jobs.push(Job {
                name: idn_cloud::backup::LIBRARY_JOB.into(),
                source: dir,
                exclude: idn_cloud::LIBRARY_EXCLUDE
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
            });
        }
        let rec: PathBuf = VOICE_RECORDINGS
            .iter()
            .fold(self.dir.clone(), |d, p| d.join(p));
        if s.recordings && rec.is_dir() {
            jobs.push(Job {
                name: "recordings-voice".into(),
                source: rec,
                exclude: vec!["*.part".into(), "*.tmp".into()],
            });
        }
        jobs
    }

    /// The copy here made to follow the settings (started, changed or stopped); cheap
    /// when nothing changed.
    fn cloud_tick(&self) {
        let _one = TICK.lock_ok();
        if self.cloud.lock_ok().stopped {
            return;
        }
        let s = {
            let _one = EDIT.lock_ok();
            let mut s = load(&self.dir, self.log_name.as_deref());
            // (This Site Manager's folder kept, as each machine's is.)
            if s.on {
                let fp = self.authority.ca_fingerprint();
                let (_, made) = folder_for(&mut s, &fp, &idn_open_protocol::discovery::hostname());
                if made && let Err(e) = store(&self.dir, &s) {
                    self.log_named(&format!("cloud backup: {e}"));
                }
            }
            s
        };
        let plan = match self.plan_of(&s) {
            Planned::On(p) => Some(*p),
            Planned::Off => None,
            // (One running goes on with the sign-in it has.)
            Planned::Broken(_) => return,
        };
        // (A change of the speed alone is taken by the copy running: not started again.)
        let speed = self
            .cloud
            .lock_ok()
            .speed
            .get_or_insert_with(|| idn_cloud::Speed::new(""))
            .clone();
        if let Some(p) = &plan {
            speed.set_limit(&p.limit);
        }
        let here = plan.map(|mut p| {
            p.jobs = self.jobs_here(&s);
            p
        });
        let here = here.filter(|p| !p.jobs.is_empty());
        let key = here
            .as_ref()
            .map(idn_cloud::backup::start_key)
            .unwrap_or_default();
        let mut c = self.cloud.lock_ok();
        if c.backup.as_ref().map(|(k, _)| k.as_str()) == Some(key.as_str()) {
            return;
        }
        // (The copy of the site's backups waits while a restore of them runs.)
        let hold = c.restore.hold.clone();
        // (The old one told to stop, not waited for on this thread, the panel's tick: the
        // new one's own thread waits for its end, so one rclone at a time works in its
        // folder.)
        let before = match c.backup.take() {
            Some((_, b)) => Some(b.stop_soon()),
            None => c.ending.take(),
        };
        match here {
            Some(p) => {
                let owed_in = self.dir.clone();
                let b = Backup::start_sharing(
                    before,
                    self.dir.join(CLOUD_WORK),
                    p,
                    Arc::new(move |j: &Job| {
                        // (A restore here of the site's backups or of the library
                        // served: their copy waits for it.)
                        if j.name == restore::SITE_JOB || j.name == idn_cloud::backup::LIBRARY_JOB {
                            restore::wait_while_held(&hold);
                        }
                        // (What a restore here still owes stays as it is in the copy.)
                        let mut rules = idn_cloud::restore::owed_rules(
                            &idn_cloud::restore::owed_file(&owed_in, &j.name),
                        );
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
                c.backup = Some((key, b));
            }
            None => c.ending = before,
        }
    }

    /// The Site Manager stopping: the copy here told to stop (waited for [`STOP_WAIT`] at
    /// most), a Google sign-in under way let go of. Nothing is started again.
    pub(super) fn cloud_stop(&self) {
        // (A tick under way ends first: what it starts is stopped here.)
        let _one = TICK.lock_ok();
        let (backup, ending, sign_in, verifying, restoring) = {
            let mut c = self.cloud.lock_ok();
            c.stopped = true;
            (
                c.backup.take(),
                c.ending.take(),
                c.sign_in.take(),
                c.verify.stop(),
                c.restore.stop(),
            )
        };
        drop(sign_in);
        // (A restore here told to stop above: it ends at the file under way, and lets go
        // of the copy waiting for it.)
        if let Some(r) = restoring
            && !r.wait_for(STOP_WAIT)
        {
            self.log_named(&format!(
                "cloud backup: the restore still ending {} s after the stop; it ends by itself",
                STOP_WAIT.as_secs()
            ));
        }
        // (A restore rehearsal told to stop above: it sees it within a tenth of a second,
        // a call to rclone under way aside.)
        if let Some(v) = verifying
            && !v.wait_for(STOP_WAIT)
        {
            self.log_named(&format!(
                "cloud backup: the check still ending {} s after the stop; it ends by itself",
                STOP_WAIT.as_secs()
            ));
        }
        let stopping = backup.map(|(_, b)| b.stop_soon()).or(ending);
        if stopping.and_then(|s| s.wait_for(STOP_WAIT)).is_some() {
            self.log_named(&format!(
                "cloud backup: the copy still ending {} s after the stop; it ends by itself",
                STOP_WAIT.as_secs()
            ));
        }
    }

    /// Every few seconds: the copy here once a minute ([`State::cloud_tick`]), and the
    /// machines due (a changed plan, a "now", their status) asked on a thread of its own.
    pub(super) fn cloud_poll(self: &Arc<Self>) {
        // A Google sign-in not finished in its time: let go of, rclone's sign-in (waiting
        // on its local port) stopped.
        let expired = {
            let mut c = self.cloud.lock_ok();
            if c.sign_in
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() >= SIGN_IN_LIFE)
            {
                c.sign_in.take()
            } else {
                None
            }
        };
        drop(expired);
        let now = idn_common::epoch::secs();
        let tick = {
            let mut c = self.cloud.lock_ok();
            let due = now.saturating_sub(c.ticked) >= TICK_EVERY;
            if due {
                c.ticked = now;
            }
            due
        };
        if tick {
            self.cloud_tick();
        }
        // What the copies said, looked at (a failure, a copy overdue, one finished again).
        self.cloud_watch();
        if self.cloud.lock_ok().asking {
            return;
        }
        let Some(link) = self.link_side.lock_ok().clone() else {
            return;
        };
        let online: Vec<(String, String)> = self
            .authority
            .devices()
            .into_iter()
            .filter(|d| !d.revoked && link.online(&d.fingerprint))
            .map(|d| (d.fingerprint, d.name))
            .collect();
        if online.is_empty() {
            return;
        }
        // Each machine's folder, given once and kept.
        let s = {
            let _one = EDIT.lock_ok();
            let mut s = load(&self.dir, self.log_name.as_deref());
            if s.on {
                let mut made = false;
                for (fp, name) in &online {
                    made |= folder_for(&mut s, fp, name).1;
                }
                if made && let Err(e) = store(&self.dir, &s) {
                    self.log_named(&format!("cloud backup: {e}"));
                }
            }
            s
        };
        let plan = self.plan_of(&s);
        // What each machine is due: (fingerprint, item, the "now" sent with it).
        let mut work: Vec<(String, String, Option<u64>)> = Vec::new();
        {
            let mut c = self.cloud.lock_ok();
            // (Machines go on in the hours with the plan they hold when the sign-in can't be
            // opened here.)
            let in_hours = s.on && idn_cloud::backup::in_hours(s.from_hour, s.to_hour);
            c.hours_now(in_hours, now);
            let now_open =
                plan.plan().is_some() && c.now_at > 0 && now.saturating_sub(c.now_at) <= NOW_LATE;
            let ask_out_of_turn = c.ask_at > 0 && now >= c.ask_at;
            for (fp, _) in &online {
                let folder = s.machines.get(fp).map(String::as_str).unwrap_or("");
                let m = c.machines.get(fp);
                let has = m.map_or(&Value::Null, |m| &m.has);
                let item = machine_item(&plan, folder, &s, has);
                // (A "now" goes only with the plan: one sent with a mere asking would count
                // as had.)
                let send_now = now_open
                    && needs_plan(has, &s) == Some(true)
                    && m.is_none_or(|m| m.now != c.now_at);
                let due = send_now
                    || m.is_none_or(|m| {
                        m.sent != item
                            || now.saturating_sub(m.at) >= ASK_EVERY
                            || (ask_out_of_turn && m.at < c.ask_at)
                            || (in_hours && now.saturating_sub(m.at) >= ASK_IN_HOURS)
                    });
                if due {
                    work.push((fp.clone(), item, send_now.then_some(c.now_at)));
                }
            }
        }
        if work.is_empty() {
            let mut c = self.cloud.lock_ok();
            if c.ask_at > 0 && now >= c.ask_at {
                c.ask_at = 0;
            }
            return;
        }
        self.cloud.lock_ok().asking = true;
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("idn-cloud-ask".into())
            .spawn(move || me.ask_machines(link.as_ref(), work));
        if spawned.is_err() {
            self.cloud.lock_ok().asking = false;
        }
    }

    /// Each machine in `work` sent its item (with `now` when one is given), its answer
    /// kept; asked again soon while one says a copy or a restore runs. A restore that
    /// ended since its last answer is said ([`restore`]).
    fn ask_machines(
        &self,
        link: &dyn crate::machine_ops::LinkSide,
        work: Vec<(String, String, Option<u64>)>,
    ) {
        // (Restores that ended, said once all are asked: (fingerprint, its `last`).)
        let mut restored: Vec<(String, Value)> = Vec::new();
        for (fp, item, now_for) in work {
            let body = match now_for {
                Some(_) => {
                    let mut v: Value = serde_json::from_str(&item).unwrap_or_default();
                    v["now"] = json!(true);
                    v.to_string()
                }
                None => item.clone(),
            };
            // (The "now" counts as sent once the machine answered, or may have had it: no
            // answer in time. Not when it never reached the machine: sent again while
            // the "now" lasts.)
            let (answer, reached) =
                match link.request(&fp, idn_cloud::LINK_CLOUD, body.into_bytes(), MACHINE_WAIT) {
                    Ok((st, body)) if st == idn_link::wire::ST_OK => {
                        (serde_json::from_slice(&body).unwrap_or(Value::Null), true)
                    }
                    Ok((_, body)) => (json!({ "error": String::from_utf8_lossy(&body) }), true),
                    Err(e) => (
                        json!({ "error": e.to_string() }),
                        e.kind() == io::ErrorKind::TimedOut,
                    ),
                };
            let mut c = self.cloud.lock_ok();
            let since = c.restore.since;
            let m = c.machines.entry(fp.clone()).or_default();
            m.sent = item;
            m.at = idn_common::epoch::secs();
            // (An answer without it, an error, leaves what was known.)
            if answer["has"].is_object() {
                m.has = answer["has"].clone();
            }
            m.answer = answer;
            if let Some(n) = now_for
                && reached
            {
                m.now = n;
            }
            if let Some(last) = restore::restore_news(&mut m.restore_seen, since, &m.answer) {
                restored.push((fp, last));
            }
        }
        if !restored.is_empty() {
            let s = load(&self.dir, self.log_name.as_deref());
            for (fp, last) in &restored {
                let folder = s.machines.get(fp).map(String::as_str).unwrap_or("");
                self.restore_said(last, folder, fp);
            }
        }
        let now = idn_common::epoch::secs();
        let mut c = self.cloud.lock_ok();
        c.asking = false;
        // (An answer older than a round of asking, from a machine gone since, says
        // nothing of now.)
        let running = c.machines.values().any(|m| {
            now.saturating_sub(m.at) < ASK_EVERY
                && (copy_running(&m.answer) || restore::restore_running(&m.answer))
        });
        let restoring = c
            .machines
            .values()
            .any(|m| now.saturating_sub(m.at) < ASK_EVERY && restore::restore_running(&m.answer));
        if restoring {
            c.ask_at = now + ASK_WHILE_RESTORING;
        } else if running {
            c.ask_at = now + ASK_WHILE_RUNNING;
        } else if c.ask_at <= now {
            // (One asked for after a "now" and still to come is kept.)
            c.ask_at = 0;
        }
    }

    /// For the status: the settings (never the sign-in), the copy here, each machine's.
    pub(super) fn cloud_state(&self) -> Value {
        let s = load(&self.dir, self.log_name.as_deref());
        let remote = self
            .remote_of(&s)
            .map(|r| r.map(|r| r.public_json()))
            .unwrap_or_else(|e| Some(json!({ "error": e })));
        // Why the backup, on, can't be made from here ("": it can, or it is off).
        let sign_in_error = self.plan_of(&s).broken().unwrap_or_default().to_owned();
        let own = self.own_folder(&s);
        // The site's machines (revoked or removed ones left out of the status) and which
        // are online now: an offline one's last answer is said as that.
        let members: BTreeMap<String, bool> = {
            let link = self.link_side.lock_ok().clone();
            self.authority
                .devices()
                .into_iter()
                .filter(|d| !d.revoked)
                .map(|d| {
                    let on = link.as_ref().is_some_and(|l| l.online(&d.fingerprint));
                    (d.fingerprint, on)
                })
                .collect()
        };
        // The site's job when it has nothing to copy: said as a job of its own.
        let site_note = (s.on && s.site).then(|| self.site_source().err()).flatten();
        let mut c = self.cloud.lock_ok();
        let verify = self.verify_state(&mut c.verify);
        let restore = self.restore_state(&mut c, &s, &members);
        let copies = match &c.record {
            Some(r) => r.copies_json(),
            None => watch::load_record(&self.dir, self.log_name.as_deref()).copies_json(),
        };
        let mut here = c.backup.as_ref().map(|(_, b)| b.status());
        if let Some(note) = site_note {
            let h = here
                .get_or_insert_with(|| json!({"program": "", "machine": own.clone(), "jobs": []}));
            if let Some(jobs) = h["jobs"].as_array_mut() {
                jobs.insert(
                    0,
                    json!({"name": "site", "folder": "", "running": false, "last_ok": 0,
                        "last_error": "", "failed_at": 0, "bytes": 0, "files": 0,
                        "retry_at": 0, "warning": "", "note": note}),
                );
            }
        }
        let machines: serde_json::Map<String, Value> = c
            .machines
            .iter()
            .filter_map(|(fp, m)| {
                let online = *members.get(fp)?;
                Some((
                    fp.clone(),
                    json!({"at": m.at, "answer": m.answer, "online": online,
                        "folder": s.machines.get(fp).cloned().unwrap_or_default()}),
                ))
            })
            .collect();
        json!({
            "on": s.on, "remote": remote, "folder": s.folder, "from_hour": s.from_hour,
            "to_hour": s.to_hour, "limit": s.limit, "keep_days": s.keep_days,
            "site": s.site, "library": s.library, "recordings": s.recordings,
            "overdue_days": s.overdue_days,
            "hold_back_percent": s.hold_back_percent,
            "sign_in_error": sign_in_error,
            "machine": own,
            "here": here,
            "signing_in": c.sign_in.is_some(),
            "machines": machines,
            "now_at": c.now_at,
            "copies": copies,
            "verify": verify,
            "restore": restore,
            "rclone": idn_rclone::RCLONE_VERSION,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_machine_keeps_a_folder_of_its_own() {
        let mut s = Settings::default();
        let (a, made) = folder_for(&mut s, "3fa9c1aa", "Stage PC");
        assert_eq!((a.as_str(), made), ("Stage PC (3fa9c1)", true));
        // Kept: renamed, it goes on in its folder.
        assert_eq!(
            folder_for(&mut s, "3fa9c1aa", "Lobby").0,
            "Stage PC (3fa9c1)"
        );
        // One of the same name whose fingerprint starts alike: more of it.
        let (b, _) = folder_for(&mut s, "3FA9C1bb", "stage pc");
        assert_eq!(b, "stage pc (3fa9c1bb)");
        assert_ne!(a, b);
        // Kept with the settings.
        let back = Settings::from_json(&s.to_json());
        assert_eq!(back.machines, s.machines);
    }

    #[test]
    fn a_machine_is_sent_its_folder_with_the_plan() {
        let s = Settings {
            library: true,
            recordings: false,
            ..Default::default()
        };
        let plan = Plan {
            remote: Remote::Folder {
                path: "/mnt/nas".into(),
                mount: None,
                create: false,
            },
            folder: "IDN".into(),
            machine: "Site Manager (aaaaaa)".into(),
            hold_back_percent: 80,
            ..Default::default()
        };
        let has = json!({"library": true, "recordings": false});
        let item = |plan: &Planned, has: &Value| -> Value {
            serde_json::from_str(&machine_item(plan, "Stage PC (3fa9c1)", &s, has)).unwrap()
        };
        let v = item(&Planned::On(Box::new(plan)), &has);
        let p = Plan::from_json(&v["plan"]).unwrap();
        assert_eq!(p.machine, "Stage PC (3fa9c1)");
        assert_eq!(v["library"], true);
        assert_eq!(v["recordings"], false);
        assert_eq!(p.hold_back_percent, 80);
        let none = item(&Planned::Off, &has);
        assert!(none.get("plan").is_some_and(Value::is_null));
        // Off: dropped, even by one not asked yet.
        assert!(
            item(&Planned::Off, &Value::Null)
                .get("plan")
                .is_some_and(Value::is_null)
        );
    }

    #[test]
    fn the_plan_goes_only_where_something_is_copied() {
        let s = Settings {
            library: true,
            recordings: false,
            ..Default::default()
        };
        let plan = Plan {
            remote: Remote::Folder {
                path: "/mnt/nas".into(),
                mount: None,
                create: false,
            },
            folder: "IDN".into(),
            ..Default::default()
        };
        let plan = Planned::On(Box::new(plan));
        let item = |has: Value| -> Value {
            serde_json::from_str(&machine_item(&plan, "Lobby (aaaaaa)", &s, &has)).unwrap()
        };
        // Not known yet: only asked; a plan it holds is kept (no "plan" at all).
        let v = item(Value::Null);
        assert_eq!(v["status"], true);
        assert!(v.get("plan").is_none());
        // Nothing to copy (an empty library, recordings not copied): told none.
        let v = item(json!({"library": false, "recordings": true}));
        assert!(v.get("plan").is_some_and(Value::is_null));
        // A library with files: the plan.
        assert!(item(json!({"library": true, "recordings": false}))["plan"].is_object());
        assert_eq!(needs_plan(&Value::Null, &s), None);
    }

    /// A sign-in that can't be opened here is not a backup turned off: no machine is told
    /// to drop the plan it holds, whatever it holds.
    #[test]
    fn a_sign_in_that_cant_be_opened_takes_no_plan_back() {
        let s = Settings {
            library: true,
            ..Default::default()
        };
        let broken = Planned::Broken("sealed with another machine's key".into());
        for has in [
            Value::Null,
            json!({"library": true, "recordings": false}),
            json!({"library": false, "recordings": false}),
        ] {
            let v: Value =
                serde_json::from_str(&machine_item(&broken, "Lobby (aaaaaa)", &s, &has)).unwrap();
            assert_eq!(v, json!({ "status": true }), "{has}");
        }
    }

    #[test]
    fn the_share_that_holds_a_run_back_is_kept() {
        assert_eq!(Settings::from_json(&json!({})).hold_back_percent, 50);
        for p in [0, 80, 100] {
            let s = Settings {
                hold_back_percent: p,
                ..Default::default()
            };
            assert_eq!(Settings::from_json(&s.to_json()).hold_back_percent, p);
        }
    }

    #[test]
    fn machines_asked_soon_after_the_hours_end() {
        let mut c = Running::default();
        c.hours_now(true, 100);
        assert_eq!(c.ask_at, 0);
        c.hours_now(false, 200);
        assert_eq!(c.ask_at, 200 + ASK_AFTER_HOURS);
        // Once: out of the hours, no more.
        c.ask_at = 0;
        c.hours_now(false, 260);
        assert_eq!(c.ask_at, 0);
        // An ask still to come sooner is kept.
        c.hours_now(true, 300);
        c.ask_at = 305;
        c.hours_now(false, 301);
        assert_eq!(c.ask_at, 305);
    }

    #[test]
    fn running_copies_seen_in_answers() {
        assert!(copy_running(
            &json!({"backup": {"jobs": [{"name": "library", "running": true}]}})
        ));
        assert!(!copy_running(
            &json!({"backup": {"jobs": [{"name": "library", "running": false}]}})
        ));
        assert!(!copy_running(&json!({"backup": null})));
        assert!(!copy_running(&json!({"error": "no answer"})));
    }
}
