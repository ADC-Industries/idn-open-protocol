//! Scheduled site backups (idn-node.md §N.42): the site's backup (idn-site-manager.md §SM.8) made by itself
//! every few hours into the folder `backups` of the Site Manager's folder, the newest kept;
//! and with a storage location named ([`crate::storage`]), sent from there into a folder of
//! it, where the newest are kept too. A backup is made whether the location can be reached
//! or not: what couldn't be sent is sent once it can, and the location says why it couldn't.
//! Sending has a thread of its own ([`begin_every`]): one that is slow, held by a pause or
//! hung on a share that is gone keeps no backup from being made.
//!
//! Of the site's backups the newest are kept, whichever host made them: the site's id is in
//! each name ([`own_made`]), so a Site Manager under another host name (a container made
//! again, a machine in a lost one's place) goes on with the same series, and another site's
//! in a shared folder are never touched.
//!
//! The schedule is kept in
//! `backup-schedule.json`; its passphrase sealed with this machine's key in a file of its
//! own ([`PASSPHRASE_FILE`]), in no backup and no snapshot: a site restored on another
//! machine is given it again.

use super::*;
use std::sync::Weak;

mod archive;
mod due;
mod members;
mod names;
mod schedule;
mod send;

pub use archive::Staged;
pub(crate) use archive::{
    VOICE_LEFT_OUT, VoiceStore, keep_locations, make, make_stopped, on_postgres, only_on_redb,
    stage, sweep_half_made, voice_store,
};
use due::{ended, is_due, shown_error, without_passphrase};
pub(crate) use members::{
    MACHINES_JOINED, machines_joined, note_own_service, note_this_machine, others, this_machine,
};
use names::{files_in, new_name, own_prefix, prune, stamp_now};
use schedule::Schedule;
pub(crate) use schedule::{sets_nothing, store_passphrase};
use send::{Sending, Told};

/// The schedule's file.
pub(super) const SCHEDULE_FILE: &str = "backup-schedule.json";
/// The backups' passphrase, sealed with this machine's key ([`idn_cloud::Sealed`]).
pub(super) const PASSPHRASE_FILE: &str = "backup-passphrase.sealed";
/// The backups' folder (in the Site Manager's folder; left out of the backups themselves).
pub(super) const DEFAULT_FOLDER: &str = "backups";

/// In the Site Manager's folder: the key fingerprint of the machine it runs on
/// (`Config::host`, else `IDN_SITE_HOST_SPKI`), written at each start, none: no file.
/// Of this machine, not of the site: never in a backup, kept through a restore.
pub(crate) const THIS_MACHINE: &str = "this-machine.txt";
/// In the Site Manager's folder: the key fingerprints of the services this machine's host
/// joined with `join_own_site`, one a line. Of this machine, as [`THIS_MACHINE`].
pub(crate) const OWN_SERVICES: &str = "own-services.txt";

/// The backups' passphrase in memory: never in a debug line, never in the schedule's file.
#[derive(Clone, PartialEq, Default)]
pub(super) struct Passphrase(idn_common::secret::Secret);

impl std::fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() {
            "(none)"
        } else {
            "(hidden)"
        })
    }
}

impl std::ops::Deref for Passphrase {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// Why no backup is made without a passphrase.
const NO_PASSPHRASE: &str = "no passphrase for the backups on this machine: give it again \
     (backup_schedule; a site restored from a backup or moved to another machine comes \
     without it)";

/// The scheduled backups as a user of their storage location, for people.
const USE: &str = "site backup";

/// The event of a scheduled backup failing.
const FAILED: &str = "site_backup_failed";

/// What keeps a Site Manager's scheduled backups in order.
#[derive(Default)]
pub(super) struct Backups {
    /// One backup made at a time (the schedule's and the API's wrote over each other).
    making: Mutex<()>,
    /// The schedule read, changed and written back by one at a time.
    schedule: Mutex<()>,
    /// A backup made, or the location changed: sent at the next step, not the next look.
    send: AtomicBool,
    /// The Site Manager stops: what is being sent ends, and nothing more is.
    stop: AtomicBool,
    /// The round of sending under way (one at a time), ended by this.
    sending: Mutex<Option<Sending>>,
    /// The next try, as the location's health has it from here.
    told: Mutex<Option<Told>>,
    /// The schedule as read last, for the status while its file can't be read.
    last: Mutex<Last>,
    /// The log has it that the location keeps what is to be removed there.
    said_kept: AtomicBool,
}

/// What is known of the schedule's file from the last look at it ([`State::schedule`]).
#[derive(Default)]
struct Last {
    schedule: Schedule,
    /// What the last runs left, while the file can't be written ([`lay_run`]).
    run: Option<Schedule>,
    /// Why it can't be read now.
    unread: Option<String>,
    /// It was damaged, and that is still to be said ([`State::backups_say_damaged`]).
    damaged: bool,
}

/// Why there is no schedule any more, for people.
const DAMAGED: &str = "the schedule's file was damaged and set aside: scheduled backups are \
     off until they are set again (backup_schedule)";

/// Looks whether a scheduled backup is due, once a minute, and sends those made to the
/// location, until `stop`.
pub(super) fn begin(state: &Arc<State>, stop: Arc<AtomicBool>) -> io::Result<()> {
    begin_every(state, stop, Duration::from_secs(2), Duration::from_secs(60))
}

/// [`begin`], with a look every `look` and what is asked for followed within `step`. Making
/// them and sending them have a thread each: sending takes as long as the location does.
pub(super) fn begin_every(
    state: &Arc<State>,
    stop: Arc<AtomicBool>,
    step: Duration,
    look: Duration,
) -> io::Result<()> {
    if let Ok(s) = state.schedule() {
        state.backups_use(&s);
    }
    state.backups_say_damaged();
    state.backups_look_for_passphrase();
    let mut looked = std::time::Instant::now();
    steps(state, &stop, step, "idn-site-backups", move |s| {
        let Some(s) = s.upgrade() else { return };
        // (Found by any look at the schedule, the status's too.)
        s.backups_say_damaged();
        if looked.elapsed() < look {
            return;
        }
        // (Here: a round that is stuck holds the thread that sends.)
        s.backups_look_at_sending();
        s.backup_tick();
        looked = std::time::Instant::now();
    })?;
    let mut looked = std::time::Instant::now();
    steps(state, &stop, step, "idn-site-send", move |s| {
        let due = looked.elapsed() >= look;
        if due {
            looked = std::time::Instant::now();
        }
        let round = s.upgrade().and_then(|s| {
            let asked = s.backups.send.swap(false, Ordering::Relaxed);
            let again = s.backups.told_is_over(idn_common::epoch::secs());
            (due || asked || again)
                .then(|| s.backups_due(asked))
                .flatten()
        });
        // (The state isn't held meanwhile: a place that never answers would keep the site's
        // files open after its stop.)
        let Some(round) = round else { return };
        let sent = round.run();
        if let Some(s) = s.upgrade() {
            s.backups_sent(&round, sent);
        }
    })
}

/// `each` run every `step` on a thread called `name`, until `stop` or the end of `state`;
/// not begun once the site is stopping (it holds the store meanwhile).
fn steps(
    state: &Arc<State>,
    stop: &Arc<AtomicBool>,
    step: Duration,
    name: &str,
    mut each: impl FnMut(&Weak<State>) + Send + 'static,
) -> io::Result<()> {
    let (state, stop) = (Arc::downgrade(state), stop.clone());
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(step);
                let closing = match state.upgrade() {
                    Some(s) => s.authority.closing(),
                    None => return,
                };
                if !closing && !stop.load(Ordering::Relaxed) {
                    each(&state);
                }
            }
        })
        .map(drop)
}

impl State {
    /// Says that the schedule's file was damaged, once: a scheduled backup that failed
    /// ([`ended`]), over when one is made again. With nothing locked: whoever hears of it may
    /// look at the schedule.
    fn backups_say_damaged(&self) {
        if !std::mem::take(&mut self.backups.last.lock_ok().damaged) || on_postgres(&self.dir) {
            return;
        }
        let said = {
            let _one = self.backups.schedule.lock_ok();
            let Ok(mut s) = self.schedule() else {
                // (Said at a later look.)
                self.backups.last.lock_ok().damaged = true;
                return;
            };
            s.tries = 0;
            let said = ended(&mut s, Err(DAMAGED), idn_common::epoch::secs());
            // (For the status, and for the end of it to be said.)
            self.schedule_keep(&s);
            said
        };
        if let Some((level, text, fields)) = said {
            self.watch.events.emit(FAILED, level, &text, fields);
        }
    }

    /// The location the schedule names said to be in use
    /// ([`idn_storage::Storage::set_use`]), also while it is off.
    fn backups_use(&self, s: &Schedule) {
        self.storage.here.set_use(USE, Some(&s.location));
    }

    /// Makes a backup now into the backups' folder (with the schedule's passphrase), the
    /// oldest beyond `keep` removed: the file's name. It is sent to the location soon after
    /// ([`begin_every`]).
    pub(super) fn backup_now(&self) -> Result<String, SiteError> {
        let _one = self.backups.making.lock_ok();
        let s = self.schedule()?;
        // (Asked for by a person before any was given: said to them, no failed run.)
        if s.passphrase.is_empty() && !s.on {
            return Err(Code::Conflict.why(NO_PASSPHRASE));
        }
        let folder = self.backups_folder();
        let made = (|| -> io::Result<String> {
            // (Scheduled, and the passphrase stayed on the machine the site came from: a
            // failed run, said once and in the status.)
            if s.passphrase.is_empty() {
                return Err(Code::Conflict.io(NO_PASSPHRASE));
            }
            std::fs::create_dir_all(&folder)?;
            let b = make(&self.dir, &backup_skip(), &s.passphrase)?;
            let site = self.authority.site_id();
            let host = idn_open_protocol::discovery::hostname().to_lowercase();
            let now = stamp_now();
            let name = new_name(&folder, &site, &own_prefix(&host, &site), &now);
            let part = folder.join(format!("{name}.part"));
            idn_common::fsutil::write_private(&part, &b)?;
            std::fs::rename(&part, folder.join(&name))?;
            // The oldest beyond `keep` (this site's only, by name).
            prune(&folder, &site, s.keep as usize, &now);
            Ok(name)
        })()
        .map_err(SiteError::from);
        match &made {
            Ok(name) => self.log(&format!("backups: {name} made")),
            Err(e) => self.log(&format!("backups: failed: {e}")),
        }
        // The schedule as it is now (changed meanwhile, perhaps: turned off, another
        // folder): only what this backup says is written back.
        let said = {
            let _one = self.backups.schedule.lock_ok();
            // (Not readable now: nothing is noted, and a scheduled one is made again.)
            self.schedule().ok().and_then(|mut s| {
                let said = ended(
                    &mut s,
                    made.as_deref().map_err(|e| e.text.as_str()),
                    idn_common::epoch::secs(),
                );
                s.unsent |= made.is_ok() && !s.location.is_empty();
                self.schedule_keep(&s);
                said
            })
        };
        if let Some((level, text, fields)) = said {
            self.watch.events.emit(FAILED, level, &text, fields);
        }
        self.backups.send.store(true, Ordering::Relaxed);
        made
    }

    /// The folder the scheduled backups are made in.
    pub(super) fn backups_folder(&self) -> PathBuf {
        self.dir.join(DEFAULT_FOLDER)
    }

    /// Whether scheduled backups are on with no passphrase here: none can be made.
    pub(super) fn backups_without_passphrase(&self) -> bool {
        self.schedule()
            .is_ok_and(|s| s.on && s.passphrase.is_empty())
    }

    /// Scheduled backups that can't be made for want of a passphrase said now, once, not
    /// when the next is due ([`without_passphrase`]).
    fn backups_look_for_passphrase(&self) {
        if on_postgres(&self.dir) {
            return;
        }
        let said = {
            let _one = self.backups.schedule.lock_ok();
            let Ok(mut s) = self.schedule() else { return };
            let Some(said) = without_passphrase(&mut s, idn_common::epoch::secs()) else {
                return;
            };
            self.schedule_keep(&s);
            said
        };
        let (level, text, fields) = said;
        self.log(&format!("backups: failed: {NO_PASSPHRASE}"));
        self.watch.events.emit(FAILED, level, &text, fields);
    }

    /// Once a minute ([`begin`]): a backup when one is due.
    fn backup_tick(&self) {
        // (On Postgres the application backs up its database: none made here.)
        if on_postgres(&self.dir) {
            return;
        }
        self.backups_look_for_passphrase();
        if self
            .schedule()
            .is_ok_and(|s| is_due(&s, idn_common::epoch::secs()))
        {
            let _ = self.backup_now();
        }
    }

    /// The schedule for the status (never its passphrase) with the files here. `location`: how
    /// sending does is in its own health; `unsent`: some may not be there yet. While its file
    /// can't be read: as it was read last, `last_error` saying so.
    pub(super) fn backups_state(&self) -> serde_json::Value {
        let s = self.schedule().unwrap_or_else(|e| Schedule {
            last_error: e.text,
            ..self.backups.last.lock_ok().schedule.clone()
        });
        let folder = self.backups_folder();
        serde_json::json!({
            "on": s.on,
            "every_hours": s.every_hours,
            "keep": s.keep,
            "location": s.location,
            "folder": s.folder,
            "sent_at": (s.sent_at > 0).then_some(s.sent_at),
            "unsent": s.unsent,
            "made_in": folder.display().to_string(),
            "passphrase_set": !s.passphrase.is_empty(),
            "last_at": (s.last_at > 0).then_some(s.last_at),
            "last_file": s.last_file,
            "last_error": shown_error(&s),
            "files": files_in(&folder)
                .into_iter()
                .rev()
                .map(|(name, size, at)| serde_json::json!({"name": name, "size": size, "at": at}))
                .collect::<Vec<_>>(),
        })
    }
}
