//! A restore from the cloud backup (idn-site-manager.md §SM.8.2): `cloud_backup_restore
//! {do, job, machine?, mode?, as_of?, from?, keep_free?, location?, remote?, recovery?,
//! folder?, …}`
//! ([`Asked`]) brings one copy back ([`idn_cloud::restore`]). `from`: another machine's copy
//! (a lost one's, its folder's name or its fingerprint) instead of its own. `location`,
//! `remote` or `recovery` ([`Where`]): from there, for this restore alone, instead of from the site's
//! destination; with the cloud backup not set up, a machine has no folder and `from` is
//! needed.
//!
//! - **The site's backups** (job `site`) and the library served here: restored here, by the
//!   runner ([`idn_cloud::Runner::restore`]: one job at a time, the copy to the cloud held
//!   meanwhile). The backups go into the scheduled backups' folder; the files fetched are
//!   site backups like any other, applied only by a site restore (`POST
//!   /api/v1/restore`). What a replace puts aside goes into
//!   [`idn_cloud::restore::REPLACED_DIR`] there, which the copies and the backups' list
//!   leave out.
//! - **A program's folder of this machine** (its recordings or settings, which its Node
//!   handed over, [`here`]): restored here too, the machine not named, or named by its folder
//!   here or its fingerprint (the site's, or its Node's while that has no link).
//! - **A machine's copy** (its library, its programs' recordings or settings): passed on to
//!   that machine as a [`idn_cloud::LINK_CLOUD`] item `{"restore": {…}}` ([`relay_body`]),
//!   which does it itself; each answer it gives carries its `restore`, kept with its other
//!   answers. The item of a look or a start carries the plan, its sign-in with it, for that
//!   one alone (the machine doesn't keep it): a machine that holds nothing yet was sent
//!   none.
//! - Voice's recordings are not restored this way: Voice only keeps recordings its
//!   database knows, which comes back with a restore of the site. The backup of the site
//!   leaves the recordings themselves out: their files are put back by hand after it, from
//!   their copy.
//!
//! A restore that ended is said once ([`event_of`]): `cloud_backup_restored`, or
//! `cloud_backup_restore_failed` when it couldn't be done or some files couldn't; a look,
//! or one stopped, is not said.

use super::machines::Machine;
use super::*;
use crate::machine_ops::machine_refusal;
use idn_cloud::backup::LIBRARY_JOB;
use idn_cloud::folders::SITE_JOB;
use idn_cloud::runner::ANSWER_WAIT;
use idn_cloud::{Act, Asked, Source, Where};
use std::time::Instant;

/// Why Voice's recordings are not restored here.
const VOICE_REFUSED: &str = "Voice's recordings are put back by hand: restore the site first (its \
                             backup holds their list, not their sound), then copy the files of \
                             recordings-voice/MACHINE/current in the backup's folder into \
                             voice/rec of the Site Manager's folder while it is stopped";

/// How long a machine that is connected to the site, but whose link isn't up yet, is waited
/// for (the link comes up a few seconds after a join), and how often it is looked at.
const LINK_WAIT: Duration = Duration::from_secs(5);
const LINK_LOOK: Duration = Duration::from_millis(200);

/// How a machine is connected, as a restore sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reached {
    /// On the link: it can be asked.
    Linked,
    /// On its trust connection alone.
    Joined,
    /// Not at all, or no member of the site.
    Away,
}

/// What `look` says, asked every [`LINK_LOOK`] for as long as it is [`Reached::Joined`], at
/// most `wait`. (Blocks its thread: the commands run on threads of their own.)
fn reached_within(wait: Duration, look: impl Fn() -> Reached) -> Reached {
    let begun = Instant::now();
    loop {
        let now = look();
        if now != Reached::Joined || begun.elapsed() >= wait {
            return now;
        }
        std::thread::sleep(LINK_LOOK);
    }
}

/// Whether `a` is done here (the site's backups, the library served with the Site
/// Manager) rather than by a machine.
fn is_here(a: &Asked) -> Result<bool, SiteError> {
    if a.job == SITE_JOB || (a.job.is_empty() && a.machine.is_empty()) {
        return Ok(true);
    }
    if a.job == VOICE_JOB {
        return Err(VOICE_REFUSED.into());
    }
    if !a.job.is_empty() && Part::of(&a.job).is_none() {
        return Err(format!(
            "job: {} is no copy that can be restored (site, library, recordings-…, settings-…)",
            a.job
        )
        .into());
    }
    if a.machine.is_empty() {
        // (A library with no machine named: the one served with the Site Manager.)
        if a.job == LIBRARY_JOB {
            return Ok(true);
        }
        return Err(
            "machine: the machine whose copy it is (its folder's name or its fingerprint)".into(),
        );
    }
    Ok(false)
}

/// Whether `job` is a program's folder that a machine's Node knows of.
fn of_a_program(job: &str) -> bool {
    job != VOICE_JOB && matches!(Part::of(job), Some(Part::Recordings | Part::Settings))
}

/// The machine named `name` (its fingerprint or its folder's name) among the machines'
/// folders: (fingerprint, folder).
pub(super) fn machine_of(
    machines: &BTreeMap<String, String>,
    name: &str,
) -> Option<(String, String)> {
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
    let mut r = a.to_json();
    if a.act != Act::Stop
        && let Some(p) = plan
    {
        r["plan"] = p.to_json_whole();
    }
    json!({ "restore": r })
}

/// `body` sent to machine `fp`: its answer, or the sentence it refused with.
pub(super) fn relay(
    link: &dyn crate::machine_ops::LinkSide,
    fp: &str,
    body: &Value,
) -> Result<Value, SiteError> {
    match link.request(
        fp,
        idn_cloud::LINK_CLOUD,
        body.to_string().into_bytes(),
        MACHINE_WAIT,
    ) {
        Ok((st, b)) if st == idn_link::wire::ST_OK => {
            Ok(serde_json::from_slice(&b).unwrap_or(Value::Null))
        }
        Ok((_, b)) => Err(machine_refusal(&b)),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(Code::Timeout.why(
            "no answer in time: the machine may have just gone (it shows as offline within a \
             minute)",
        )),
        Err(e) => Err(e.into()),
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
pub(super) fn status_of<'a>(
    site: Value,
    machines: impl Iterator<Item = (String, &'a Value)>,
) -> Value {
    let m: serde_json::Map<String, Value> = machines
        .filter_map(|(folder, answer)| {
            let r = answer.get("restore").filter(|r| r.is_object())?;
            (!r["running"].is_null() || !r["last"].is_null()).then(|| (folder, r.clone()))
        })
        .collect();
    json!({ "site": site, "machines": m })
}

impl State {
    /// `cloud_backup_restore` (admins; this module's docs for its fields): a copy looked at
    /// or restored (or that stopped), here for the site's backups, else by the machine:
    /// `{"ok": true, "restore": {running, last}}`.
    pub(crate) fn cloud_backup_restore(&self, v: &Value) -> Result<Value, SiteError> {
        let mut a = Asked::parse(v)?;
        if !a.to.is_empty() {
            return Err(
                "to: a folder is named only on its machine (its Node's restore request)".into(),
            );
        }
        let s = self.cloud_settings();
        // (This machine named: as none named, but for the site's backups, whose copy it says.)
        let named = a.job != SITE_JOB && self.is_this_machine(&s, &a.machine);
        if named {
            a.machine.clear();
        }
        let program = match a.machine.is_empty() {
            true => self.program_job(&a.job),
            false => None,
        };
        if named && program.is_none() && a.act != Act::Stop && of_a_program(&a.job) {
            return Err(Code::NotFound.why(format!(
                "{}: no folder of that name is copied from this machine (no program here has \
                 said where it is, or it lies in or around the Site Manager's own folder): \
                 start the program it is of once, with this machine's Node, then restore \
                 (or name the folder in the Node's own restore request)",
                a.job
            )));
        }
        let here = program.is_some() || is_here(&a)?;
        let at = match a.act {
            Act::Stop => None,
            _ => Where::given(v, &self.storage.here)?,
        };
        if a.act != Act::Stop && at.is_none() && s.location.is_empty() {
            return Err(settings::no_location());
        }
        if let Some(f) = s.machines.get(&a.from) {
            a.from.clone_from(f);
        }
        if self.cloud.running.lock_ok().stopped {
            return Err(Code::NotRunning.why("the Site Manager is stopping"));
        }
        if here {
            self.restore_here(&s, &a, at, program)
        } else {
            self.restore_on_machine(&s, &a, at)
        }
    }

    /// Whether `name` is the machine this Site Manager runs on: its folder's name or the
    /// site's fingerprint, or its Node's fingerprint while that Node has no link (one that has
    /// is asked as any machine).
    pub(super) fn is_this_machine(&self, s: &Settings, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        if name == self.authority.ca_fingerprint() || name.eq_ignore_ascii_case(&self.own_folder(s))
        {
            return true;
        }
        let link = self.link_side.lock_ok().clone();
        crate::backups::this_machine(&self.dir).is_some_and(|fp| fp == name)
            && !link.is_some_and(|l| l.online(name))
    }

    /// `a` passed on to its machine.
    fn restore_on_machine(
        &self,
        s: &Settings,
        a: &Asked,
        at: Option<Where>,
    ) -> Result<Value, SiteError> {
        let (fp, folder) = match machine_of(&s.machines, &a.machine) {
            Some(m) => m,
            // (One without a folder yet: only from another's.)
            None if !a.from.is_empty() || a.act == Act::Stop => self.member_named(&a.machine)?,
            None => {
                return Err(Code::NotFound.why(format!(
                    "machine: {} is no machine of the cloud backup (its folder's name or its \
                         fingerprint); one that has no copy of its own is restored from another's \
                         (from)",
                    a.machine
                )));
            }
        };
        let link = self.link_to(&fp, &folder)?;
        // (A sign-in that can't be opened here: the machine may hold a plan still.)
        let plan = match (a.act, at) {
            (Act::Stop, _) => None,
            (_, Some(at)) => Some(at.plan(folder.clone())),
            _ => self
                .location_of(s)
                .ok()
                .flatten()
                .map(|l| s.plan(l, folder.clone())),
        };
        if let Some(p) = plan.as_ref().filter(|p| !p.location.is_for(&fp)) {
            // (One typed in is the machine's that is asked, as an unlisted one always is.)
            if self
                .storage
                .here
                .locations()
                .listed(&p.location.id)
                .is_some()
            {
                return Err(Code::Conflict.why(format!(
                    "location: {} is on another machine: {folder} can't read it",
                    p.location.name
                )));
            }
        }
        let answer =
            self.restore_asked(link.as_ref(), &fp, &folder, &relay_body(a, plan.as_ref()))?;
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

    /// The site's machine named `name` (its fingerprint, or the one machine of that name):
    /// (fingerprint, the folder's name it would be given).
    pub(super) fn member_named(&self, name: &str) -> Result<(String, String), SiteError> {
        let mut found: Vec<_> = self
            .authority
            .devices()
            .into_iter()
            .filter(|d| !d.revoked)
            .collect();
        if found.iter().any(|d| d.fingerprint == name) {
            found.retain(|d| d.fingerprint == name);
        } else {
            found.retain(|d| d.name.eq_ignore_ascii_case(name));
        }
        match &found[..] {
            [d] => Ok((
                d.fingerprint.clone(),
                idn_cloud::backup::machine_folder(&d.name, &d.fingerprint, 6),
            )),
            [] => Err(Code::NotFound.why(format!("machine: {name} is no machine of the site"))),
            _ => Err(format!("machine: more than one is named {name}: its fingerprint").into()),
        }
    }

    /// The link to machine `fp` (`folder`), a member of the site and connected. One that has
    /// just joined is waited for until its link is up ([`LINK_WAIT`]). (It was refused as
    /// not connected, while the status said it was online.)
    pub(super) fn link_to(
        &self,
        fp: &str,
        folder: &str,
    ) -> Result<Arc<dyn crate::machine_ops::LinkSide>, SiteError> {
        let link = self
            .link_side
            .lock_ok()
            .clone()
            .ok_or_else(|| Code::NoLink.why("the link isn't running"))?;
        // (No lock is held between two looks.)
        let look = || {
            let devices = self.authority.devices();
            match devices.iter().find(|d| d.fingerprint == fp && !d.revoked) {
                Some(_) if link.online(fp) => Reached::Linked,
                Some(d) if d.online => Reached::Joined,
                _ => Reached::Away,
            }
        };
        match reached_within(LINK_WAIT, look) {
            Reached::Linked => Ok(link),
            Reached::Joined => Err(Code::MachineOffline.why(format!(
                "{folder} has joined; its link isn't up yet: try again in a few seconds"
            ))),
            Reached::Away => Err(Code::MachineOffline.why(format!("{folder} isn't connected"))),
        }
    }

    /// `body`, of a restore, sent to machine `fp` (`folder`): its answer, taken in.
    pub(super) fn restore_asked(
        &self,
        link: &dyn crate::machine_ops::LinkSide,
        fp: &str,
        folder: &str,
        body: &Value,
    ) -> Result<Value, SiteError> {
        let answer = relay(link, fp, body)?;
        let news = {
            let mut c = self.cloud.running.lock_ok();
            let since = c.since;
            let m = c.machines.entry(fp.to_owned()).or_default();
            take_answer(m, answer.clone());
            let news = restore_news(&mut m.restore_seen, since, &m.answer);
            // (Followed soon while it runs.)
            if restore_running(&answer) {
                c.follow_restore();
            }
            news
        };
        if let Some(last) = news {
            self.restore_said(&last, folder, fp);
        }
        Ok(answer)
    }

    /// The event for `last` of machine `folder` (`fp`), if it says one.
    pub(super) fn restore_said(&self, last: &Value, folder: &str, fp: &str) {
        if let Some((name, level, text, fields)) = event_of(last, folder, fp) {
            self.watch.events.emit(name, level, &text, fields);
        }
    }

    /// `a` for the site's backups, the library served here, or the folder of a program of
    /// this machine (`program`, its copy).
    fn restore_here(
        &self,
        s: &Settings,
        a: &Asked,
        at: Option<Where>,
        program: Option<idn_cloud::Job>,
    ) -> Result<Value, SiteError> {
        let runner = &self.cloud.runner;
        let state = || Ok(json!({"ok": true, "restore": runner.restore_state()}));
        if a.act == Act::Stop {
            runner.stop_restore(ANSWER_WAIT);
            return state();
        }
        let of_library = a.job == LIBRARY_JOB;
        let library = match of_library {
            true => Some(self.served_library().ok_or(
                "no library is served with this Site Manager (a machine's library: name the \
                 machine)",
            )?),
            false => None,
        };
        if !of_library && program.is_none() && crate::backups::on_postgres(&self.dir) {
            return Err(Code::Conflict.why(
                "nothing to restore here: the site's state is in Postgres, backed up with the \
                 database",
            ));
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
            return Err("machine: a Site Manager's folder's name in the location".into());
        };
        let kept_plan = at.is_none();
        let plan = match at {
            Some(at) => at.plan(machine),
            None => s.plan(
                self.location_of(s)?.ok_or_else(settings::no_location)?,
                machine,
            ),
        };
        if self
            .storage
            .here
            .locations()
            .listed(&plan.location.id)
            .is_some()
        {
            self.reached_here(&plan.location)?;
        }
        let of = match (&library, &program) {
            (Some(_), _) => "the library served here".to_owned(),
            (None, Some(_)) => format!("{} on this machine", a.job),
            (None, None) => "the site's backups".to_owned(),
        };
        let job = match (&library, program) {
            (Some(l), _) => Folder::library(l.dir().to_owned()).job,
            (None, Some(job)) => job,
            (None, None) => Folder::site(self.backups_folder()).job,
        };
        let from = Source {
            plan,
            job,
            library,
            kept_plan,
        };
        runner.restore(a, from).map_err(busy)?;
        self.log(&format!(
            "cloud backup: a restore {} of {of} began{}",
            a.act.name(),
            a.act
                .mode()
                .map(|m| format!(" ({})", m.name()))
                .unwrap_or_default()
        ));
        state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_is_done_here_or_by_its_machine() {
        let here = |v: Value| is_here(&Asked::parse(&v).unwrap());
        assert_eq!(
            here(
                json!({"do": "start", "job": "library", "machine": "Stage PC (3fa9c1)",
                "mode": "replace", "as_of": "2030-01-02"})
            ),
            Ok(false)
        );
        // The site's backups are here.
        assert_eq!(here(json!({"do": "look", "job": "site"})), Ok(true));
        assert_eq!(here(json!({"do": "stop"})), Ok(true));
        assert_eq!(here(json!({"do": "stop", "machine": "ab"})), Ok(false));
        // Voice's recordings: by hand, after the site; a machine's job needs the machine.
        let e = here(json!({"do": "look", "job": "recordings-voice"})).unwrap_err();
        assert!(
            e.text.contains("by hand") && e.text.contains("voice/rec"),
            "{e}"
        );
        let e = here(json!({"do": "look", "job": "recordings-desk"})).unwrap_err();
        assert!(e.text.starts_with("machine:"), "{e}");
        // Whatever folder a program says it has; the machine's Node knows which.
        for job in ["recordings-extra", "settings-switcher"] {
            let v = json!({"do": "look", "job": job, "machine": "ab"});
            assert_eq!(here(v), Ok(false), "{job}");
        }
        // A library with no machine: the one served with the Site Manager.
        assert_eq!(here(json!({"do": "look", "job": "library"})), Ok(true));
        let e = here(json!({"do": "look", "job": "x", "machine": "ab"})).unwrap_err();
        assert!(e.text.contains("no copy that can be restored"), "{e}");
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
        let body = |v: Value| relay_body(&Asked::parse(&v).unwrap(), None);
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
        let location = json!({"name": "Church store", "remote": {"kind": "s3", "provider": "Minio",
            "endpoint": "http://s3.example.invalid:9000", "region": "us-east-1",
            "bucket": "copies", "path": "", "access_key": "AKIAEXAMPLEKEY7890",
            "secret_key": "s3-secret-example-0123456789"}});
        let s = Settings::from_json(&json!({"folder": "Church"}));
        let plan = s.plan(
            Location::from_call(&location, SITE_MANAGER).unwrap(),
            "Stage PC (3fa9c1)".into(),
        );
        // (A machine whose list doesn't have the location reads it all the same.)
        let d = idn_common::testing::TempDir::new("idn-sm-cloud-relay");
        let theirs = idn_storage::Storage::at(d.path());
        for v in [
            json!({"do": "look", "job": "library", "machine": "ab"}),
            json!({"do": "start", "job": "library", "machine": "ab", "mode": "merge"}),
        ] {
            let sent = relay_body(&Asked::parse(&v).unwrap(), Some(&plan));
            assert_eq!(
                Plan::from_json(&sent["restore"]["plan"], &theirs).as_ref(),
                Ok(&plan)
            );
        }
        let stop = Asked::parse(&json!({"do": "stop", "job": "library", "machine": "ab"})).unwrap();
        assert_eq!(
            relay_body(&stop, Some(&plan)),
            json!({"restore": {"do": "stop"}})
        );
    }

    /// A machine just joined is waited for until its link is up; one that isn't connected
    /// at all is answered at once.
    #[test]
    fn a_machine_just_joined_is_waited_for() {
        let looks = std::cell::Cell::new(0);
        let after = |n: u32, then: Reached| {
            looks.set(0);
            let looks = &looks;
            move || {
                looks.set(looks.get() + 1);
                if looks.get() > n {
                    then
                } else {
                    Reached::Joined
                }
            }
        };
        let long = Duration::from_secs(60);
        assert_eq!(reached_within(long, after(0, Reached::Away)), Reached::Away);
        assert_eq!(looks.get(), 1);
        assert_eq!(
            reached_within(long, after(2, Reached::Linked)),
            Reached::Linked
        );
        assert_eq!(looks.get(), 3);
        // Gone again meanwhile: waited for no longer.
        assert_eq!(reached_within(long, after(1, Reached::Away)), Reached::Away);
        // Its link never comes up.
        assert_eq!(
            reached_within(Duration::ZERO, after(9, Reached::Linked)),
            Reached::Joined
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
            "mode": "merge", "as_of": null, "started": 5, "bytes": 10, "file": "a.mp4",
            "now": {"item": "1111111111111111", "file": "a.mp4", "bytes": 10, "of": 20}},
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
            Err(Code::MachineRefused.why("a restore is running"))
        );
        let link = FakeLink {
            answer: Err(io::Error::new(io::ErrorKind::TimedOut, "late")),
            sent: Mutex::default(),
        };
        let e = relay(&link, "ab", &body).unwrap_err();
        assert_eq!(e.code, Code::Timeout);
        assert!(e.text.contains("in time"), "{e}");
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
}
