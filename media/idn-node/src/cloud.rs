//! This machine's part of the site's backup to the cloud (idn-site-manager.md §SM.8.2),
//! [`CloudCopy`]: the plan its Site Manager sends ([`idn_cloud::LINK_CLOUD`]: with this
//! machine's folder in the remote, and a "now" with it), kept in the Node's state folder
//! ([`PLAN_FILE`], its sign-in sealed with this machine's key, [`idn_cloud::Sealed`]), and
//! what this machine has to copy: the media library, and the folders its programs told the
//! Node of ([`folders`]: a desk's and a switcher's recordings, the daily copies of the
//! programs' settings). The copy itself, its looks and the restores are the runner's
//! ([`idn_cloud::Runner`]), one per Node.
//!
//! The plan is the site's, and so is its sign-in: it is deleted, and the copy and a restore
//! stopped, when the machine leaves its site or its site revokes it
//! ([`CloudCopy::forget_plan`]; a revocation is looked for at each of the runner's looks
//! too), and when another site becomes the active one ([`CloudCopy::site_changed`]).
//!
//! The Site Manager may also ask for a restore from the copy: a look at what it would do,
//! or the restore itself. The plan that comes with one, its sign-in with it, is used for
//! that one and not kept: a machine that holds nothing yet, sent no plan to keep, can
//! restore all the same.

use idn_cloud::backup::LIBRARY_JOB;
use idn_cloud::runner::ANSWER_WAIT;
use idn_cloud::{
    Act, Asked, Folder, Part, Parts, Plan, Program, Runner, Sealed, Source, Timing, Wanted,
};
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use idn_open_protocol::node::folders::OwnFolder;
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
/// Said of the recordings when no program told the Node of any.
const NONE_TOLD: &str = "nothing to copy: no program on this machine has said where its \
                         recordings are (a desk or a switcher says so once it has run with \
                         this Node)";

/// Whether the site revoked this Node.
type Revoked = Box<dyn Fn() -> bool + Send + Sync>;

/// This machine as the runner sees it.
struct Here {
    state: PathBuf,
    /// The Node runs as the system's service: its media folder is the service's.
    service: AtomicBool,
    revoked: Mutex<Option<Revoked>>,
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

    fn kept(&self) -> Kept {
        let read = || -> Result<Option<(Plan, Parts)>, String> {
            let Some(v) = idn_common::fsutil::load_json::<Value>(&self.plan_file())
                .map_err(|e| e.to_string())?
            else {
                return Ok(None);
            };
            let plain = Sealed::new(&self.state)
                .and_then(|s| s.open(v["sealed"].as_str().unwrap_or("")))
                .map_err(|e| e.to_string())?;
            let plan = serde_json::from_slice(&plain)
                .map_err(|_| "its sealed part isn't a plan".to_owned())
                .and_then(|v: Value| Plan::from_json(&v))?;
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

    /// The site's plan deleted for good, and what a restore still owed with it. A failure
    /// is logged; the next look tries again.
    fn forget(&self) {
        match self.delete_plan() {
            Ok(true) => self.log("cloud backup: the site's plan deleted (out of the site)"),
            Ok(false) => {}
            Err(e) => self.log(&format!("cloud backup: {PLAN_FILE}: {e}")),
        }
        idn_cloud::restore::forget_owed(&self.state);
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
    /// library, folders of its programs. The Site Manager sends the plan, and its sign-in,
    /// only to a machine that holds one of them.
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
            told: folders::Told::load(state),
            said: Mutex::default(),
        });
        Arc::new(CloudCopy {
            runner: Runner::with_timing(state, here.clone(), timing),
            here,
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
    /// and a restore stopped.
    pub fn forget_plan(&self) {
        // (Ended first: what it owes is forgotten too.)
        self.runner.stop_restore(Timing::default().stop);
        self.here.forget();
        self.runner.follow();
    }

    /// The active site changed (another, or none; its id `site`, the CA's fingerprint): a
    /// plan kept for another site is deleted ([`CloudCopy::forget_plan`]). The same site
    /// again (a new certificate) keeps it.
    pub fn site_changed(&self, site: Option<&str>) {
        let Ok(Some(v)) = idn_common::fsutil::load_json::<Value>(&self.here.plan_file()) else {
            return;
        };
        if site.is_none() || v[OF_SITE].as_str() != site {
            self.forget_plan();
        }
    }

    /// The folders a program here has ([`idn_open_protocol::node::folders`]), kept and
    /// copied from now on as the plan says. An error says why they aren't taken.
    pub fn told(&self, folders: Vec<OwnFolder>) -> Result<(), String> {
        if self.here.told.take(folders)? {
            self.runner.poke();
        }
        Ok(())
    }

    /// The Site Manager's [`idn_cloud::LINK_CLOUD`] item: the plan kept (or dropped) and
    /// followed, then a copy now when it says so (with the plan it came with: a machine
    /// that had none yet copies too), or only asked how it is doing. The answer: the
    /// status, what this machine holds that a plan copies, and how a restore is doing (one
    /// asked for with `restore`, the plan it is to use with it). A plan dropped ends a
    /// restore that uses the kept one, not one that came with its own. `site`: the active
    /// site's id (the CA's fingerprint), kept with the plan: another site's taking over
    /// deletes it ([`CloudCopy::site_changed`]).
    pub fn handle(&self, body: &[u8], site: Option<&str>) -> Result<Value, String> {
        let v: Value = serde_json::from_slice(body).map_err(|e| format!("not JSON: {e}"))?;
        if v.get("plan").is_some() {
            if v["plan"].is_null() {
                self.runner.stop_restore_of_kept_plan(ANSWER_WAIT);
                // (What a restore under way, or one stopped with no plan kept, still owes
                // stays known: the copy made once a plan comes mustn't take it for
                // deleted.)
                if self.here.delete_plan().map_err(|e| e.to_string())? && !self.runner.restoring() {
                    idn_cloud::restore::forget_owed(&self.here.state);
                }
            } else {
                self.keep(&v, site)?;
            }
            self.runner.follow();
        }
        if v["now"] == true {
            self.runner.follow();
            self.runner.run_now();
        }
        if let Some(r) = v.get("restore") {
            self.restore(r, &crate::media::index_of)?;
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

    /// The plan of the item `v` kept, its sign-in sealed, unless it is the one kept.
    fn keep(&self, v: &Value, site: Option<&str>) -> Result<(), String> {
        // (Checked before it is kept.)
        let plan = Plan::from_json(&v["plan"])?;
        let parts = Parts::kept(v);
        let file = self.here.plan_file();
        let same_site = idn_common::fsutil::load_json::<Value>(&file)
            .ok()
            .flatten()
            .is_some_and(|k| k[OF_SITE].as_str() == site);
        if same_site && matches!(self.here.kept(), Kept::Plan(p, was) if *p == plan && was == parts)
        {
            return Ok(());
        }
        let sealed = Sealed::new(&self.here.state)
            .map_err(|e| e.to_string())?
            .seal(v["plan"].to_string().as_bytes());
        let mut keep = json!({"sealed": sealed, OF_SITE: site});
        parts.put(&mut keep);
        idn_common::fsutil::write_private(&file, keep.to_string().as_bytes())
            .map_err(|e| e.to_string())
    }

    /// The `restore` of the Site Manager's item ([`Asked::parse`], with the `"plan"` it is
    /// to use for a machine that keeps none). `library`: the open library of a media
    /// folder. An error says why it was refused.
    fn restore(
        &self,
        r: &Value,
        library: &dyn Fn(&Path) -> Option<Arc<LibraryServer>>,
    ) -> Result<(), String> {
        let asked = Asked::parse(r).map_err(|e| format!("restore: {e}"))?;
        // (A stop needs no plan.)
        if asked.act == Act::Stop {
            self.runner.stop_restore(ANSWER_WAIT);
            return Ok(());
        }
        let own_plan = r["plan"].is_object();
        let plan = if own_plan {
            Plan::from_json(&r["plan"]).map_err(|e| format!("restore: the plan: {e}"))?
        } else {
            match self.here.kept() {
                Kept::Plan(p, _) => *p,
                Kept::Broken(why) => return Err(format!("restore: the plan kept here: {why}")),
                Kept::None => {
                    return Err(
                        "no backup plan is kept on this machine, and none came with the \
                         restore (if the Site Manager can't open its sign-in, set the remote \
                         again there)"
                            .into(),
                    );
                }
            }
        };
        let job = match self
            .here
            .all()
            .into_iter()
            .find(|f| f.job.name == asked.job)
        {
            Some(f) => f.job,
            None if Part::of(&asked.job).is_some_and(|p| p != Part::Site) => {
                return Err(format!(
                    "{}: no program on this machine has said where that folder is: start the \
                     program it is of once, with this Node, then restore",
                    asked.job
                ));
            }
            None => {
                return Err(format!(
                    "{}: not a folder this machine's backup copies",
                    asked.job
                ));
            }
        };
        let library = if job.name == LIBRARY_JOB {
            Some(library(&job.source).ok_or("the media library isn't open on this machine")?)
        } else {
            None
        };
        self.runner.restore(
            &asked,
            Source {
                plan,
                job,
                library,
                kept_plan: !own_plan,
            },
        )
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
