//! Backup to the cloud (idn-site-manager.md §SM.8.2): set up once here for the whole site,
//! each machine doing its part through rclone (`idn_cloud`): this Site Manager copies what
//! it holds itself ([`here`]: its scheduled site backups' folder (§N.42), the library its
//! hosting program serves here, Voice's recordings, the folders of this machine's programs,
//! which its Node hands over) by the same runner a machine's Node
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
//! Kept in [`settings::CLOUD_FILE`]: where (a storage location by its id, and the folder in
//! it), when, what, and the machines' folders. The location, its sign-in and how fast it
//! goes are the site's storage locations' ([`crate::storage`]), which send each machine
//! those it uses; one of a single machine (a folder of its disk) is copied to by that
//! machine alone.
//!
//! A location that can't be used here (the site restored without the key its sign-in is
//! sealed with) is not a backup turned off ([`settings::Planned::Broken`]): machines are
//! only asked how they do and go on with the plan they hold, the watch keeps its records,
//! and the location says so as any outage of it is said, until it is entered again.
//!
//! What each copy does is watched ([`watch`]): a copy that fails, or that hasn't finished
//! for the days set, is said as an event, and again when it finishes; so is one that
//! finished before whose machine holds no files for it now (sent no plan, it lists no
//! such copy: the watch keeps it, failing, from its record). A restore rehearsal
//! ([`verify`]) reads the copies there back without restoring them; a restore
//! ([`restore`]) brings one back, here for the site's backups, else on its machine. A new
//! machine takes the place of a lost one from what a destination holds ([`sources`]).

mod here;
mod machines;
mod restore;
mod settings;
mod sources;
mod status;
mod verify;
mod watch;

use super::*;
use idn_cloud::{Folder, Location, Part, Parts, Plan, Program, Rules, Runner, Wanted};
use idn_library::server::LibraryServer;
use idn_storage::{SITE_MANAGER, Scope};
use machines::Running;
use serde_json::{Value, json};
use settings::{Planned, Settings};
use std::collections::BTreeMap;
use std::sync::Weak;

/// How long a machine is waited for.
const MACHINE_WAIT: Duration = Duration::from_secs(10);
/// The job of Voice's recordings.
const VOICE_JOB: &str = "recordings-voice";
/// The cloud backup as a user of its storage location, for people.
const USE: &str = "cloud copy";

/// The cloud backup of one Site Manager: its own copy, and what the machines do.
pub(super) struct Cloud {
    here: Arc<here::Here>,
    runner: Runner,
    /// The settings' changes one at a time (an API call, the machines' folders given).
    edit: Mutex<()>,
    /// The settings as read last.
    last: settings::Last,
    running: Mutex<Running>,
    /// A lost Site Manager's place being taken here.
    taking: sources::Taking,
}

impl Cloud {
    /// Of the Site Manager whose folder is `dir`: nothing runs before [`Cloud::begin`].
    pub(super) fn new(dir: &Path) -> Cloud {
        let here = Arc::new(here::Here::default());
        Cloud {
            runner: Runner::new(dir, here.clone()),
            here,
            edit: Mutex::default(),
            last: Default::default(),
            running: Mutex::new(Running::new()),
            taking: Default::default(),
        }
    }

    /// The copy here follows the settings of `state` (whose cloud backup this is) from now
    /// on.
    pub(super) fn begin(&self, state: &Arc<State>) {
        state.cloud_uses(&state.cloud_settings());
        self.here.is(state);
        self.runner.begin();
    }
}

/// The runner's refusal to begin a job: another runs, or it is stopping.
fn busy(why: String) -> SiteError {
    Code::Busy.why(why)
}

impl State {
    /// `cloud_backup {on?, location?, folder?, from_hour?, to_hour?, keep_days?,
    /// hold_back_percent?, leftover_hours?, site?, library?, recordings?, settings?,
    /// overdue_days?}` (admins): the fields given. `location`: a storage location's id
    /// (`storage.locations`; "" none, with the backup off). `overdue_days`: 0 to 365 (0: not
    /// looked at). The others' ranges: [`Rules`]; what is copied, on or off: [`Parts`].
    /// Another field is refused (a destination's own belong to its location).
    pub(super) fn cloud_backup(&self, v: &Value) -> Result<(), SiteError> {
        const FIELDS: &[&str] = &[
            "on",
            "location",
            "folder",
            "from_hour",
            "to_hour",
            "keep_days",
            "hold_back_percent",
            "leftover_hours",
            "overdue_days",
            "site",
            "library",
            "recordings",
            "settings",
        ];
        crate::commands::only_fields(v, FIELDS)?;
        let s = {
            let _one = self.cloud.edit.lock_ok();
            let mut s = self.cloud_settings();
            self.cloud_change(&mut s, v)?;
            settings::store(&self.dir, &s)?;
            self.cloud_uses(&s);
            s
        };
        self.log(&format!(
            "cloud backup: {} ({}–{} h)",
            if s.on { "on" } else { "off" },
            s.rules.from_hour,
            s.rules.to_hour,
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
    pub(super) fn cloud_backup_now(&self) -> Result<(), SiteError> {
        let s = self.cloud_settings();
        match self.plan_of(&s) {
            Planned::On(_) => {}
            Planned::Off => return Err(Code::Conflict.why("cloud backup is off")),
            Planned::Broken(why) => return Err(why),
        }
        self.cloud.runner.follow();
        self.cloud.runner.run_now();
        self.cloud
            .running
            .lock_ok()
            .asked_now(idn_common::epoch::secs());
        Ok(())
    }

    /// The Site Manager stopping: all of it told to stop; nothing is started
    /// again. Not waited for ([`State::cloud_stop`] does).
    pub(super) fn cloud_tell_stop(&self) {
        self.cloud.running.lock_ok().stopped = true;
        self.cloud.runner.tell_stop();
    }

    /// [`State::cloud_tell_stop`], and what it told waited for a few seconds at most, all
    /// together ([`idn_cloud::Timing::stop`]).
    pub(super) fn cloud_stop(&self) {
        self.cloud_tell_stop();
        self.cloud.runner.stop();
    }
}
