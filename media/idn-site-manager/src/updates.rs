//! Updates from the Site Manager (G10, idn-site-manager.md §SM.9): **one** update manager
//! (E7, 2026-12-08) for both ways a machine is reached.
//!
//! It keeps the releases of the applications carrying IDN (`releases/`, each checked as it
//! comes against IDN's release keys and the carriers' keys, [`release::site_keys`]), the
//! machines pinned to what they run (in the site's store), the staged rollout, and decides for
//! every machine alike: carried by the release's application, on a track that takes it,
//! no install under way. Each machine is then sent the release the way it is reached
//! ([`UpdateWay`]): on the LAN trust connection when it reports its update state there
//! ([`LanWay`]), else over the link, held until it connects (the link's `LinkWay`). Both
//! HTTP APIs (`/api/v1/release…`, `/api/v1/update`, `/api/releases`, `/api/updates`,
//! `/api/machines/{fp}/rollback|pin`) and a host call this one manager.

use crate::SiteError;
use crate::link::server::log_as;
pub use crate::reach::Tried;
use idn_authority::Authority;
use idn_common::code::Code;
use idn_common::sync::LockOk as _;
use idn_open_protocol::release::{self, Release};
use idn_open_protocol::xml::Element;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

mod releases;
mod rollout;
mod sending;
mod since;
mod to;
use sending::*;
use since::AtOffer;
pub use to::To;

/// How long the first machine has (installing, then its check-in) before a staged rollout
/// stops; "at the next restart", a day.
const FIRST_NOW: Duration = Duration::from_secs(20 * 60);
const FIRST_RESTART: Duration = Duration::from_secs(24 * 3600);
/// A staged rollout's state while the rest are sent (each still in `waiting` until its
/// result is in): kept so, a stop in the middle goes on at the next start.
const SENDING: &str = "sending";
/// A rollout's state when no machine it is for needed it: each that could take it has it.
const NOTHING_TO_DO: &str = "nothing to do: the machines it is for have it already";
/// How long a LAN machine may fetch the pieces with an update's token: a day ("at the
/// next restart" fetches now).
const TOKEN_FOR: Duration = Duration::from_secs(24 * 3600);
/// How long a manager just made (a restart) waits for a machine of a staged rollout's rest
/// that neither way lists yet before saying it is no longer reachable: the LAN's machines
/// are listed once they report again after the restart.
const SEEN_WAIT: Duration = Duration::from_secs(120);
/// The pinned machines (`{"pinned": [fp]}`): a row of the site's store
/// ([`crate::site_state::SITE_STATE`]) under the name its file had in the Site Manager's
/// folder until 2026-12-09.
const PINS: &str = "updates.json";

/// An update way and the facts it gave.
type WayFacts<'a> = (Arc<dyn UpdateWay>, &'a [(String, UpdateFacts)]);

/// The pins' file a Site Manager from before kept in its folder `dir`, moved into the
/// store ([`crate::site_state::move_file`]); whether it was. Its old rule kept: one that
/// can't be read is an error, left in place. Its lines after `log_name` when there is one.
fn move_pins(store: &idn_store::Store, dir: &Path, log_name: Option<&str>) -> io::Result<bool> {
    crate::site_state::move_file(
        store,
        dir,
        PINS,
        crate::site_state::Damaged::Error,
        |b| {
            serde_json::from_slice::<Value>(b)
                .map(drop)
                .map_err(|e| e.to_string())
        },
        log_name,
    )
}
/// The rollout under way, kept in the site's store (`job` → its JSON), so a staged one
/// goes on after a restart.
pub(crate) const JOB: idn_store::Table<str, [u8]> = idn_store::Table::new("update_job");
/// Machines sent a release at once by default (`IDN_UPDATE_SENDS`): each waits on its
/// machine's answer on a thread of its own.
pub const SENDS_AT_ONCE: usize = 16;

/// Machines sent a release at once: `IDN_UPDATE_SENDS` (1 to 256), else
/// [`SENDS_AT_ONCE`].
pub(crate) fn sends_at_once() -> usize {
    idn_common::switches::value("IDN_UPDATE_SENDS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| (1..=256).contains(n))
        .unwrap_or(SENDS_AT_ONCE)
}

/// Milliseconds since 1970 now.
fn now_ms() -> i64 {
    idn_common::epoch::millis() as i64
}

/// The value a machine's carrier reports its update by (`{"state", "version", "error"}`),
/// written once on this side (the Node writes its own copy until a
/// shared one is in `idn-mqtt`).
pub(crate) const UPDATE_VALUE: &str = idn_mqtt::topic::NODE_UPDATE;
/// The value a machine names the application carrying its IDN Node by.
pub(crate) const CARRIER_VALUE: &str = idn_mqtt::topic::NODE_CARRIER;

/// Writes an entry in the site's one audit: (by whom, the machine, the action, detail).
pub type Audit = Arc<dyn Fn(&str, &str, &str, Value) + Send + Sync>;

/// The updates' entries in the audit `users` keeps, each naming its machine.
pub(crate) fn audit_of(users: &Arc<crate::users::Users>) -> Audit {
    let users = users.clone();
    Arc::new(move |by: &str, fp: &str, action: &str, mut detail: Value| {
        if !fp.is_empty() {
            detail["machine"] = fp.into();
        }
        users.audit(by, "", action, &detail, None);
    })
}

/// What a way knows of a machine for an update.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpdateFacts {
    /// Its name for people; empty: this way knows none set on purpose (the census then
    /// takes its link record's, else the one it was enrolled by, else its fingerprint).
    pub name: String,
    /// The application carrying its IDN (its releases' product); empty: none registered.
    pub carrier: String,
    /// The update its carrier reports now: (state, version), e.g. `("installing", "2.0.0")`.
    pub update: Option<(String, String)>,
    /// Why that update failed, as reported; empty: it didn't, or not said.
    pub error: String,
    /// When that report came (ms since 1970), on a way where the machine reports again and
    /// again (the LAN); `None`: only what changed is said there (the link).
    pub heard_ms: Option<i64>,
    /// Its tags (the link's record; none from a report on the LAN: the census adds those
    /// a machine with no record was given, §SM.4.5).
    pub tags: BTreeMap<String, String>,
}

/// One way releases reach machines (§SM.9.3): the LAN trust connection or the link. Each
/// call is made off the runtime's workers (a rollout's thread, an API's blocking work): it
/// may block, on the machine's answer or the store.
pub trait UpdateWay: Send + Sync {
    /// `lan` or `link`.
    fn name(&self) -> &'static str;
    /// The machines this way reaches for updates now, each with what it knows of it.
    fn machines(&self) -> Vec<(String, UpdateFacts)>;
    /// Sends release `r` to machine `fp` (`when`: `now` or `restart`): on the LAN with
    /// `token` for its pieces, on the link held until it connects. How it went: taken (on
    /// the link: held), refused with why, or no answer (then the next way that reaches it
    /// is tried: a lab check).
    /// `downgrade`: asked for also where a newer one is installed.
    fn send(
        &self,
        fp: &str,
        r: &Release,
        token: &str,
        when: &str,
        downgrade: bool,
        by: &str,
    ) -> Tried<()>;
    /// Whether it reaches machine `fp` now (the LAN: its Node reporting; the link:
    /// connected), as against only knowing it (the link's record of a machine away).
    fn connected(&self, fp: &str) -> bool;
    /// Asks machine `fp` to go back to the release it ran before.
    fn rollback(&self, fp: &str, by: &str) -> io::Result<()>;
    /// Anything still held for machine `fp` withdrawn (it was pinned).
    fn withdraw(&self, _fp: &str, _by: &str) {}
}

/// How a machine was sent a release: on the LAN trust connection (it took it), held for
/// the link until it connects (its `node/update` says how it goes), or sent on the LAN
/// with no answer in time (it may have taken it, its answer lost: a lab check); what it
/// reports next settles that ([`Updates::tick`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Via {
    Lan,
    Link,
    Unanswered,
}

/// A machine and how sending it an update went (`Err`: why not).
pub(crate) type SendResult = (String, Result<Via, String>);

/// What an update offer reached: the machines it went to (their names), those that gave
/// no answer in time after it went (they may have taken it), and those of its scope it
/// didn't go to, with why (`(machine, why)`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Offered {
    /// The machines it went to, by name.
    pub machines: Vec<String>,
    /// The way each went to them, by name: `lan` or `link` (held there).
    pub via: BTreeMap<String, String>,
    /// The machines sent it with no answer in time, by name: taken or not, their next
    /// report says (a lab check: "refused" though one installed it).
    pub unanswered: Vec<String>,
    /// Those of `machines` it is held for, by name: gone to the link, which doesn't
    /// reach them now; they get it when they connect (the answer said
    /// `link` for a machine connected and for one away alike).
    pub held: Vec<String>,
    /// The machines of its scope it didn't go to: (name, why).
    pub refused: Vec<(String, String)>,
}

/// A rollout under way (kept in the store as JSON, [`JOB`]).
#[derive(serde::Serialize, serde::Deserialize)]
struct Job {
    product: String,
    version: String,
    when: String,
    /// Sent also to a machine with a newer version installed.
    #[serde(default)]
    downgrade: bool,
    token: String,
    /// Who started it (the audit of what goes over the link).
    by: String,
    /// The first machine (staged), and the others, still to be sent.
    first: Option<String>,
    rest: Vec<String>,
    /// When it started (ms since 1970: the first machine's time runs on across a restart).
    started_ms: i64,
    state: String,
    /// Each machine sent to, and whether it took it.
    sent: Vec<SendResult>,
    /// What the first machine reported as it was offered it.
    #[serde(default)]
    at_offer: AtOffer,
}

impl Job {
    /// Whether machines still wait for it: for the first one's install, or while the rest
    /// are sent. It can be stopped then, and neither may another start nor its release go.
    fn under_way(&self) -> bool {
        self.first.is_some() || self.state == SENDING
    }
}

/// A machine as the manager sees it: its fingerprint, the ways that reach it in the order
/// they are tried (never none), and what the first knows of it.
type Reach = (String, Vec<Arc<dyn UpdateWay>>, UpdateFacts);

impl std::fmt::Debug for Updates {
    /// Its folder only (it holds ways, locks and a job).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Updates")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// The Site Manager's update manager. One per Site Manager, shared by its API, its link
/// component and a host ([`crate::host`]).
pub struct Updates {
    /// The Site Manager's folder: the releases in `releases/`, the carriers' keys in
    /// [`release::CARRIER_KEYS`].
    dir: PathBuf,
    authority: Authority,
    /// The site's one store: the pins ([`PINS`]) and the rollout under way ([`JOB`]); the
    /// folder's files sent to it at once after a change here.
    store: idn_store::Store,
    /// Tokens for the LAN's pieces: the product and version they open, until when.
    tokens: Mutex<HashMap<String, (String, String, Instant)>>,
    job: Mutex<Option<Job>>,
    /// Held through a whole [`send`](Updates::send): two at once can't both find no
    /// rollout waiting and both start one.
    starting: Mutex<()>,
    /// The release store as last built, and the carrier keys file's change time it was
    /// built with: built again only when the keys change.
    releases: Mutex<Option<(Option<std::time::SystemTime>, release::Store)>>,
    lan: RwLock<Option<Arc<dyn UpdateWay>>>,
    link: RwLock<Option<Arc<dyn UpdateWay>>>,
    audit: RwLock<Option<Audit>>,
    /// One pin change at a time (read and written as one).
    pins_lock: Mutex<()>,
    /// When it was made: for [`SEEN_WAIT`].
    made: Instant,
    /// Machines sent a release with no answer in time ([`Via::Unanswered`]): its version,
    /// since when and what each reported before, until what they report settles it ([`Updates::tick`]).
    unanswered: Mutex<HashMap<String, (String, Instant, AtOffer)>>,
    /// The name its log lines start with (the link server's `Config::log_name`), when it
    /// has one.
    log_name: Option<String>,
}

/// What is left at `now_ms` of the pieces' token of a rollout started at `started_ms` (ms
/// since 1970): `None` once its [`TOKEN_FOR`] is over. Each start gave it a fresh day, so
/// a Site Manager restarted daily kept an old rollout's token working for good.
fn token_left(started_ms: i64, now_ms: i64) -> Option<Duration> {
    let left = started_ms.saturating_add(TOKEN_FOR.as_millis() as i64) - now_ms;
    // (At most a day: a clock set back doesn't lengthen it.)
    (left > 0).then(|| Duration::from_millis(left as u64).min(TOKEN_FOR))
}

/// `InvalidInput` with `why`.
fn invalid(why: impl Into<String>) -> io::Error {
    idn_common::err::invalid_input(why.into())
}

/// The release store of the Site Manager's folder `dir` (the one constructor): checked
/// against the carriers' keys as they are now, at most [`release::release_max_size`].
pub(crate) fn release_store(dir: &Path) -> release::Store {
    release::Store::new(dir.join("releases"))
        .with_product_keys(release::site_keys(dir))
        .max_size(release::release_max_size())
}

impl Updates {
    /// The manager for the Site Manager in `dir`, its site authority `authority`, its
    /// store `store` (the pins and the rollout kept there; the folder's files sent after a
    /// change). A rollout kept in the store from before a restart is taken up again (its
    /// pieces' token for the LAN good for what is left of its [`TOKEN_FOR`]). The pins a
    /// Site Manager from before kept in `updates.json` are moved into the store; a file
    /// that can't be read is left and said, and [`pins`](Self::pins) says it again until
    /// it can be. Its log lines start with `log_name` when there is one (the link
    /// server's `Config::log_name`).
    pub fn new(
        dir: &Path,
        authority: Authority,
        store: idn_store::Store,
        log_name: Option<String>,
    ) -> Arc<Updates> {
        let kept = store
            .write(|w| w.create_table(JOB))
            .and_then(|()| store.read(|r| r.get(JOB, "job")));
        let job = match kept {
            Ok(v) => v.and_then(|b| {
                serde_json::from_slice::<Job>(&b)
                    .map_err(|e| {
                        log_as(
                            log_name.as_deref(),
                            &format!("site manager: the rollout under way isn't readable: {e}"),
                        );
                    })
                    .ok()
            }),
            Err(e) => {
                log_as(
                    log_name.as_deref(),
                    &format!("site manager: the rollout under way can't be read: {e}"),
                );
                None
            }
        };
        let pins_moved = move_pins(&store, dir, log_name.as_deref()).unwrap_or_else(|e| {
            log_as(
                log_name.as_deref(),
                &format!("site manager: the pinned machines: {e}"),
            );
            false
        });
        let tokens = job
            .iter()
            .filter_map(|j| {
                let left = token_left(j.started_ms, now_ms())?;
                Some((
                    j.token.clone(),
                    (j.product.clone(), j.version.clone(), Instant::now() + left),
                ))
            })
            .collect();
        let u = Arc::new(Updates {
            dir: dir.to_owned(),
            authority,
            store,
            tokens: Mutex::new(tokens),
            job: Mutex::new(job),
            starting: Mutex::default(),
            releases: Mutex::default(),
            lan: RwLock::default(),
            link: RwLock::default(),
            audit: RwLock::default(),
            pins_lock: Mutex::default(),
            made: Instant::now(),
            unanswered: Mutex::default(),
            log_name,
        });
        // (The file gone from the folder's copy in the store at once.)
        if pins_moved {
            u.changed();
        }
        u
    }

    /// The rollout as it is now kept in the store (none: taken out), so a restart goes on
    /// with it. A failure is logged: the rollout goes on in memory.
    fn keep_job(&self, job: Option<&Job>) {
        let r = self.store.write(|w| match job {
            Some(j) => w.insert(
                JOB,
                "job",
                serde_json::to_vec(j).unwrap_or_default().as_slice(),
            ),
            None => w.remove(JOB, "job").map(drop),
        });
        if let Err(e) = r {
            self.log(&format!(
                "site manager: the rollout under way not kept: {e}"
            ));
        }
    }

    /// The LAN way (the Site Manager's API sets it as it starts).
    pub fn set_lan(&self, way: Arc<dyn UpdateWay>) {
        *self.lan.write().unwrap_or_else(|e| e.into_inner()) = Some(way);
    }

    /// The link's way (the link component sets it as it starts).
    pub fn set_link(&self, way: Arc<dyn UpdateWay>) {
        *self.link.write().unwrap_or_else(|e| e.into_inner()) = Some(way);
    }

    /// Where its audit entries go.
    pub fn set_audit(&self, audit: Audit) {
        *self.audit.write().unwrap_or_else(|e| e.into_inner()) = Some(audit);
    }

    fn ways(&self) -> Vec<Arc<dyn UpdateWay>> {
        let get = |w: &RwLock<Option<Arc<dyn UpdateWay>>>| {
            w.read().unwrap_or_else(|e| e.into_inner()).clone()
        };
        // The LAN first: a machine reporting there is sent it there.
        [get(&self.lan), get(&self.link)]
            .into_iter()
            .flatten()
            .collect()
    }

    fn audit(&self, by: &str, fp: &str, action: &str, detail: Value) {
        let a = self.audit.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(a) = a {
            a(by, fp, action, detail);
        }
    }

    /// The folder's files changed: sent to the store at once.
    fn changed(&self) {
        if let Err(e) = self.store.files_sync(&self.dir) {
            self.log(&format!("site manager: store: files: {e}"));
        }
    }

    /// One line in the log, after its name when it has one ([`Updates::new`]).
    fn log(&self, msg: &str) {
        log_as(self.log_name.as_deref(), msg);
    }
}

/// A machine's update track: the device option `update.track`, "stable" unless set.
pub(crate) fn machine_track(a: &Authority, fp: &str) -> String {
    a.options()
        .entries()
        .into_iter()
        .find(|(s, k, _)| {
            *s == idn_open_protocol::trust::OptionScope::Device(fp.to_owned())
                && k == "update.track"
        })
        .map(|(_, _, v)| v)
        .unwrap_or_else(|| release::STABLE.to_owned())
}

/// The application carrying a machine's IDN Node (idn-site-manager.md §SM.9): its report's
/// `<update managed_by>`; `None`: no carrier (it takes no releases).
pub(crate) fn managed_by_of(report: &Element) -> Option<String> {
    report
        .child("update")?
        .attr("managed_by")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// The LAN way: machines reporting their update state on the trust connection, sent the
/// signed manifest there (the machine checks it) with where and how to fetch its package
/// (the Site Manager's API port, a token).
pub struct LanWay {
    authority: Authority,
    port: u16,
}

impl LanWay {
    /// The LAN way of the site authority `authority`, its pieces fetched from the API on
    /// `port`.
    pub fn new(authority: Authority, port: u16) -> LanWay {
        LanWay { authority, port }
    }
}

/// What a machine's report says for an update.
fn facts_of_report(report: &Element) -> UpdateFacts {
    let u = report.child("update");
    UpdateFacts {
        name: crate::machines::reported_name(report)
            .unwrap_or("")
            .to_owned(),
        carrier: managed_by_of(report).unwrap_or_default(),
        update: u.map(|u| {
            (
                u.attr("state").unwrap_or("").to_owned(),
                u.attr("version").unwrap_or("").to_owned(),
            )
        }),
        error: u.and_then(|u| u.attr("error")).unwrap_or("").to_owned(),
        heard_ms: None,
        tags: BTreeMap::new(),
    }
}

impl UpdateWay for LanWay {
    fn name(&self) -> &'static str {
        "lan"
    }

    fn machines(&self) -> Vec<(String, UpdateFacts)> {
        // (A session silent for long isn't one that reaches it: a lab check.)
        let silent = crate::reach::node_silent_limit();
        self.authority
            .node_reports()
            .into_iter()
            .filter(|r| r.age <= silent && r.report.child("update").is_some())
            .map(|r| {
                let mut facts = facts_of_report(&r.report);
                facts.heard_ms = Some(now_ms() - r.age.as_millis() as i64);
                (r.fingerprint, facts)
            })
            .collect()
    }

    fn connected(&self, fp: &str) -> bool {
        crate::reach::node_reporting(&self.authority, fp)
    }

    fn send(
        &self,
        fp: &str,
        r: &Release,
        token: &str,
        when: &str,
        downgrade: bool,
        _by: &str,
    ) -> Tried<()> {
        let b64 = |b: &[u8]| idn_common::text::base64(b);
        let mut e = Element::new("update")
            .with_attr("version", &r.manifest.version)
            .with_attr("when", when)
            .with_attr("port", &self.port.to_string())
            .with_attr("token", token)
            .with_attr("manifest", &b64(&r.manifest_bytes))
            .with_attr("signature", &b64(&r.signature));
        if downgrade {
            e = e.with_attr("downgrade", "true");
        }
        // No answer in time (or not on its trust connection): tried the other way.
        match self.authority.update_node(fp, e, Duration::from_secs(10)) {
            Ok(reply) => match answer(Ok(reply)) {
                Ok(()) => Tried::Taken(()),
                Err(why) => Tried::Refused(why),
            },
            Err(e) => crate::reach::no_answer(&e),
        }
    }

    fn rollback(&self, fp: &str, _by: &str) -> io::Result<()> {
        // (Not reached, no answer in time: as the trust connection said, for the APIs'
        // 503/504; refused by the machine: the request's, a 400.)
        let reply =
            self.authority
                .update_node(fp, Element::new("rollback"), Duration::from_secs(10))?;
        answer(Ok(reply)).map_err(invalid)
    }
}

/// A machine's answer on the trust connection: `ok`, or its error (without its
/// "update: " prefix, as the link's are said).
fn answer(r: io::Result<Element>) -> Result<(), String> {
    match r {
        Ok(reply) if reply.attr("ok") == Some("true") => Ok(()),
        Ok(reply) => Err(reply
            .attr("error")
            .unwrap_or("the machine refused")
            .trim_start_matches("update: ")
            .to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests;
