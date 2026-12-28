//! This Site Manager's own part of the cloud backup: what it wants copied and the folders
//! it has ([`Here`], the [`Program`] of its [`idn_cloud::Runner`]): the scheduled site
//! backups, the library the hosting program serves here, Voice's recordings, and the folders
//! of this machine's programs (their recordings, the daily copies of their settings), which
//! its Node hands over ([`idn_open_protocol::node::folders::hand_over`]): this machine is sent
//! no plan of its own.

use super::*;
use idn_cloud::verify::{Only, Report};
use std::sync::atomic::{AtomicBool, Ordering};

/// Voice's recordings, in the Site Manager's folder (`voice/rec`, §SM.12).
const VOICE_RECORDINGS: [&str; 2] = ["voice", "rec"];
/// Why Voice's recordings aren't copied while each is sent to a storage location.
const VOICE_SENDS: &str = "nothing to copy: Voice sends its recordings to a storage location";

/// Why a program's folder isn't copied: the site's keys are there, or could be.
const AROUND_THE_SITE: &str =
    "nothing to copy: the Site Manager's own folder, or one in or around it, is never copied";

/// This Site Manager as the runner sees it: nothing is wanted until its state is there
/// ([`Cloud::begin`]), nor after.
#[derive(Default)]
pub(super) struct Here {
    of: std::sync::OnceLock<Weak<State>>,
    /// This machine's Node had handed its programs' folders over at the last look.
    told: AtomicBool,
}

impl Here {
    pub(super) fn is(&self, state: &Arc<State>) {
        let _ = self.of.set(Arc::downgrade(state));
    }

    pub(super) fn state(&self) -> Option<Arc<State>> {
        self.of.get()?.upgrade()
    }

    /// Whether what is copied here is with this machine's programs' folders.
    pub(super) fn told(&self) -> bool {
        self.told.load(Ordering::Relaxed)
    }
}

impl Program for Here {
    fn wanted(&self) -> Wanted {
        let Some(state) = self.state() else {
            return Wanted::Off;
        };
        // (This Site Manager's folder kept, as each machine's is.)
        let own = (
            state.authority.ca_fingerprint(),
            idn_open_protocol::discovery::hostname(),
        );
        let s = state.cloud_settings_with(std::slice::from_ref(&own));
        match state.plan_of(&s) {
            Planned::Off => Wanted::Off,
            // (A location that is a machine's own: that machine alone copies to it.)
            Planned::On(plan) if !plan.location.is_for(SITE_MANAGER) => Wanted::Off,
            Planned::On(plan) => Wanted::On {
                plan,
                parts: s.parts,
            },
            Planned::Broken(why) => Wanted::Broken(why.text),
        }
    }

    fn folders(&self) -> Vec<Folder> {
        self.state().map(|s| s.folders_here()).unwrap_or_default()
    }

    /// Voice's recordings that wait to be sent to their storage location: they go there, and
    /// leave the folder.
    fn leave_out(&self, job: &str) -> Vec<String> {
        let voice = self
            .state()
            .filter(|_| job == VOICE_JOB)
            .and_then(|s| s.voice.lock_ok().clone());
        voice
            .map(|v| v.waiting_to_be_sent())
            .unwrap_or_default()
            .into_iter()
            .map(|id| format!("/{id}.vfr"))
            .collect()
    }

    fn log(&self, line: &str) {
        match self.state() {
            Some(s) => s.log_named(line),
            None => idn_open_protocol::log::log(line),
        }
    }

    fn kept(&self) {
        if let Some(s) = self.state() {
            crate::files::changed(&s.dir);
        }
    }

    fn restored(&self, last: &Value) {
        if let Some(s) = self.state() {
            s.restore_said(last, "", "");
        }
    }

    fn checked(&self, report: &Report, only: &Only) {
        if let Some(s) = self.state() {
            s.verify_said(report, only);
        }
    }
}

impl State {
    /// The site's backups: the scheduled ones' folder (§SM.8.1), once there is one; else
    /// why there is nothing to copy for the site.
    fn site_folder(&self) -> Folder {
        if crate::backups::on_postgres(&self.dir) {
            return Folder::none(
                Part::Site,
                "nothing to copy: the site's state is in Postgres, backed up with the database",
            );
        }
        let dir = self.backups_folder();
        if dir.is_dir() {
            Folder::site(dir)
        } else if self.backups_without_passphrase() {
            Folder::none(
                Part::Site,
                "nothing to copy: scheduled backups are on, but no passphrase is set on this \
                 machine: give it again (backup_schedule {passphrase})",
            )
        } else {
            Folder::none(
                Part::Site,
                "nothing to copy: no site backups made yet (turn scheduled backups on)",
            )
        }
    }

    /// The library the hosting program serves here, while it is open.
    pub(super) fn served_library(&self) -> Option<Arc<LibraryServer>> {
        let link = self.link_side.lock_ok().clone();
        link.and_then(|l| l.served_library())
    }

    /// The folders of this machine's programs, as its Node handed them over; `None`: it
    /// handed over none.
    fn programs_folders(&self) -> Option<Vec<Folder>> {
        let told =
            idn_open_protocol::node::folders::handed_over(&self.dir).unwrap_or_else(|e| {
                self.log_named(&format!("cloud backup: this machine's folders: {e}"));
                None
            })?;
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
        let own = real(&self.dir);
        let folder = |f: idn_open_protocol::node::folders::OwnFolder| {
            let at = real(&f.path);
            let mut one = Folder::of_program(&f.name, f.path, &f.leave_out)?;
            if at.starts_with(&own) || own.starts_with(&at) {
                one.note = AROUND_THE_SITE.to_owned();
            }
            Some(one)
        };
        // (Voice's name is taken here.)
        let named = told.into_iter().filter(|f| f.name != VOICE_JOB);
        Some(named.filter_map(folder).collect())
    }

    /// The copy of this machine's program folder `job`, if its Node handed that one over.
    pub(super) fn program_job(&self, job: &str) -> Option<idn_cloud::Job> {
        self.programs_folders()?
            .into_iter()
            .find(|f| f.job.name == job && f.note.is_empty())
            .map(|f| f.job)
    }

    pub(super) fn folders_here(&self) -> Vec<Folder> {
        let mut all = vec![self.site_folder()];
        all.extend(
            self.served_library()
                .map(|l| Folder::library(l.dir().to_owned())),
        );
        let rec: PathBuf = VOICE_RECORDINGS
            .iter()
            .fold(self.dir.clone(), |d, p| d.join(p));
        // (With Voice alone: a Site Manager without has none to say anything of.)
        let mut rec = Folder::of_program(VOICE_JOB, rec, &[]).filter(Folder::is_there);
        let voice = self.voice.lock_ok().clone();
        if let Some(f) = &mut rec
            && voice.is_some_and(|v| !v.keeps_recordings())
        {
            f.note = VOICE_SENDS.to_owned();
        }
        all.extend(rec);
        let programs = self.programs_folders();
        self.cloud
            .here
            .told
            .store(programs.is_some(), Ordering::Relaxed);
        all.extend(programs.unwrap_or_default());
        all
    }
}
