//! A restore onto a new machine (idn-site-manager.md §SM.8.2): what a destination holds,
//! read with a sign-in given by the call, and a new machine put in the place of a lost one.
//!
//! Where it is ([`Where`]): a storage location of this Site Manager's, a place typed in with
//! its sign-in, or a recovery file (`storage.recovery_export`'s) with its passphrase.
//!
//! - `restore/sources` lists the copies there ([`idn_cloud::sources`]); needs nothing set
//!   up here.
//! - `restore/preview` is `cloud_backup_restore`'s look.
//! - `restore/take_place`: this Site Manager, one no machine has joined yet, becomes the lost
//!   one: its newest `.idnsite` file is fetched, staged as a site restore is
//!   ([`crate::backups::stage`]), in place at the next start, and kept with the scheduled
//!   backups then.
//!   It is a job of its own ([`Taking`]): the call answers at once, `restore/sources` says
//!   how it goes.
//!   The site's settings name their storage locations by id, and the backup's own list of
//!   them is sealed with the lost machine's key: the locations this Site Manager has at
//!   the restart are kept in the place of those, as with any restore of a site
//!   ([`crate::backups::keep_locations`]). With a recovery
//!   file that is all of them, and nothing is typed in again; without one, the locations
//!   the backup names are entered again after the restart (`storage.location_change` with
//!   the sign-in; or beforehand, `storage.location_add` with the `id` they had).
//!   Its folder in the destination is kept by the site's fingerprint in the cloud backup's
//!   settings, both of which come back with the site: it goes on copying where the lost one
//!   did.
//! - `restore/adopt_machine`: a machine joined in the place of a lost one has a fingerprint
//!   of its own, so it would be given a folder of its own: it is given the lost one's.
//! - `restore/first`: the items of a library being restored that come first.
//!
//! The order a hosting program makes them in: the site (`take_place`, then a restart), the
//! programs' own settings folders, the media.
//!
//! A sign-in typed in and a passphrase are used for the call and kept nowhere; a recovery
//! file's locations are kept by `take_place`, with the backups' passphrase (sealed, for the
//! scheduled backups to go on), and by any other call only with `keep`.

use super::*;
use idn_cloud::folders::SITE_JOB;
use idn_cloud::runner::ANSWER_WAIT;
use idn_cloud::verify::Only;
use idn_cloud::{Asked, Where};

/// The folder in the scheduled backups' one that a lost site's backup is fetched into: emptied
/// once it is staged. One that couldn't be staged (a wrong passphrase) isn't fetched again.
const TAKING_DIR: &str = "taking-over";

/// Text field `k` of `v`, trimmed.
fn text(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").trim().to_owned()
}

/// The site taken over here ([`State::restore_take_place`]): one at a time.
#[derive(Default)]
pub(super) struct Taking {
    now: Mutex<TakingNow>,
    ended: std::sync::Condvar,
}

#[derive(Default)]
struct TakingNow {
    /// Whose place, since when.
    running: Option<(String, u64)>,
    /// Told to stop.
    stop: bool,
    /// How the last went (`null`: none since the program started).
    last: Value,
}

impl Taking {
    /// `{"running": null | {"from", "started"}, "last": null | {"from", "started", "ended",
    /// "stopped", "error", "code" (the error's, or null), and when it was staged "restart":
    /// true, "created", "file", "folder_known", "stop_first"}}`.
    fn state(&self) -> Value {
        let n = self.now.lock_ok();
        let running = n.running.as_ref();
        json!({"running": running.map(|(from, at)| json!({"from": from, "started": at})),
            "last": n.last})
    }

    /// The place of `from` taken from now on; `false`: that is under way already. An
    /// error: another's is.
    fn begin(&self, from: &str) -> Result<bool, SiteError> {
        let mut n = self.now.lock_ok();
        match &n.running {
            Some((f, _)) if f == from => return Ok(false),
            Some((f, _)) => {
                return Err(Code::Busy.why(format!("the place of {f} is being taken: under way")));
            }
            None => {}
        }
        n.running = Some((from.to_owned(), idn_common::epoch::secs()));
        n.stop = false;
        Ok(true)
    }

    fn stop(&self) {
        self.now.lock_ok().stop = true;
    }

    fn stopped(&self) -> bool {
        self.now.lock_ok().stop
    }

    /// It ended with `done`: what is said of it, or why it couldn't be done.
    fn end(&self, done: Result<Value, SiteError>) {
        let mut n = self.now.lock_ok();
        let Some((from, started)) = n.running.take() else {
            return;
        };
        // (A stop isn't an error.)
        let stopped = n.stop && done.is_err();
        let (mut last, error, code) = match done {
            Ok(v) => (v, String::new(), None),
            Err(_) if stopped => (json!({}), String::new(), None),
            Err(e) => (json!({}), e.text, Some(e.code)),
        };
        last["from"] = json!(from);
        last["started"] = json!(started);
        last["ended"] = json!(idn_common::epoch::secs());
        last["stopped"] = json!(stopped);
        last["error"] = json!(error);
        last["code"] = json!(code);
        n.last = last;
        drop(n);
        self.ended.notify_all();
    }

    /// Its end waited for, `most` at most.
    fn wait(&self, most: Duration) {
        let n = self.now.lock_ok();
        drop(
            self.ended
                .wait_timeout_while(n, most, |n| n.running.is_some()),
        );
    }
}

/// What a site is taken over with: the call's fields, checked. (No debug line: it holds a
/// passphrase and sign-ins.)
struct TakePlace {
    at: Where,
    from: String,
    as_of: Option<String>,
    /// The site backups'.
    passphrase: String,
    keep_api_keys: bool,
    keep_login_tokens: bool,
}

/// The locations `given` (a recovery file's) put into the list `here`, each under its own
/// id; what undoes that: those added gone again, those replaced as they were.
fn keep_given<'a>(
    here: &'a idn_storage::Locations,
    given: &'a [Location],
) -> Result<impl FnOnce() + use<'a>, SiteError> {
    let before = here.list();
    let undo = move |given: &[Location]| {
        for l in given {
            let _ = match before.iter().find(|b| b.id == l.id) {
                None => here.remove(&l.id, &[]),
                Some(b) => match &b.location {
                    Ok(old) => here.put(old.clone()),
                    // (It couldn't be opened: the one given is better.)
                    Err(_) => Ok(()),
                },
            };
        }
    };
    for (n, l) in given.iter().enumerate() {
        if let Err(e) = here.put(l.clone()) {
            undo(&given[..n]);
            return Err(crate::storage::place_error(&e, &format!("{}: ", l.name)));
        }
    }
    Ok(move || undo(given))
}

/// Whether machine `fp` may be the one the folder's name `folder` was made of
/// ([`idn_cloud::backup::machine_folder`]: the start of its fingerprint is in it).
fn made_of(folder: &str, fp: &str) -> bool {
    folder
        .rsplit_once(" (")
        .and_then(|(_, f)| f.strip_suffix(')'))
        .filter(|f| f.len() >= 6 && f.bytes().all(|b| b.is_ascii_hexdigit()))
        .is_some_and(|f| fp.to_ascii_lowercase().starts_with(&f.to_ascii_lowercase()))
}

/// Folder `folder` given to machine `fp` in the settings `s`, whoever had it: the folder it
/// had before.
fn give(s: &mut Settings, folder: &str, fp: &str) -> Option<String> {
    let was = s.machines.get(fp).cloned();
    s.machines.retain(|_, f| !f.eq_ignore_ascii_case(folder));
    s.machines.insert(fp.to_owned(), folder.to_owned());
    was
}

impl State {
    /// `{"ok": true, "sources": `[`Runner::sources_state`]`, "take_place": `[`Taking::state`]`,
    /// "unused": null | the staged site that a start set aside instead of putting it in
    /// place (`idn_open_protocol::backup::staged_unused`)}`.
    pub(crate) fn restore_sources_state(&self) -> Value {
        json!({"ok": true, "sources": self.cloud.runner.sources_state(),
            "take_place": self.cloud.taking.state(),
            "unused": idn_open_protocol::backup::staged_unused(&self.dir)})
    }

    /// `restore/sources {location | remote | recovery…, folder?, job?, machine?}` (admins):
    /// the copies there ([`Where::parse`]) listed ([`Runner::sources`]). `{"do": "stop"}`: the
    /// list, or the taking of a lost site's place, ended. With no place given: only how the
    /// last went.
    pub(crate) fn restore_sources(&self, v: &Value) -> Result<Value, SiteError> {
        match text(v, "do").as_str() {
            "stop" => {
                self.cloud.taking.stop();
                self.cloud.runner.stop_sources(ANSWER_WAIT);
            }
            "" => {
                if let Some(at) = Where::given(v, &self.storage.here)? {
                    let only = Only {
                        job: text(v, "job"),
                        machine: text(v, "machine"),
                    };
                    self.cloud.runner.sources(at, only)?;
                }
            }
            _ => return Err("do: stop, or nothing".into()),
        }
        Ok(self.restore_sources_state())
    }

    /// `restore/preview {job, machine?, from?, as_of?, keep_free?, location? |
    /// remote? | recovery?, folder?}` (admins): [`State::cloud_backup_restore`]'s look.
    pub(crate) fn restore_preview(&self, v: &Value) -> Result<Value, SiteError> {
        if !v.is_object() {
            return Err("job: the copy to look at (site, library, recordings-…)".into());
        }
        let mut look = v.clone();
        look["do"] = json!("look");
        self.cloud_backup_restore(&look)
    }

    /// `restore/first {items, machine?}` (admins): those items of the library being restored
    /// (on `machine`; none: the one served here) before the others, in that order.
    pub(crate) fn restore_first(&self, v: &Value) -> Result<Value, SiteError> {
        let items = idn_cloud::asked::items(v)?;
        let machine = text(v, "machine");
        let s = self.cloud_settings();
        if machine.is_empty() || self.is_this_machine(&s, &machine) {
            self.cloud.runner.restore_first(&items)?;
            return Ok(json!({"ok": true, "restore": self.cloud.runner.restore_state()}));
        }
        let (fp, folder) = match restore::machine_of(&s.machines, &machine) {
            Some(m) => m,
            None => self.member_named(&machine)?,
        };
        let link = self.link_to(&fp, &folder)?;
        let body = json!({"restore_first": {"items": items}});
        let answer = self.restore_asked(link.as_ref(), &fp, &folder, &body)?;
        Ok(json!({"ok": true, "restore": answer["restore"]}))
    }

    /// `restore/take_place {location | remote | recovery…, folder?, from, as_of?,
    /// passphrase?, backup_passphrase?, keep_api_keys?, keep_login_tokens?}` (admins): the
    /// newest backup (as of a day) in the copy of the Site Manager whose folder there is
    /// `from`, fetched and staged, on a thread of its own: `{"ok": true, "take_place":
    /// `[`Taking::state`]`}` once that is done, or after [`ANSWER_WAIT`] while it goes on
    /// ([`State::restore_sources_state`] tells the rest). The same call made again
    /// meanwhile starts nothing and is answered the same; one for another `from` is refused.
    /// What is wrong with the call is its error, what goes wrong after in the state.
    /// `passphrase`: the site's backups', with a recovery file the file's, which is taken for
    /// theirs too unless `backup_passphrase` gives another. `folder_known`: the site's
    /// settings hold that folder for its Site Manager, which goes on copying into it; if
    /// not, `restore/adopt_machine` gives it after the restart.
    pub(crate) fn restore_take_place(&self, v: &Value) -> Result<Value, SiteError> {
        crate::backups::only_on_redb(&self.dir, "restore")?;
        self.may_take_place()?;
        let at = Where::parse(v, &self.storage.here)?;
        // (Its fields checked as any restore's.)
        let asked = Asked::parse(&json!({"do": "look", "job": SITE_JOB, "from": v["from"],
            "as_of": v["as_of"]}))?;
        if asked.from.is_empty() {
            return Err("from: the lost Site Manager's folder in the destination".into());
        }
        // (A recovery file is sealed with the same passphrase as the site's backups;
        // `backup_passphrase` where they differ.)
        let passphrase = match (&at.recovery, v["backup_passphrase"].as_str()) {
            (Some(_), Some(p)) if !p.is_empty() => p,
            (Some(r), _) => r.passphrase.as_str(),
            (None, _) => v["passphrase"].as_str().unwrap_or(""),
        }
        .to_owned();
        if passphrase.is_empty() {
            return Err("passphrase: the one the site's backups are made with".into());
        }
        let take = TakePlace {
            at,
            from: asked.from,
            as_of: asked.as_of,
            passphrase,
            keep_api_keys: v["keep_api_keys"] == true,
            keep_login_tokens: v["keep_login_tokens"] == true,
        };
        let state = self
            .cloud
            .here
            .state()
            .ok_or_else(|| Code::NotRunning.why("the Site Manager is stopping"))?;
        if self.cloud.taking.begin(&take.from)? {
            let begun = std::thread::Builder::new()
                .name("idn-take-place".into())
                .spawn(move || {
                    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        state.take_place(take)
                    }))
                    .unwrap_or_else(|_| Err(Code::Internal.why("it ended on an internal error")));
                    if let Err(e) = &done
                        && !state.cloud.taking.stopped()
                    {
                        state.log(&format!("cloud restore: the site not staged: {e}"));
                    }
                    state.cloud.taking.end(done);
                });
            if let Err(e) = begun {
                let e = Code::Internal.why(format!("it couldn't start: {e}"));
                self.cloud.taking.end(Err(e.clone()));
                return Err(e);
            }
        }
        self.cloud.taking.wait(ANSWER_WAIT);
        Ok(json!({"ok": true, "take_place": self.cloud.taking.state()}))
    }

    /// An error once machines have joined the site here.
    fn may_take_place(&self) -> Result<(), SiteError> {
        if crate::backups::machines_joined(&self.authority, &self.dir) {
            return Err(Code::Conflict.why(crate::backups::MACHINES_JOINED));
        }
        Ok(())
    }

    /// The work of [`State::restore_take_place`]: `{"restart": true, "created", "file",
    /// "folder_known", "stop_first": what else to stop before the restart, or null}`. When it
    /// can't be done the storage locations are as they were.
    fn take_place(&self, t: TakePlace) -> Result<Value, SiteError> {
        let recovery = t.at.recovery.clone();
        // (Into a folder of its own: one that isn't staged in the end, another site's still,
        // stayed among this site's backups, was in their copies and never removed.)
        let into = self.backups_folder().join(TAKING_DIR);
        let file = self
            .cloud
            .runner
            .site_backup(t.at, &t.from, t.as_of, &into)?;
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let said = |e: io::Error| idn_common::code::code_of(&e).why(format!("{name}: {e}"));
        let data = std::fs::read(&file).map_err(said)?;
        let (_, files) = idn_open_protocol::backup::open(&data, &t.passphrase).map_err(said)?;
        // (Its own folder is kept under the site's fingerprint: any that is this one.)
        let folder_known = files
            .iter()
            .find(|(p, _)| p == settings::CLOUD_FILE)
            .and_then(|(_, b)| serde_json::from_slice::<Value>(b).ok())
            .is_some_and(|v| {
                Settings::from_json(&v)
                    .machines
                    .values()
                    .any(|f| *f == t.from)
            });
        drop(files);
        // (The fetch may have taken long.)
        self.may_take_place()?;
        if self.cloud.taking.stopped() || self.authority.closing() {
            return Err("stopped".into());
        }
        let given = recovery.as_ref().map_or(&[][..], |r| &r.locations[..]);
        let undo = keep_given(self.storage.here.locations(), given)?;
        let staged = crate::backups::stage(
            &self.dir,
            &data,
            &t.passphrase,
            t.keep_api_keys,
            t.keep_login_tokens,
        );
        let m = match staged {
            Ok(m) => m,
            Err(e) => {
                undo();
                return Err(said(e));
            }
        };
        // (In no backup, and left alone by the restore: the scheduled backups go on with it.
        // Without it they say so, and it is given again.)
        if recovery.is_some()
            && let Err(e) = crate::backups::store_passphrase(&self.dir, &t.passphrase)
        {
            self.log(&format!(
                "cloud restore: the backups' passphrase couldn't be kept: {e}"
            ));
        }
        // (The site's own from now on: beside those it makes.)
        let kept = self.backups_folder().join(&name);
        if !kept.exists() {
            let _ = std::fs::rename(&file, &kept);
        }
        let _ = std::fs::remove_dir_all(&into);
        self.log(&format!(
            "cloud restore: a backup of {} from {} staged; restart the Site Manager to take its \
             place{}",
            m.created,
            t.from,
            m.but_first()
        ));
        Ok(json!({"restart": true, "created": m.created, "file": name,
            "folder_known": folder_known, "stop_first": m.stop_first}))
    }

    /// `restore/adopt_machine {old_folder, machine?}` (admins): the lost machine's folder in
    /// the destination given to `machine` (its fingerprint, its folder or its name; "": this
    /// Site Manager), which copies there from now on: `{"ok", "machine": its fingerprint,
    /// "folder", "was": the folder it had, or null}`. Refused while the lost one is connected.
    pub(crate) fn restore_adopt_machine(&self, v: &Value) -> Result<Value, SiteError> {
        let folder = text(v, "old_folder");
        if !idn_cloud::backup::folder_name_ok(&folder) {
            return Err("old_folder: the lost machine's folder in the destination".into());
        }
        let machine = text(v, "machine");
        if machine.eq_ignore_ascii_case(&folder) {
            return Err("machine: the new machine, not the lost one's folder".into());
        }
        let own = self.authority.ca_fingerprint();
        let (fp, was) = {
            let _one = self.cloud.edit.lock_ok();
            let mut s = self.cloud_settings();
            let fp = if machine.is_empty() || machine == own {
                own.clone()
            } else {
                match restore::machine_of(&s.machines, &machine) {
                    Some((fp, _)) => fp,
                    None => self.member_named(&machine)?.0,
                }
            };
            let devices = self.authority.devices();
            if fp != own && !devices.iter().any(|d| d.fingerprint == fp && !d.revoked) {
                return Err(
                    Code::NotFound.why(format!("machine: {machine} is no machine of the site"))
                );
            }
            // The lost one: whoever holds the folder, or whose fingerprint its name has.
            let holders: Vec<&String> = s
                .machines
                .iter()
                .filter(|(_, f)| f.eq_ignore_ascii_case(&folder))
                .map(|(k, _)| k)
                .collect();
            if holders.iter().any(|k| **k == own) && fp != own {
                return Err(Code::Conflict.why("old_folder: this Site Manager copies into it"));
            }
            let link = self.link_side.lock_ok().clone();
            let online = |k: &str| {
                link.as_ref().is_some_and(|l| l.online(k))
                    || devices.iter().any(|d| d.fingerprint == k && d.online)
            };
            let there = devices
                .iter()
                .map(|d| &d.fingerprint)
                .filter(|k| made_of(&folder, k))
                .chain(holders)
                .any(|k| *k != fp && online(k));
            if there {
                return Err(Code::Conflict.why(format!(
                    "{folder}: that machine is connected: it still copies there (take it out \
                         of the site first, or leave each its own folder)"
                )));
            }
            let was = give(&mut s, &folder, &fp);
            settings::store(&self.dir, &s)?;
            (fp, was)
        };
        // (Followed at once, here and by the machine at the next look: as a change of the
        // settings.)
        for m in self.cloud.running.lock_ok().machines.values_mut() {
            m.sent.clear();
        }
        self.cloud.runner.follow();
        self.log(&format!(
            "cloud backup: the folder {folder} given to machine {fp}{}",
            was.as_ref()
                .map(|f| format!(" (it had {f})"))
                .unwrap_or_default()
        ));
        Ok(json!({"ok": true, "machine": fp, "folder": folder, "was": was}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_machines_folder_goes_to_the_new_one() {
        let mut s = Settings::default();
        let (old, _) = settings::folder_for(&mut s, "3fa9c1aa", "Stage PC");
        let (new, _) = settings::folder_for(&mut s, "bb22cc33", "Stage PC");
        assert_eq!(give(&mut s, &old, "bb22cc33"), Some(new));
        assert_eq!(s.machines.len(), 1);
        assert_eq!(
            settings::folder_for(&mut s, "bb22cc33", "Stage PC"),
            (old, false)
        );
    }

    /// A recovery file's locations are taken back when the site couldn't be staged: those
    /// added gone, one replaced as it was, the others left alone.
    #[test]
    fn locations_of_a_recovery_file_are_undone() {
        let d = idn_common::testing::TempDir::new("idn-sm-keep-given");
        let here = idn_storage::Locations::load(d.path());
        let location = |id: &str, path: &str| {
            Location::from_call(
                &json!({"id": id, "name": id, "remote": {"kind": "folder", "path": path}}),
                SITE_MANAGER,
            )
            .unwrap()
        };
        for id in ["loc-a", "loc-b"] {
            here.add(location(id, "/srv/ours")).unwrap();
        }
        let before = here.list();
        let given = [
            location("loc-b", "/srv/given"),
            location("loc-c", "/srv/given"),
        ];
        let undo = keep_given(&here, &given).unwrap();
        assert_eq!(here.get("loc-b").unwrap(), given[0]);
        assert_eq!(here.list().len(), 3);
        undo();
        assert_eq!(here.list(), before);
        // One of them can't be kept: none is.
        let mut bad = location("loc-d", "/srv/given");
        bad.name.clear();
        assert!(keep_given(&here, &[given[1].clone(), bad]).is_err());
        assert_eq!(here.list(), before);
    }

    /// One at a time: the same asked again joins it, another is refused; a stop is no error.
    #[test]
    fn a_site_is_taken_over_once_at_a_time() {
        let t = Taking::default();
        assert_eq!(t.state(), json!({"running": null, "last": null}));
        assert_eq!(t.begin("Old (aa11bb)"), Ok(true));
        assert_eq!(t.begin("Old (aa11bb)"), Ok(false));
        let e = t.begin("Other (cc22dd)").unwrap_err();
        assert_eq!(e.code, Code::Busy);
        assert!(e.text.contains("under way"), "{e}");
        assert_eq!(t.state()["running"]["from"], "Old (aa11bb)");
        t.wait(Duration::from_millis(1));
        t.end(Err("no site backup".into()));
        t.wait(Duration::from_secs(60));
        let last = t.state()["last"].clone();
        assert_eq!(
            (&last["error"], &last["stopped"], &last["restart"]),
            (&json!("no site backup"), &json!(false), &Value::Null)
        );
        assert_eq!(last["code"], "bad_request");
        t.begin("Other (cc22dd)").unwrap();
        t.stop();
        t.end(Err("stopped".into()));
        assert_eq!(t.state()["last"]["stopped"], true);
        assert_eq!(t.state()["last"]["error"], "");
        // (Asked to stop too late: it is staged, and said so.)
        t.begin("Old (aa11bb)").unwrap();
        assert!(!t.stopped());
        t.stop();
        t.end(Ok(json!({"restart": true})));
        assert_eq!(t.state()["last"]["restart"], true);
        assert_eq!(t.state()["last"]["stopped"], false);
    }

    #[test]
    fn a_folder_says_whose_it_was() {
        assert!(made_of("Stage PC (3fa9c1)", "3fa9c1aa"));
        assert!(!made_of("Stage PC (3fa9c1)", "bb22cc33"));
        assert!(!made_of("Hall (left)", "3fa9c1aa"));
        assert!(!made_of("Hall", "3fa9c1aa"));
    }
}
