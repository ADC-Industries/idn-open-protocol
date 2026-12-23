//! Backup to the cloud (idn-site-manager.md §SM.8.2): set up once here for the whole site,
//! each machine doing its part through rclone (`idn_cloud`): this Site Manager copies what
//! it holds itself ([`here`]: its scheduled site backups' folder (§N.42), the library its
//! hosting program serves here, Voice's recordings) by the same runner a machine's Node
//! has ([`idn_cloud::Runner`]: the copy, a restore or a check, one of those at a time);
//! each machine that holds files the settings copy is sent the plan
//! ([`idn_cloud::LINK_CLOUD`]) and copies those ([`machines`]: what it holds is in its
//! answer; until that is known it is only asked, and one holding nothing is told none).
//! Copies are readable without IDN (files under their names; site backups as the
//! `.idnsite` files they are; a library with its index as JSON).
//!
//! Each machine copies into folders of its own (`JOB/MACHINE`, [`idn_cloud::backup`]): the
//! name of each is given here once ([`settings::folder_for`]: the machine's name and the
//! start of its fingerprint) and kept with the settings, so a renamed machine goes on in
//! its folder.
//!
//! Kept in [`settings::CLOUD_FILE`]: where (its sign-in sealed with this machine's key,
//! [`idn_cloud::Sealed`], the key in [`idn_cloud::sealed::KEY_FILE`], which site backups
//! leave out: a restore to another machine signs in again), when, how fast, what, and the
//! machines' folders.
//!
//! A sign-in that can't be opened here (the site restored without that key) is not a
//! backup turned off ([`settings::Planned::Broken`]): machines are only asked how they do
//! and go on with the plan they hold, the watch keeps its records, and it is said as an
//! event and in the status until the remote is set again.
//!
//! What each copy does is watched ([`watch`]): a copy that fails, or that hasn't finished
//! for the days set, is said as an event, and again when it finishes; so is one that
//! finished before whose machine holds no files for it now (sent no plan, it lists no
//! such copy: the watch keeps it, failing, from its record). A restore rehearsal
//! ([`verify`]) reads the copies in the remote back without restoring them; a restore
//! ([`restore`]) brings one back, here for the site's backups, else on its machine.

mod here;
mod machines;
mod restore;
mod settings;
mod status;
mod verify;
mod watch;

use super::*;
use idn_cloud::{Folder, Part, Parts, Plan, Program, Rules, Runner, Sealed, Wanted};
use idn_library::server::LibraryServer;
use idn_rclone::Remote;
use machines::Running;
use serde_json::{Value, json};
use settings::{NO_REMOTE, Planned, SIGN_IN_AGAIN, Settings};
use std::collections::BTreeMap;
use std::sync::Weak;

/// How long a machine is waited for.
const MACHINE_WAIT: Duration = Duration::from_secs(10);
/// A Google sign-in not finished in this long is let go of (rclone's sign-in stopped).
const SIGN_IN_LIFE: Duration = Duration::from_secs(15 * 60);
/// The job of Voice's recordings.
const VOICE_JOB: &str = "recordings-voice";

/// The cloud backup of one Site Manager: its own copy, and what the machines do.
pub(super) struct Cloud {
    here: Arc<here::Here>,
    runner: Runner,
    /// The settings' changes one at a time (an API call, the machines' folders given).
    edit: Mutex<()>,
    opened: settings::Opened,
    running: Mutex<Running>,
}

impl Cloud {
    /// Of the Site Manager whose folder is `dir`: nothing runs before [`Cloud::begin`].
    pub(super) fn new(dir: &Path) -> Cloud {
        let here = Arc::new(here::Here::default());
        Cloud {
            runner: Runner::new(dir, here.clone()),
            here,
            edit: Mutex::default(),
            opened: Default::default(),
            running: Mutex::new(Running::new()),
        }
    }

    /// The copy here follows the settings of `state` (whose cloud backup this is) from now
    /// on.
    pub(super) fn begin(&self, state: &Arc<State>) {
        self.here.is(state);
        self.runner.begin();
    }
}

impl State {
    /// `cloud_backup {on?, remote?, folder?, from_hour?, to_hour?, limit?, keep_days?,
    /// hold_back_percent?, site?, library?, recordings?, settings?, overdue_days?}` (admins): the
    /// fields given.
    /// `remote`: `{"kind": "folder"|"smb"|"s3"|"drive"|"rclone", …}` with its sign-in (a
    /// Google Drive here with a service account's key, `service_account`; signed in as a
    /// person: [`State::cloud_drive_finish`]). `overdue_days`: 0 to 365 (0: not looked at).
    /// The others' ranges: [`Rules`]; what is copied, on or off: [`Parts`].
    pub(super) fn cloud_backup(&self, v: &Value) -> Result<(), String> {
        let s = {
            let _one = self.cloud.edit.lock_ok();
            let mut s = self.cloud_settings();
            self.cloud_change(&mut s, v)?;
            settings::store(&self.dir, &s).map_err(|e| e.to_string())?;
            s
        };
        self.log(&format!(
            "cloud backup: {} ({}–{} h{})",
            if s.on { "on" } else { "off" },
            s.rules.from_hour,
            s.rules.to_hour,
            if s.rules.limit.is_empty() {
                String::new()
            } else {
                format!(", at most {}/s", s.rules.limit)
            }
        ));
        // Followed at once: the copy here (what waits tried again), and every machine
        // told again at the next look (within seconds).
        self.cloud.runner.follow();
        self.cloud.runner.wake();
        for m in self.cloud.running.lock_ok().machines.values_mut() {
            m.sent.clear();
        }
        Ok(())
    }

    /// Copies now, outside the hours too: here, and on every machine (each sent the plan
    /// with it, within seconds; a machine coming online within [`machines::NOW_LATE`] too).
    pub(super) fn cloud_backup_now(&self) -> Result<(), String> {
        let s = self.cloud_settings();
        match self.plan_of(&s) {
            Planned::On(_) => {}
            Planned::Off => return Err("cloud backup is off".into()),
            Planned::Broken(why) => return Err(format!("{SIGN_IN_AGAIN} ({why})")),
        }
        self.cloud.runner.follow();
        self.cloud.runner.run_now();
        self.cloud
            .running
            .lock_ok()
            .asked_now(idn_common::epoch::secs());
        Ok(())
    }

    /// `cloud_drive_start {client_id?, client_secret?}` → `{"url"}`: Google's consent page
    /// for a Drive sign-in, to open in the person's browser.
    pub(super) fn cloud_drive_start(&self, v: &Value) -> Result<Value, String> {
        let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        // (One at a time: rclone waits on one port for it.)
        self.cloud.running.lock_ok().sign_in = None;
        let si = idn_rclone::drive::SignIn::start(&s("client_id"), &s("client_secret"))
            .map_err(|e| e.to_string())?;
        let url = si.consent_url().to_owned();
        self.cloud.running.lock_ok().sign_in = Some((std::time::Instant::now(), si));
        Ok(json!({ "url": url }))
    }

    /// `cloud_drive_finish {url, folder?, shared_drive?, client_id?, client_secret?}`: the
    /// address the browser went to after agreeing, pasted back: the Drive becomes where
    /// copies go (`shared_drive`: the ID of a shared drive the folder is in; none: the
    /// person's own Drive).
    pub(super) fn cloud_drive_finish(&self, v: &Value) -> Result<(), String> {
        let si = self
            .cloud
            .running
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

    /// The Site Manager stopping: all of it told to stop, a Google sign-in under way let go
    /// of; nothing is started again. Not waited for ([`State::cloud_stop`] does).
    pub(super) fn cloud_tell_stop(&self) {
        let sign_in = {
            let mut c = self.cloud.running.lock_ok();
            c.stopped = true;
            c.sign_in.take()
        };
        drop(sign_in);
        self.cloud.runner.tell_stop();
    }

    /// [`State::cloud_tell_stop`], and what it told waited for a few seconds at most, all
    /// together ([`idn_cloud::Timing::stop`]).
    pub(super) fn cloud_stop(&self) {
        self.cloud_tell_stop();
        self.cloud.runner.stop();
    }
}
