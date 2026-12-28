//! This machine's part of the site's backup to the cloud (idn-site-manager.md §SM.8.2),
//! [`CloudCopy`]: the plan its Site Manager sends ([`idn_cloud::LINK_CLOUD`]: with this
//! machine's folder at the storage location it names, and a "now" with it), kept in the
//! Node's state folder ([`PLAN_FILE`]; the location itself, with its sign-in, is among this
//! machine's storage locations, `crate::storage`: one that comes later than the plan, or
//! changes, is followed at once), and what this machine has to copy: the media library, and
//! the folders its programs told the
//! Node of ([`folders`]: a desk's and a switcher's recordings, the daily copies of the
//! programs' settings). The copy itself, its looks and the restores are the runner's
//! ([`idn_cloud::Runner`]), one per Node.
//!
//! The plan is the site's, and so is its location: it is deleted, and the copy and a restore
//! stopped, when the machine leaves its site or its site revokes it
//! ([`CloudCopy::forget_plan`]; a revocation is looked for at each of the runner's looks
//! too), and when another site becomes the active one ([`CloudCopy::site_changed`]). What a
//! restore still owes is not: it is kept for that site ([`idn_cloud::restore::owed_file`]), whose
//! plan may come again.
//!
//! The Site Manager may also ask for a restore from the copy: a look at what it would do,
//! or the restore itself. The plan that comes with one, its location whole in it, is used for
//! that one and not kept: a machine that holds nothing yet, sent no plan to keep, can
//! restore all the same.
//!
//! A program on this machine can ask for one too, with no site joined
//! ([`CloudCopy::here_asked`]): what a destination it names holds, what a restore from
//! there would bring, and the restore, also of a program's folder that no program has told
//! of here yet.
//!
//! The machine that runs its site's Site Manager is sent no plan: its programs' folders are
//! handed to that Site Manager, whose own copy they are part of ([`CloudCopy::hand_over`]).

use crate::asker::Asker;
use crate::refused::{Code, Refusal};
use idn_cloud::backup::LIBRARY_JOB;
use idn_cloud::runner::ANSWER_WAIT;
use idn_cloud::verify::Only;
use idn_cloud::{
    Act, Asked, Folder, Part, Parts, Plan, Program, Runner, Source, Storage, Timing, Wanted, Where,
};
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use idn_open_protocol::node::folders::OwnFolder;
use idn_storage::Allowed;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

mod folders;

/// The plan's file in the Node's state folder.
pub const PLAN_FILE: &str = "cloud-backup.json";
/// In the plan's file: the id of the site it came from. (Not `site`: that is one of the
/// plan's parts, kept beside it.)
const OF_SITE: &str = "of_site";
/// The copy among the users of a storage location.
const USE: &str = "cloud copy";
/// Said of the recordings when no program told the Node of any.
const NONE_TOLD: &str = "nothing to copy: no program on this machine has said where its \
                         recordings are (a desk or a switcher says so once it has run with \
                         this Node)";

/// Said to a program of another account than the Node's of what it may not name or start.
pub(crate) const OWN_ACCOUNT: &str = "is only for the account the IDN Node runs as, root or \
                                      an elevated administrator (the Node would \
                                      use its own rights for it)";

/// Whether the site revoked this Node.
type Revoked = Box<dyn Fn() -> bool + Send + Sync>;

/// This machine as the runner sees it.
struct Here {
    state: PathBuf,
    storage: Arc<Storage>,
    /// The Node runs as the system's service: its media folder is the service's.
    service: AtomicBool,
    revoked: Mutex<Option<Revoked>>,
    /// The active site's id as last told here (`Some(None)`: in no site); `None`: not told
    /// yet. Held while a plan is looked at or kept.
    active: Mutex<Option<Option<String>>>,
    told: folders::Told,
    /// The last plan that couldn't be read, as said (its file's time and why): said once.
    said: Mutex<String>,
}

/// The plan as kept.
enum Kept {
    None,
    Plan(Box<Plan>, Parts),
    /// There is one, but it can't be read here, and why.
    Broken(String),
}

impl Here {
    fn plan_file(&self) -> PathBuf {
        self.state.join(PLAN_FILE)
    }

    /// The plan kept, its location said to be used by the copy. One of another site than the
    /// active one, which couldn't be read as the site changed, is deleted.
    fn kept(&self) -> Kept {
        let read = || -> Result<Option<(Plan, Parts)>, String> {
            let active = self.active.lock_ok();
            let Some(v) = idn_common::fsutil::load_json::<Value>(&self.plan_file())
                .map_err(|e| e.to_string())?
            else {
                self.storage.set_use(USE, None);
                return Ok(None);
            };
            if active
                .as_ref()
                .is_some_and(|site| v[OF_SITE].as_str() != site.as_deref())
            {
                self.forget();
                self.storage.set_use(USE, None);
                return Ok(None);
            }
            drop(active);
            self.storage.set_use(USE, v["plan"]["location"].as_str());
            let mut plan = Plan::from_json(&v["plan"], &self.storage)?;
            plan.site = v[OF_SITE].as_str().unwrap_or("").to_owned();
            Ok(Some((plan, Parts::kept(&v))))
        };
        match read() {
            Ok(None) => Kept::None,
            Ok(Some((plan, parts))) => Kept::Plan(Box::new(plan), parts),
            Err(why) => {
                // (Looked at every minute: said once for each file.)
                let at = std::fs::metadata(self.plan_file())
                    .and_then(|m| m.modified())
                    .ok();
                let of = format!("{at:?} {why}");
                let mut said = self.said.lock_ok();
                if *said != of {
                    self.log(&format!("cloud backup: the plan kept here: {why}"));
                    *said = of;
                }
                Kept::Broken(why)
            }
        }
    }

    /// The plan's file deleted: whether there was one.
    fn delete_plan(&self) -> std::io::Result<bool> {
        match std::fs::remove_file(self.plan_file()) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The active site's id; "" in none, or not told yet (a restore's list of what it owes is
    /// then the next site's).
    fn site(&self) -> String {
        let active = self.active.lock_ok().clone();
        active.flatten().unwrap_or_default()
    }

    /// The site's plan deleted for good. A failure is logged; the next look tries again.
    fn forget(&self) {
        match self.delete_plan() {
            Ok(true) => self.log("cloud backup: the site's plan deleted (out of the site)"),
            Ok(false) => {}
            Err(e) => self.log(&format!("cloud backup: {PLAN_FILE}: {e}")),
        }
    }

    fn library_dir(&self) -> PathBuf {
        crate::media::media_dir(&self.state, self.service.load(Ordering::Relaxed))
    }

    /// The library, and the folders the programs told: all this machine may copy.
    fn all(&self) -> Vec<Folder> {
        let mut all = vec![Folder::library(self.library_dir())];
        all.extend(self.told.folders());
        all
    }

    /// What this machine holds that the site's plan copies, plan or not: files in its media
    /// library, folders of its programs. The Site Manager sends the plan only to a machine that
    /// holds one of them.
    fn has(&self) -> Value {
        let told = self.told.folders();
        let any = |part: Part| told.iter().any(|f| f.part == part && f.is_there());
        json!({
            "library": library_has_files(&self.library_dir()),
            "recordings": any(Part::Recordings),
            "settings": any(Part::Settings),
        })
    }
}

impl Program for Here {
    fn wanted(&self) -> Wanted {
        let revoked = self.revoked.lock_ok().as_ref().is_some_and(|r| r());
        if revoked && self.plan_file().exists() {
            self.log("cloud backup: the site revoked this machine: its copy stops");
            self.forget();
            return Wanted::Off;
        }
        match self.kept() {
            Kept::None => Wanted::Off,
            Kept::Plan(plan, parts) => Wanted::On { plan, parts },
            Kept::Broken(why) => Wanted::Broken(why),
        }
    }

    fn folders(&self) -> Vec<Folder> {
        let mut all = self.all();
        if !all.iter().any(|f| f.part == Part::Recordings) {
            all.push(Folder::none(Part::Recordings, NONE_TOLD));
        }
        all
    }
}

/// A Node's part of the site's backup to the cloud (this module's docs).
pub struct CloudCopy {
    here: Arc<Here>,
    runner: Runner,
    /// Why the folders couldn't be handed over, as last said ("" they were).
    not_handed: Mutex<String>,
}

impl CloudCopy {
    /// For the Node whose state folder is `state`; nothing runs until [`CloudCopy::begin`]
    /// or something the Site Manager sends.
    pub fn new(state: &Path) -> Arc<CloudCopy> {
        CloudCopy::with_timing(state, Timing::default())
    }

    /// [`CloudCopy::new`] with other times than [`Timing`]'s own.
    pub fn with_timing(state: &Path, timing: Timing) -> Arc<CloudCopy> {
        let here = Arc::new(Here {
            state: state.to_owned(),
            service: AtomicBool::new(false),
            revoked: Mutex::default(),
            active: Mutex::default(),
            storage: Storage::at(state),
            told: folders::Told::load(state),
            said: Mutex::default(),
        });
        // (Its location in use from the start, before the first look.)
        here.kept();
        Arc::new(CloudCopy {
            runner: Runner::with_timing(state, here.clone(), timing),
            here,
            not_handed: Mutex::default(),
        })
    }

    /// What says whether the site revoked this Node: looked at with the plan.
    pub(crate) fn set_revoked(&self, revoked: impl Fn() -> bool + Send + Sync + 'static) {
        *self.here.revoked.lock_ok() = Some(Box::new(revoked));
    }

    /// The Node starts, as the system's service or not (known before the first look for the
    /// media folder: the other one, empty, would be taken for the library): the copy
    /// follows the kept plan from now on.
    pub fn begin(&self, service: bool) {
        self.here.service.store(service, Ordering::Relaxed);
        self.runner.begin();
    }

    /// The Node runs as the system's service, or not: the copy follows its media folder.
    pub fn set_service(&self, on: bool) {
        self.here.service.store(on, Ordering::Relaxed);
        self.runner.poke();
    }

    /// The Node stops: the copy and a restore told to stop (waited for a few seconds at
    /// most), and nothing started again.
    pub fn stop(&self) {
        self.runner.stop();
    }

    /// The site's plan deleted (the machine left the site, or the site revoked it): the copy
    /// and a restore stopped, and what the last restore did forgotten: it is no other site's
    /// to see.
    pub fn forget_plan(&self) {
        self.runner.stop_restore(Timing::default().stop);
        self.runner.forget_restore();
        self.here.forget();
        self.runner.follow();
    }

    /// The active site changed (another, or none; its id `site`, the CA's fingerprint): a
    /// plan kept for another site is deleted ([`CloudCopy::forget_plan`]). The same site
    /// again (a new certificate) keeps it. One that can't be read now goes once it can, when
    /// it is another site's.
    pub fn site_changed(&self, site: Option<&str>) {
        *self.here.active.lock_ok() = Some(site.map(str::to_owned));
        // (One that can't be read now goes all the same when no site is left.)
        let v = match idn_common::fsutil::load_json::<Value>(&self.here.plan_file()) {
            Ok(Some(v)) => v,
            Err(_) if site.is_none() => Value::Null,
            _ => return,
        };
        if site.is_none() || v[OF_SITE].as_str() != site {
            self.forget_plan();
        }
    }

    /// The folders a program here has ([`idn_open_protocol::node::folders`]), kept and
    /// copied from now on as the plan says. An error says why they aren't taken: a program of
    /// another account than the Node's (`asker`) has only that account's own; and one that the
    /// site's plan copies into itself ([`idn_cloud::nested`]) is refused.
    pub fn told(&self, folders: Vec<OwnFolder>, asker: &Asker) -> Result<(), Refusal> {
        if let Kept::Plan(plan, parts) = self.here.kept() {
            let copied = |f: &&OwnFolder| Part::of(&f.name).is_some_and(|p| parts.has(p));
            for f in folders.iter().filter(copied) {
                idn_cloud::nested::check(&plan, &f.path)
                    .map_err(|e| e.said(|why| format!("{}: {why}", f.name)))?;
            }
        }
        if self.here.told.take(folders, asker)? {
            self.runner.poke();
        }
        Ok(())
    }

    /// The folders told here handed to the Site Manager whose folder is `dir`, which this
    /// machine runs and is in the site of (`own`), or taken back from it: also while a plan
    /// is kept here, by which this machine copies them itself. A failure is said once; it is
    /// tried again at the next call.
    pub(crate) fn hand_over(&self, dir: &Path, own: bool) {
        // (Not known now: those handed over before stay.)
        if own && self.here.told.unread() {
            return;
        }
        let told = match own && !self.here.plan_file().exists() {
            true => self.here.told.as_told(),
            false => Vec::new(),
        };
        let why = match idn_open_protocol::node::folders::hand_over(dir, &told) {
            Ok(_) => String::new(),
            Err(e) => {
                format!("cloud backup: this machine's folders not handed to its Site Manager: {e}")
            }
        };
        let mut said = self.not_handed.lock_ok();
        if !why.is_empty() && *said != why {
            self.here.log(&why);
        }
        *said = why;
    }

    /// The Site Manager's [`idn_cloud::LINK_CLOUD`] item: the plan kept (or dropped) and
    /// followed, then a copy now when it says so (with the plan it came with: a machine
    /// that had none yet copies too), or only asked how it is doing. The answer: the
    /// status, what this machine holds that a plan copies, and how a restore is doing (one
    /// asked for with `restore`, the plan it is to use with it). A plan dropped ends a
    /// restore that uses the kept one, not one that came with its own. `site`: the active
    /// site's id (the CA's fingerprint), kept with the plan: another site's taking over
    /// deletes it ([`CloudCopy::site_changed`]).
    pub fn handle(&self, body: &[u8], site: Option<&str>) -> Result<Value, Refusal> {
        let v: Value = serde_json::from_slice(body).map_err(|e| format!("not JSON: {e}"))?;
        // (Known from here after a start: nothing changed the site since.)
        if let Some(site) = site {
            *self.here.active.lock_ok() = Some(Some(site.to_owned()));
        }
        if v.get("plan").is_some() {
            if v["plan"].is_null() {
                self.runner.stop_restore_of_kept_plan(ANSWER_WAIT);
                // (What a restore still owes stays known: the copy made once a plan comes
                // mustn't take it for deleted.)
                self.here.delete_plan()?;
            } else {
                self.keep(&v, site)?;
            }
            self.runner.follow();
        }
        if v["now"] == true {
            self.runner.run_now_soon();
        }
        if let Some(r) = v.get("restore") {
            // (A folder of this machine is only named on it.)
            if r["to"].as_str().is_some_and(|t| !t.is_empty()) {
                return Err("restore: to: only a program on the machine names a folder".into());
            }
            self.restore(r, None, &crate::media::index_of)?;
        }
        if let Some(f) = v.get("restore_first") {
            self.first(f)?;
        }
        // (Asked before the runner's first look, just started: the answer must be of the
        // plan kept, not of no copy at all, which reads as "its files are gone".)
        if !self.runner.followed() {
            self.runner.follow();
        }
        let plan_error = match self.here.kept() {
            Kept::Broken(why) => why,
            _ => String::new(),
        };
        Ok(
            json!({"backup": self.runner.status(), "plan_error": plan_error,
            "has": self.here.has(), "restore": self.runner.restore_state()}),
        )
    }

    /// How the copy is doing and the health of its location here, for the Site Manager
    /// unasked ([`idn_cloud::LINK_CLOUD_TOLD`]); `None`: nothing is copied.
    pub(crate) fn told_site(&self) -> Option<Value> {
        let backup = self.runner.status();
        let health = self.here.storage.health(backup["location"].as_str()?);
        Some(json!({"backup": backup, "health": health.to_json()}))
    }

    /// The plan of the item `v` kept, unless it is the one kept.
    fn keep(&self, v: &Value, site: Option<&str>) -> Result<(), Refusal> {
        // (Checked before it is kept. Its location may still be on its way.)
        Plan::check_json(&v["plan"])?;
        let mut plan = v["plan"].clone();
        if let Some(p) = plan.as_object_mut() {
            // (A location given whole is for one restore, and has the sign-in in it.)
            p.remove("at");
        }
        let mut keep = json!({"plan": plan, OF_SITE: site});
        Parts::kept(v).put(&mut keep);
        let file = self.here.plan_file();
        // (Told and written in one: a look meanwhile doesn't take it for another site's.)
        let mut active = self.here.active.lock_ok();
        *active = Some(site.map(str::to_owned));
        let kept = idn_common::fsutil::load_json::<Value>(&file);
        if kept.ok().flatten().as_ref() == Some(&keep) {
            return Ok(());
        }
        idn_common::fsutil::write_private(&file, keep.to_string().as_bytes()).map_err(Refusal::from)
    }

    /// What a program on this machine asks of restores (the `restore` request), with no site
    /// needed; `v` has `"op"`:
    /// - `"sources"` (`"location"`, `"remote"` or `"recovery"`, and `"folder"?`:
    ///   [`Where::parse`]; `"job"?`, `"machine"?`: only those): what is there;
    /// - `"preview"`, `"start"` (the same, and [`Asked::parse`]'s words: `"job"`, `"from"`,
    ///   `"mode"`, `"as_of"?`, `"to"?`, `"keep_free"?`): what a restore of that copy would
    ///   bring, and the restore;
    /// - `"first"` (`"items"`): those items of the library before the others;
    /// - `"stop"`: the list, look or restore running ended;
    /// - `"state"`: nothing more.
    ///
    /// The answer to each: `{"sources": Runner::sources_state, "restore":
    /// Runner::restore_state}`. A sign-in given is used for that call and not kept (a recovery
    /// file's, with `"keep": true`, is: refused with `in_site`, while the machine is in a site,
    /// whose list it is then). A raw rclone remote is refused: a program is no administrator.
    ///
    /// `asker`: whose program asks. The Node reads and writes with its own account's rights,
    /// so one of another account starts no restore, and neither lists what a place holds nor
    /// looks at what a restore would bring: a site's location, named by its id, showed it the
    /// machines and jobs of all the site. It may ask for the `"state"`, in which `"sources"` is
    /// empty.
    pub fn here_asked(&self, v: &Value, in_site: bool, asker: &Asker) -> Result<Value, Refusal> {
        self.here_asked_with(v, in_site, asker, &crate::media::index_of)
    }

    /// The place a program of the Node's own account names in `v`.
    fn place_given(&self, v: &Value, in_site: bool) -> Result<Where, Refusal> {
        if in_site && v["keep"] == true {
            return Err(Code::InSite.why(
                "keep: this machine is in a site: its storage locations are set at the Site \
                 Manager",
            ));
        }
        // (By its id: one that isn't in the list is said apart from a field that is wrong.)
        if let Some(id) = v["location"].as_str()
            && self.here.storage.locations().listed(id).is_none()
        {
            return Err(Code::NotFound.why(format!("location: no storage location {id:?}")));
        }
        Where::parse_allowed(v, &self.here.storage, &Allowed::NO_RAW)
    }

    fn here_asked_with(
        &self,
        v: &Value,
        in_site: bool,
        asker: &Asker,
        library: &dyn Fn(&Path) -> Option<Arc<LibraryServer>>,
    ) -> Result<Value, Refusal> {
        let text = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        let own = *asker == Asker::Own;
        match text("op").as_str() {
            "sources" if !own => {
                return Err(Code::NotAllowed.why(format!("a list of the copies {OWN_ACCOUNT}")));
            }
            "preview" | "start" if !own => {
                return Err(Code::NotAllowed.why(format!("a restore {OWN_ACCOUNT}")));
            }
            "sources" => {
                let only = Only {
                    job: text("job"),
                    machine: text("machine"),
                };
                self.runner.sources(self.place_given(v, in_site)?, only)?;
            }
            op @ ("preview" | "start") => {
                let mut ask = v.clone();
                ask["do"] = json!(if op == "start" { "start" } else { "look" });
                self.restore(&ask, Some(self.place_given(v, in_site)?), library)?;
            }
            "first" => self.first(v)?,
            "stop" => {
                self.runner.stop_sources(ANSWER_WAIT);
                self.runner.stop_restore(ANSWER_WAIT);
            }
            "state" => {}
            _ => return Err("op: sources, preview, start, first, stop or state".into()),
        }
        let sources = if own {
            self.runner.sources_state()
        } else {
            json!({"running": null, "last": null})
        };
        Ok(json!({"sources": sources, "restore": self.runner.restore_state()}))
    }

    /// The `"items"` of `v` fetched before the others ([`Runner::restore_first`]).
    fn first(&self, v: &Value) -> Result<(), Refusal> {
        self.runner
            .restore_first(&idn_cloud::asked::items(v)?)
            .map(drop)
    }

    /// The `restore` of the Site Manager's item ([`Asked::parse`], with the `"plan"` it is
    /// to use for a machine that keeps none), or of a program here, from the place `at` it
    /// names. `library`: the open library of a media folder. An error says why it
    /// was refused.
    fn restore(
        &self,
        r: &Value,
        at: Option<Where>,
        library: &dyn Fn(&Path) -> Option<Arc<LibraryServer>>,
    ) -> Result<(), Refusal> {
        let asked = Asked::parse(r).map_err(|e| format!("restore: {e}"))?;
        // (A stop needs no plan.)
        if asked.act == Act::Stop {
            self.runner.stop_restore(ANSWER_WAIT);
            return Ok(());
        }
        let own_plan = at.is_some() || r["plan"].is_object();
        let mut plan = if let Some(at) = at {
            if asked.from.is_empty() {
                return Err("from: the machine's folder there whose copy it is".into());
            }
            at.plan(asked.from.clone())
        } else if own_plan {
            Plan::from_json(&r["plan"], &self.here.storage)
                .map_err(|r| r.said(|why| format!("restore: the plan: {why}")))?
        } else {
            match self.here.kept() {
                Kept::Plan(p, _) => *p,
                Kept::Broken(why) => {
                    return Err(Code::Internal.why(format!("restore: the plan kept here: {why}")));
                }
                Kept::None => {
                    return Err(Code::Conflict.why(
                        "no backup plan is kept on this machine, and none came with the \
                         restore (if the Site Manager can't open its location's sign-in, enter \
                         it again there)",
                    ));
                }
            }
        };
        if own_plan {
            plan.site = self.here.site();
        }
        let job = match self
            .here
            .all()
            .into_iter()
            .find(|f| f.job.name == asked.job)
        {
            Some(f) if asked.to.is_empty() || f.job.source == Path::new(&asked.to) => f.job,
            Some(f) => {
                return Err(format!(
                    "{}: a program on this machine has said where that folder is ({}): \
                     restore it there, with no other folder named",
                    asked.job,
                    f.job.source.display()
                )
                .into());
            }
            None if !asked.to.is_empty() => self
                .here
                .told
                .not_told_yet(&asked.job, Path::new(&asked.to), &self.here.library_dir())
                .map_err(|r| r.said(|why| format!("{}: {why}", asked.job)))?,
            None if Part::of(&asked.job).is_some_and(|p| p != Part::Site) => {
                return Err(Code::NotFound.why(format!(
                    "{}: no program on this machine has said where that folder is: start the \
                     program it is of once, with this Node, or name the folder (to), then \
                     restore",
                    asked.job
                )));
            }
            None => {
                return Err(Code::NotFound.why(format!(
                    "{}: not a folder this machine's backup copies",
                    asked.job
                )));
            }
        };
        // (Told a while ago: what is there now may lead elsewhere.)
        self.here
            .told
            .may_restore(&job.name)
            .map_err(|r| r.said(|why| format!("{}: {why}", asked.job)))?;
        let library = if job.name == LIBRARY_JOB {
            Some(library(&job.source).ok_or_else(|| {
                Code::NotRunning.why("the media library isn't open on this machine")
            })?)
        } else {
            None
        };
        let from = Source {
            plan,
            job,
            library,
            kept_plan: !own_plan,
        };
        self.runner.restore(&asked, from)
    }
}

/// Whether the media folder `dir` holds anything but the library's own folder (an empty
/// one has nothing to copy).
fn library_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.file_name() != idn_library::META_DIR)))
}

#[cfg(test)]
mod tests;
