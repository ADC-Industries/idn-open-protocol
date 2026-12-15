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

pub use crate::reach::Tried;
use idn_authority::Authority;
use idn_common::sync::LockOk as _;
use idn_open_protocol::release::{self, Release};
use idn_open_protocol::xml::Element;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// How long the first machine has (installing, then its check-in) before a staged rollout
/// stops; "at the next restart", a day.
const FIRST_NOW: Duration = Duration::from_secs(20 * 60);
const FIRST_RESTART: Duration = Duration::from_secs(24 * 3600);
/// A staged rollout's state while the rest are sent (each still in `waiting` until its
/// result is in): kept so, a stop in the middle goes on at the next start.
const SENDING: &str = "sending";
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
/// can't be read is an error, left in place.
fn move_pins(store: &idn_store::Store, dir: &Path) -> io::Result<bool> {
    crate::site_state::move_file(store, dir, PINS, crate::site_state::Damaged::Error, |b| {
        serde_json::from_slice::<Value>(b)
            .map(drop)
            .map_err(|e| e.to_string())
    })
}
/// The rollout under way, kept in the site's store (`job` → its JSON), so a staged one
/// goes on after a restart.
pub(crate) const JOB: idn_store::Table<str, [u8]> = idn_store::Table::new("update_job");
/// Machines sent a release at once by default (`IDN_UPDATE_SENDS`): each waits on its
/// machine's answer on a thread of its own.
pub const SENDS_AT_ONCE: usize = 16;

/// Machines sent a release at once: `IDN_UPDATE_SENDS` (1 to 256), else
/// [`SENDS_AT_ONCE`].
fn sends_at_once() -> usize {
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

/// What a way knows of a machine for an update.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpdateFacts {
    /// Its name for people (the fingerprint when it has none).
    pub name: String,
    /// The application carrying its IDN (its releases' product); empty: none registered.
    pub carrier: String,
    /// The update its carrier reports now: (state, version), e.g. `("installing", "2.0.0")`.
    pub update: Option<(String, String)>,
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
    fn send(&self, fp: &str, r: &Release, token: &str, when: &str, by: &str) -> Tried<()>;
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
    /// reach them now; they get it when they connect (a lab round: the answer said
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
    /// Held through a whole [`start`](Updates::start): two at once can't both find no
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
    /// Machines sent a release with no answer in time ([`Via::Unanswered`]): its version
    /// and since when, until what they report settles it ([`Updates::tick`]).
    unanswered: Mutex<HashMap<String, (String, Instant)>>,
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
    /// it can be.
    pub fn new(dir: &Path, authority: Authority, store: idn_store::Store) -> Arc<Updates> {
        let kept = store
            .write(|w| w.create_table(JOB))
            .and_then(|()| store.read(|r| r.get(JOB, "job")));
        let job = match kept {
            Ok(v) => v.and_then(|b| serde_json::from_slice::<Job>(&b).ok()),
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "site manager: the rollout under way can't be read: {e}"
                ));
                None
            }
        };
        let pins_moved = move_pins(&store, dir).unwrap_or_else(|e| {
            idn_open_protocol::log::log(&format!("site manager: the pinned machines: {e}"));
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
            idn_open_protocol::log::log(&format!(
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
        // The LAN first: a machine reporting there is sent it there (lab F11).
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
            idn_open_protocol::log::log(&format!("site manager: store: files: {e}"));
        }
    }

    /// The releases kept: built once, and again when the carriers' keys file changes
    /// (it was read again at every call).
    pub(crate) fn store(&self) -> release::Store {
        let keys_at = std::fs::metadata(self.dir.join(release::CARRIER_KEYS))
            .and_then(|m| m.modified())
            .ok();
        let mut kept = self.releases.lock_ok();
        if let Some((at, s)) = kept.as_ref()
            && *at == keys_at
        {
            return s.clone();
        }
        let s = release_store(&self.dir);
        *kept = Some((keys_at, s.clone()));
        s
    }

    /// `product`'s `version`, opened (checked).
    pub(crate) fn open(&self, product: &str, version: &str) -> io::Result<Release> {
        self.store().open(product, version)
    }

    // ---- releases

    /// The releases kept, by product, newest version first: `[{version, notes, created,
    /// product, track, platforms: [{platform, name, size}], size}]`.
    pub fn releases(&self) -> Vec<Value> {
        self.store()
            .list()
            .into_iter()
            .map(|r| {
                let m = r.manifest;
                json!({
                    "version": m.version, "notes": m.notes, "created": m.created,
                    "product": m.product, "track": m.track,
                    "platforms": m.packages.iter().map(|p| json!({
                        "platform": p.platform, "name": p.name, "size": p.size,
                    })).collect::<Vec<_>>(),
                    "size": m.packages.iter().map(|p| p.size).sum::<u64>(),
                })
            })
            .collect()
    }

    /// Takes a release file (uploaded to `path`): kept if it is signed by IDN's key or its
    /// product's carrier key (else removed, `InvalidInput` with why). Its manifest.
    pub fn add_release(&self, path: &Path, by: &str) -> io::Result<Value> {
        let m = self.store().add(path);
        // Kept or refused (and removed), the folder's files changed.
        self.changed();
        self.kept(m?, by)
    }

    /// A piece of an upload in pieces (the LAN API's), at `offset` (0 starts it again).
    pub fn upload_piece(&self, offset: u64, body: &[u8]) -> io::Result<()> {
        self.store().upload_piece(offset, body)
    }

    /// The upload in pieces whole: checked and kept as [`add_release`](Self::add_release)
    /// keeps a file. Its manifest.
    pub fn upload_done(&self, by: &str) -> io::Result<Value> {
        let m = self.store().upload_done();
        self.changed();
        self.kept(m?, by)
    }

    fn kept(&self, m: release::Manifest, by: &str) -> io::Result<Value> {
        self.audit(
            by,
            "",
            "release.add",
            json!({ "version": m.version, "product": m.product }),
        );
        Ok(m.to_json())
    }

    /// Removes `product`'s `version`; `false`: none kept. Refused (`InvalidInput`) while a
    /// staged rollout of it waits to send it to the rest (they were never sent).
    pub fn remove_release(&self, product: &str, version: &str, by: &str) -> io::Result<bool> {
        let rolling = self
            .job
            .lock_ok()
            .as_ref()
            .is_some_and(|j| j.first.is_some() && j.product == product && j.version == version);
        if rolling {
            return Err(invalid(
                "a staged rollout of this release is under way: stop it first",
            ));
        }
        let gone = self.store().remove(product, version)?;
        if gone {
            self.changed();
            self.audit(
                by,
                "",
                "release.remove",
                json!({ "product": product, "version": version }),
            );
        }
        Ok(gone)
    }

    /// The carrying applications' release keys set here, each with the product it signs
    /// for: `(product, hex key)`, besides IDN's own and `IDN_RELEASE_KEYS`.
    pub fn release_keys(&self) -> io::Result<Vec<(String, String)>> {
        Ok(release::read_carrier_keys(&self.dir)?
            .iter()
            .map(|(p, k)| (p.clone(), idn_common::hex::hex(k)))
            .collect())
    }

    /// Sets the carrying applications' release keys (`(product, hex public key)`: each key
    /// signs that product's releases only; none: only IDN's and the environment's),
    /// audited. A product or key that isn't one is refused (`InvalidInput`), none changed.
    pub fn set_release_keys(&self, keys: &[(String, String)], by: &str) -> io::Result<()> {
        let parsed = keys
            .iter()
            .map(|(p, k)| {
                if !release::valid_product(p) {
                    return Err(invalid(format!("product {p:?}: 1 to 40 of a-z, 0-9 and -")));
                }
                let k = release::parse_key(k).ok_or_else(|| {
                    invalid(format!(
                        "{k:?} isn't a release key's public half (64 hex digits)"
                    ))
                })?;
                Ok((p.clone(), k))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let was = self.release_keys().unwrap_or_default();
        release::write_carrier_keys(&self.dir, &parsed)?;
        // (The release store built again with them, whatever the file's time says.)
        *self.releases.lock_ok() = None;
        self.changed();
        let now = self.release_keys().unwrap_or_default();
        self.audit(by, "", "release.keys", json!({ "from": was, "to": now }));
        Ok(())
    }

    /// The newest release (by version) kept for `product` that a machine on `track` may
    /// take (§N.42), its version.
    pub fn newest_for(&self, product: &str, track: &str) -> Option<String> {
        self.store()
            .newest_for(product, track)
            .map(|r| r.manifest.version)
    }

    // ---- the LAN's pieces

    /// A piece of `product`'s `version` `platform` package for a LAN machine with an
    /// update's token (one rollout's, for that release only).
    pub(crate) fn piece(
        &self,
        product: &str,
        version: &str,
        platform: &str,
        offset: u64,
        len: usize,
        token: &str,
    ) -> Result<Vec<u8>, &'static str> {
        let ok = self
            .tokens
            .lock_ok()
            .get(token)
            .is_some_and(|(p, v, until)| p == product && v == version && Instant::now() < *until);
        if !ok {
            return Err("403 Forbidden");
        }
        self.store()
            .piece(product, version, platform, offset, len)
            .map_err(|_| "404 Not Found")
    }

    /// A token for the pieces of `product`'s `version`, for [`TOKEN_FOR`].
    fn new_token(&self, product: &str, version: &str) -> String {
        let token = idn_open_protocol::random::token_hex(16);
        let now = Instant::now();
        let mut tokens = self.tokens.lock_ok();
        // Those past their day dropped: one is made for every rollout and offer.
        tokens.retain(|_, (_, _, until)| *until > now);
        tokens.insert(
            token.clone(),
            (product.to_owned(), version.to_owned(), now + TOKEN_FOR),
        );
        token
    }

    // ---- pins

    /// The pinned machines, from the site's store; an error when they can't be read there,
    /// or when the file a Site Manager from before kept them in is still there and can't
    /// be read (left in place: an offer to a tag or every machine then waits, rather than
    /// reaching the machines held back, and no pin is written over the others
    /// 3). Such a file is moved in as soon as it can be read.
    pub fn pins(&self) -> io::Result<Vec<String>> {
        let row = || {
            self.store
                .read(|r| r.get(crate::site_state::SITE_STATE, PINS))
        };
        let mut b = row()?;
        if b.is_none() && move_pins(&self.store, &self.dir)? {
            self.changed();
            b = row()?;
        }
        let Some(b) = b else {
            return Ok(Vec::new());
        };
        let v = serde_json::from_slice::<Value>(&b).map_err(|e| {
            idn_common::err::invalid_data(format_args!(
                "the site's store's {PINS}: can't be read: {e}"
            ))
        })?;
        Ok(v["pinned"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Pins a machine (`true`: offers to a tag or every machine skip it, and what was held
    /// for it is withdrawn) or lets it be updated again. A machine neither way reaches
    /// isn't pinned (one already pinned can still be let go): `NotFound`.
    pub fn set_pin(&self, fp: &str, on: bool, by: &str) -> io::Result<()> {
        {
            let _one = self.pins_lock.lock_ok();
            let mut p = self.pins()?;
            let known = self.census().iter().any(|(f, ..)| f == fp);
            if !known && (on || !p.iter().any(|x| x == fp)) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"));
            }
            p.retain(|x| x != fp);
            if on {
                p.push(fp.to_owned());
            }
            crate::site_state::save(&self.store, PINS, &json!({ "pinned": p }))?;
        }
        self.audit(by, fp, "update.pin", json!({ "pinned": on }));
        if on {
            // An offer held for it from before the pin isn't installed when it connects.
            for w in self.ways() {
                w.withdraw(fp, by);
            }
            // Nor is it sent the release later by a staged rollout waiting on its first
            // machine (§SM.9.4; the rest went to it all the same).
            let mut g = self.job.lock_ok();
            if let Some(job) = g.as_mut()
                && job.rest.iter().any(|x| x == fp)
            {
                job.rest.retain(|x| x != fp);
                job.sent.push((fp.to_owned(), Err("pinned".to_owned())));
                self.keep_job(Some(&*job));
            }
        }
        Ok(())
    }

    // ---- which machine, which way

    /// Every machine an update reaches, once, by the site's one presence list
    /// ([`crate::reach::presence_of`], E9) and its one rule for an update's ways
    /// ([`crate::reach::Purpose::Update`]): the trust connection when its Node reports its
    /// update state there, then its link when it is connected (tried when the LAN gives no
    /// answer: a lab check); a machine on neither now but known to the link is held for
    /// it until it connects. What is known of it is its first way's; its tags the link
    /// record's (a LAN machine with one is offered by tag too), else those it was given
    /// on the LAN (§SM.4.5).
    fn census(&self) -> Vec<Reach> {
        use crate::reach::{LinkSeen, Purpose, TrustSeen, Way};
        let get = |w: &RwLock<Option<Arc<dyn UpdateWay>>>| {
            w.read().unwrap_or_else(|e| e.into_inner()).clone()
        };
        let (lan, link) = (get(&self.lan), get(&self.link));
        let facts_of =
            |w: &Option<Arc<dyn UpdateWay>>| w.as_ref().map(|w| w.machines()).unwrap_or_default();
        let (lan_facts, link_facts) = (facts_of(&lan), facts_of(&link));
        let trust: Vec<TrustSeen> = lan_facts
            .iter()
            .map(|(fp, f)| TrustSeen {
                fingerprint: fp.clone(),
                name: f.name.clone(),
                reporting: true,
                revoked: false,
            })
            .collect();
        // (The link way lists its records, revoked ones left out; connected or not, an
        // update can wait there.)
        let seen: Vec<LinkSeen> = link_facts
            .iter()
            .map(|(fp, f)| LinkSeen {
                fingerprint: fp.clone(),
                name: f.name.clone(),
                tags: f.tags.clone(),
                online: link.as_ref().is_some_and(|w| w.connected(fp)),
                revoked: false,
            })
            .collect();
        let find = |facts: &[(String, UpdateFacts)], fp: &str| {
            facts.iter().find(|(f, _)| f == fp).map(|(_, x)| x.clone())
        };
        // A machine with no link record has the tags it was given on the LAN (§SM.4.5).
        let lan_tags = crate::machines::lan_tags(&self.store);
        crate::reach::presence_of(&trust, &seen)
            .into_iter()
            .filter_map(|r| {
                let ways: Vec<WayFacts> = r
                    .ways_for(Purpose::Update)
                    .into_iter()
                    .filter_map(|w| match w {
                        Way::Trust => Some((lan.clone()?, &lan_facts[..])),
                        Way::Link => Some((link.clone()?, &link_facts[..])),
                    })
                    .collect();
                let first_facts: &[(String, UpdateFacts)] = ways.first()?.1;
                let mut facts = find(first_facts, &r.fingerprint)?;
                let ways: Vec<Arc<dyn UpdateWay>> = ways.into_iter().map(|(w, _)| w).collect();
                if facts.tags.is_empty() {
                    facts.tags = r.tags.clone();
                }
                if facts.tags.is_empty() && !r.held {
                    facts.tags = lan_tags.get(&r.fingerprint).cloned().unwrap_or_default();
                }
                if facts.name.is_empty() {
                    facts.name = r.fingerprint.clone();
                }
                Some((r.fingerprint, ways, facts))
            })
            .collect()
    }

    /// Why machine `facts` doesn't take release `r` (another carrier or none, a track
    /// that doesn't take it, an install under way); `None`: it does.
    fn refusal(&self, fp: &str, facts: &UpdateFacts, r: &Release) -> Option<String> {
        let (product, track) = (&r.manifest.product, &r.manifest.track);
        if facts.carrier.is_empty() {
            return Some(
                "no carrier registered: the application that installed IDN there updates it".into(),
            );
        }
        if facts.carrier != *product {
            return Some(format!(
                "carried by {}, not {product}: its releases only",
                facts.carrier
            ));
        }
        let t = machine_track(&self.authority, fp);
        if !release::track_fits(track, &t) {
            return Some(format!(
                "a {track} release, and the machine is on the {t} track"
            ));
        }
        // (The same release again while it fetches that one: held anew, not refused.)
        if facts.update.as_ref().is_some_and(|(s, v)| {
            matches!(s.as_str(), "downloading" | "installing") && *v != r.manifest.version
        }) {
            return Some("the carrier is installing one: wait until it is done".into());
        }
        None
    }

    /// Sends `r` to each of `to` (each checked first), [`sends_at_once`] at a time (a
    /// thread each: 200 machines were 200 threads); their results in order.
    fn send_all(
        &self,
        to: &[&Reach],
        r: &Release,
        token: &str,
        when: &str,
        by: &str,
    ) -> Vec<SendResult> {
        let mut out = Vec::with_capacity(to.len());
        for some in to.chunks(sends_at_once()) {
            // The site stopping: the rest said so at once, not each asked and waited for.
            if self.authority.closing() {
                let n = out.len();
                out.extend(
                    to[n..]
                        .iter()
                        .map(|(fp, ..)| (fp.clone(), Err("the site is stopping".to_owned()))),
                );
                break;
            }
            out.extend(self.send_some(some, r, token, when, by));
        }
        out
    }

    /// [`send_all`](Self::send_all)'s: `to` all at once.
    fn send_some(
        &self,
        to: &[&Reach],
        r: &Release,
        token: &str,
        when: &str,
        by: &str,
    ) -> Vec<SendResult> {
        std::thread::scope(|s| {
            let running: Vec<_> = to
                .iter()
                .map(|(fp, ways, facts)| {
                    let t = s.spawn(move || self.send_one(fp, ways, facts, r, token, when, by));
                    (fp.clone(), t)
                })
                .collect();
            running
                .into_iter()
                .map(|(fp, t)| {
                    let res = t
                        .join()
                        .unwrap_or_else(|_| Err("internal error sending the update".into()));
                    (fp, res)
                })
                .collect()
        })
    }

    /// Sends `r` to machine `fp` (checked first) by its `ways` in order
    /// ([`crate::reach::deliver`]: the LAN first, then its link when the LAN gives no
    /// answer; a lab check): how it went, and so in the audit, one entry a machine
    /// (`update.delivery`, `via` `lan` or `link`; after the offer's own entry, which is
    /// written before any is sent).
    #[allow(clippy::too_many_arguments)]
    fn send_one(
        &self,
        fp: &str,
        ways: &[Arc<dyn UpdateWay>],
        facts: &UpdateFacts,
        r: &Release,
        token: &str,
        when: &str,
        by: &str,
    ) -> Result<Via, String> {
        let (via, res) = match self.refusal(fp, facts, r) {
            Some(why) => (None, Err(why)),
            None => {
                // The way it last went out on with no answer, if any.
                let mut unanswered_on = None;
                let (way, tried) = crate::reach::deliver(ways, |w| {
                    let t = w.send(fp, r, token, when, by);
                    if matches!(t, Tried::NoAnswer { sent: true, .. }) {
                        unanswered_on = Some(w.name());
                    }
                    t
                });
                let way = way.map(|w| w.name());
                match tried {
                    Tried::Taken(()) => {
                        let kept = way.unwrap_or("lan");
                        // The newest offer only, the one way: anything held for it the
                        // other way withdrawn (lab N36: sent on the LAN, nothing held for
                        // the link).
                        self.withdraw_others(fp, kept, by);
                        // (An earlier offer's lost answer no longer waited for.)
                        self.unanswered.lock_ok().remove(fp);
                        let via = if kept == "lan" { Via::Lan } else { Via::Link };
                        (Some(kept), Ok(via))
                    }
                    Tried::Refused(why) => (way, Err(why)),
                    // Sent, and no answer in time on any way: it may have taken it, its
                    // answer lost (a lab check: reported refused, and the machine installed
                    // it). Not refused: what it reports next settles it (`tick`).
                    Tried::NoAnswer { sent: true, .. } => {
                        let on = unanswered_on.unwrap_or("lan");
                        self.withdraw_others(fp, on, by);
                        let since = (r.manifest.version.clone(), Instant::now());
                        self.unanswered.lock_ok().insert(fp.to_owned(), since);
                        (Some(on), Ok(Via::Unanswered))
                    }
                    Tried::NoAnswer { why, .. } => (None, Err(why)),
                }
            }
        };
        self.audit(
            by,
            fp,
            "update.delivery",
            json!({
                "product": r.manifest.product, "version": r.manifest.version, "when": when,
                "via": via, "result": delivery_state(&res), "why": res.as_ref().err(),
            }),
        );
        res
    }

    /// Anything held for machine `fp` on the ways other than `kept` withdrawn: the newest
    /// offer (or a rollback) only, the one way.
    fn withdraw_others(&self, fp: &str, kept: &str, by: &str) {
        for w in self.ways() {
            if w.name() != kept {
                w.withdraw(fp, by);
            }
        }
    }

    /// Offers `product`'s `version` to the machines of `scope` (`all`,
    /// `machine:<fingerprint>` or `tag:<key>=<value>`; a pinned one only when named),
    /// `when` `now` or `restart`, each the way it is reached: the machines it went to and
    /// those it didn't, with why. A machine named that doesn't take it is an error
    /// (`InvalidInput`, its name and why); one neither way reaches: nothing.
    pub fn offer(
        &self,
        product: &str,
        version: &str,
        scope: &str,
        when: &str,
        by: &str,
    ) -> io::Result<Offered> {
        if when != "now" && when != "restart" {
            return Err(invalid("when is now or restart"));
        }
        let r = self
            .open(product, version)
            .map_err(|e| invalid(e.to_string()))?;
        let named = scope.strip_prefix("machine:");
        let pinned = if named.is_some() {
            Vec::new()
        } else {
            self.pins()?
        };
        let census = self.census();
        let tag = match scope.strip_prefix("tag:") {
            Some(t) => Some(
                t.split_once('=')
                    .ok_or_else(|| invalid("a tag scope is tag:<key>=<value>"))?,
            ),
            None if scope == "all" || named.is_some() => None,
            None => {
                return Err(invalid(
                    "a scope is all, machine:<fingerprint> or tag:<key>=<value>",
                ));
            }
        };
        let chosen: Vec<&Reach> = census
            .iter()
            .filter(|(fp, _, f)| match (named, tag) {
                (Some(n), _) => fp == n,
                (None, Some((k, v))) => {
                    f.tags.get(k).map(String::as_str) == Some(v) && !pinned.contains(fp)
                }
                (None, None) => !pinned.contains(fp),
            })
            .collect();
        let token = self.new_token(&r.manifest.product, version);
        // The offer in the audit before any machine is sent it: each machine's delivery
        // has an entry of its own after it (`update.delivery`), and the link's answer
        // after that (it came first: a lab check).
        self.audit(
            by,
            "",
            "update.offer",
            json!({
                "version": version, "product": r.manifest.product, "track": r.manifest.track,
                "scope": scope, "when": when,
                "machines": chosen.iter().map(|(_, _, f)| f.name.as_str()).collect::<Vec<_>>(),
            }),
        );
        let sent = self.send_all(&chosen, &r, &token, when, by);
        let name = |fp: &str| {
            census
                .iter()
                .find(|(f, ..)| f == fp)
                .map_or_else(|| fp.to_owned(), |(_, _, x)| x.name.clone())
        };
        let mut out = Offered::default();
        for (fp, res) in &sent {
            match res {
                Ok(Via::Unanswered) => out.unanswered.push(name(fp)),
                Ok(via) => {
                    out.via.insert(name(fp), via_name(*via).to_owned());
                    out.machines.push(name(fp));
                    if *via == Via::Link
                        && !self
                            .ways()
                            .iter()
                            .any(|w| w.name() == "link" && w.connected(fp))
                    {
                        out.held.push(name(fp));
                    }
                }
                Err(why) if named.is_some() => {
                    let hint = if why.contains(" track") {
                        " (set its update.track to beta)"
                    } else {
                        ""
                    };
                    return Err(invalid(format!("{}: {why}{hint}", name(fp))));
                }
                Err(why) => out.refused.push((name(fp), why.clone())),
            }
        }
        Ok(out)
    }

    /// Starts a rollout of `product`'s `version` to `to` (`when`: `now` or `restart`;
    /// `staged`: one machine first, the rest once its install is done). The job as
    /// [`state`](Self::state) shows it.
    pub fn start(
        &self,
        product: &str,
        version: &str,
        to: Vec<String>,
        when: &str,
        staged: bool,
        by: &str,
    ) -> Result<Value, String> {
        if to.is_empty() {
            return Err("choose the machines".into());
        }
        if !matches!(when, "now" | "restart") {
            return Err("when: now or restart".into());
        }
        // One start at a time, from the check below to the job set.
        let _one = self.starting.lock_ok();
        let r = self.open(product, version).map_err(|e| e.to_string())?;
        if self
            .job
            .lock_ok()
            .as_ref()
            .is_some_and(|j| j.first.is_some())
        {
            return Err("an update is waiting for its first machine: wait, or stop it".into());
        }
        let census = self.census();
        // Each refused here with why (another carrier, the track, an install, unreachable);
        // the rest in order.
        let mut refused: Vec<SendResult> = Vec::new();
        let mut take: Vec<&Reach> = Vec::new();
        for fp in &to {
            match census.iter().find(|(f, ..)| f == fp) {
                None => refused.push((
                    fp.clone(),
                    Err(
                        "it isn't reporting on the LAN and isn't a machine of the link: try \
                         again once it is online"
                            .into(),
                    ),
                )),
                Some(x) => match self.refusal(fp, &x.2, &r) {
                    Some(why) => refused.push((fp.clone(), Err(why))),
                    None => take.push(x),
                },
            }
        }
        if take.is_empty() {
            return Err(all_refused(&refused));
        }
        let token = self.new_token(&r.manifest.product, version);
        let (first, rest) = if staged && take.len() > 1 {
            (
                vec![take[0]],
                take[1..].iter().map(|x| x.0.clone()).collect(),
            )
        } else {
            (take, Vec::new())
        };
        let sent = self.send_all(&first, &r, &token, when, by);
        let first_ok = sent.first().is_some_and(|s| s.1.is_ok());
        let mut job = Job {
            product: r.manifest.product.clone(),
            version: version.to_owned(),
            when: when.to_owned(),
            token,
            by: by.to_owned(),
            first: None,
            rest: Vec::new(),
            started_ms: now_ms(),
            state: String::new(),
            sent: refused,
        };
        job.sent.extend(sent);
        if rest.is_empty() {
            job.state = "sent".into();
        } else if first_ok {
            job.first = Some(first[0].0.clone());
            job.rest = rest;
            job.state = "first".into();
        } else {
            job.rest = rest;
            job.state = "stopped: the first machine refused it".into();
        }
        let out = job_json(&job);
        self.keep_job(Some(&job));
        *self.job.lock_ok() = Some(job);
        Ok(out)
    }

    /// The staged rollout's next step (every few seconds): the first machine done → the
    /// rest; failed or too long → stopped. How its install goes is what its way says. (The
    /// census is taken without the job locked: the status waits on it.) First, the
    /// machines sent a release with no answer are settled by what they report
    /// ([`settle_unanswered`](Self::settle_unanswered)).
    pub fn tick(&self) {
        self.settle_unanswered();
        let (first, token) = match self.job.lock_ok().as_ref() {
            Some(Job {
                first: Some(f),
                token,
                ..
            }) => (Some(f.clone()), token.clone()),
            // The rest's send cut short by a stop: sent on from where it was.
            Some(j) if j.state == SENDING => (None, j.token.clone()),
            _ => return,
        };
        let census = self.census();
        let Some(first) = first else {
            self.send_rest(&token, &census);
            return;
        };
        let (state, version) = census
            .iter()
            .find(|(f, ..)| *f == first)
            .and_then(|(_, _, x)| x.update.clone())
            .unwrap_or_default();
        let mut g = self.job.lock_ok();
        // (Stopped, or another started, meanwhile.)
        let Some(job) = g.as_mut().filter(|j| j.token == token && j.first.is_some()) else {
            return;
        };
        let limit = if job.when == "now" {
            FIRST_NOW
        } else {
            FIRST_RESTART
        };
        if version == job.version && state == "done" {
            job.first = None;
            // The rest stay listed until each is sent (kept so: a stop in the middle goes
            // on at the next start).
            job.state = SENDING.into();
            self.keep_job(Some(&*job));
            drop(g);
            self.send_rest(&token, &census);
        } else if version == job.version && matches!(state.as_str(), "failed" | "rolled_back") {
            job.first = None;
            job.state = format!(
                "stopped: the first machine {}",
                if state == "failed" {
                    "failed"
                } else {
                    "rolled back"
                }
            );
            self.keep_job(Some(&*job));
        } else if now_ms().saturating_sub(job.started_ms) > limit.as_millis() as i64 {
            job.first = None;
            job.state = "stopped: the first machine didn't finish in time".into();
            self.keep_job(Some(&*job));
        }
    }

    /// Machines sent a release on the LAN with no answer in time ([`Via::Unanswered`])
    /// settled by what they report since, either way (their `node/update`): that version
    /// downloading, installing or done counts as taken, its failure as refused; said once
    /// in the audit (`update.delivery`, `settled`), and a rollout's entry for it set so
    /// (a lab check: the offer was reported refused and the machine installed it). One not
    /// heard of within the day its pieces' token is good for stays "unanswered".
    fn settle_unanswered(&self) {
        if self.unanswered.lock_ok().is_empty() {
            return;
        }
        // (Taken without the list locked: a send may add to it meanwhile.)
        let census = self.census();
        let mut settled: Vec<(String, String, Result<Via, String>)> = Vec::new();
        self.unanswered.lock_ok().retain(|fp, (version, since)| {
            let said = census
                .iter()
                .find(|(f, ..)| f == fp)
                .and_then(|(_, _, x)| x.update.clone());
            match said {
                Some((state, v)) if v == *version && !state.is_empty() => {
                    let r = if matches!(state.as_str(), "failed" | "rolled_back") {
                        Err(format!("the machine reported {state}"))
                    } else {
                        Ok(Via::Lan)
                    };
                    settled.push((fp.clone(), version.clone(), r));
                    false
                }
                _ => since.elapsed() < TOKEN_FOR,
            }
        });
        if settled.is_empty() {
            return;
        }
        for (fp, version, r) in &settled {
            self.audit(
                "site manager",
                fp,
                "update.delivery",
                json!({
                    "version": version, "via": "lan", "settled": true,
                    "result": delivery_state(r), "why": r.as_ref().err(),
                }),
            );
        }
        let mut g = self.job.lock_ok();
        if let Some(job) = g.as_mut() {
            let mut changed = false;
            for (fp, res) in job.sent.iter_mut() {
                if !matches!(res, Ok(Via::Unanswered)) {
                    continue;
                }
                if let Some((_, _, r)) = settled
                    .iter()
                    .find(|(f, v, _)| f == fp && *v == job.version)
                {
                    *res = r.clone();
                    changed = true;
                }
            }
            if changed {
                self.keep_job(Some(&*job));
            }
        }
    }

    /// The rest of staged rollout `token` sent (as `census` reaches them), a group at a
    /// time, without the job locked (the status waits on it: else up to 10 s a machine).
    /// Each machine leaves `rest` only as its result is kept in `sent` (
    /// the job was kept "sent" with no rest before any was sent, and a stop lost them).
    fn send_rest(&self, token: &str, census: &[Reach]) {
        let Some((rest, product, version, when, by)) = self
            .job
            .lock_ok()
            .as_ref()
            .filter(|j| j.token == token)
            .map(|j| {
                (
                    j.rest.clone(),
                    j.product.clone(),
                    j.version.clone(),
                    j.when.clone(),
                    j.by.clone(),
                )
            })
        else {
            return;
        };
        let r = match self.open(&product, &version) {
            Ok(r) => r,
            // (All sent before a stop: only the state left to say.)
            Err(_) if rest.is_empty() => {
                self.rest_sent(token, Vec::new(), Some("sent"));
                return;
            }
            // The release gone meanwhile (removed, or no longer valid): the rest said,
            // the job stopped (they were never sent, and the job said "sent").
            Err(e) => {
                let why = format!("the release can't be opened: {e}");
                idn_open_protocol::log::log(&format!(
                    "site manager: the rollout of {product} {version}: {why}; the rest \
                     not sent"
                ));
                let refused = rest.iter().map(|fp| (fp.clone(), Err(why.clone())));
                self.rest_sent(
                    token,
                    refused.collect(),
                    Some("stopped: the release is gone"),
                );
                return;
            }
        };
        let reach: Vec<&Reach> = rest
            .iter()
            .filter_map(|fp| census.iter().find(|(f, ..)| f == fp))
            .collect();
        for some in reach.chunks(sends_at_once()) {
            // The site stopping: the job stays as it is, sending, for the next start.
            if self.authority.closing() {
                return;
            }
            let sent = self.send_some(some, &r, token, &when, &by);
            self.rest_sent(token, sent, None);
        }
        // (Gone from both ways since: said, not dropped.)
        let gone: Vec<SendResult> = rest
            .iter()
            .filter(|fp| !reach.iter().any(|(f, ..)| f == *fp))
            .map(|fp| (fp.clone(), Err("no longer reachable".to_owned())))
            .collect();
        // Just after a restart a LAN machine isn't listed until it reports again: left
        // waiting (the job still sending, a later tick sends it), not said gone.
        if !gone.is_empty() && self.made.elapsed() < SEEN_WAIT {
            return;
        }
        self.rest_sent(token, gone, Some("sent"));
    }

    /// Results `sent` of rollout `token` kept: each machine moved from `rest` to `sent`,
    /// and the state set to `state` if given; nothing if another rollout took its place.
    fn rest_sent(&self, token: &str, sent: Vec<SendResult>, state: Option<&str>) {
        if let Some(job) = self.job.lock_ok().as_mut()
            && job.token == token
        {
            job.rest.retain(|fp| !sent.iter().any(|(f, _)| f == fp));
            job.sent.extend(sent);
            if let Some(s) = state {
                job.state = s.into();
            }
            self.keep_job(Some(&*job));
        }
    }

    /// Stops a staged rollout before the rest are sent.
    pub fn stop(&self) {
        let mut g = self.job.lock_ok();
        if let Some(j) = g.as_mut()
            && j.first.is_some()
        {
            j.first = None;
            j.state = "stopped".into();
            self.keep_job(Some(&*j));
        }
    }

    /// The rollout under way as [`state`](Self::state)'s `job` shows it (`null`: none):
    /// without the releases' list and their signatures' checks, for what wants the job
    /// only (every site status, `GET /api/machines`).
    pub fn job(&self) -> Value {
        json!(self.job.lock_ok().as_ref().map(job_json))
    }

    /// Back to the release installed on `fp` before its current one (the machine hands the
    /// package it kept to its carrier), the way it is reached; audited. `NotFound`: neither
    /// way reaches it.
    pub fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
        let census = self.census();
        let Some(way) = census
            .iter()
            .find(|(f, ..)| f == fp)
            .and_then(|(_, ways, _)| ways.first())
        else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"));
        };
        let r = way.rollback(fp, by);
        self.audit(
            by,
            fp,
            "update.rollback",
            json!({ "via": way.name(), "error": r.as_ref().err().map(|e| e.to_string()) }),
        );
        // An offer held the other way withdrawn, as a send does: else it came when that
        // way next reached the machine, and put back what it was taken back from (bug
        // run 2026-12-08-2b-5).
        if r.is_ok() {
            self.withdraw_others(fp, way.name(), by);
        }
        r
    }

    /// The releases, the rollout under way, this machine's platform and the keys trusted.
    pub fn state(&self) -> Value {
        json!({
            "releases": self.releases(),
            "job": self.job.lock_ok().as_ref().map(job_json),
            "platform": release::platform(),
            "keys": self.store().key_count(),
        })
    }
}

fn job_json(j: &Job) -> Value {
    json!({"product": j.product, "version": j.version, "when": j.when, "state": j.state,
           "first": j.first, "waiting": j.rest,
           "sent": j.sent.iter().map(|(fp, r)| json!({
               // (No answer in time: not ok, not refused; its next report settles it.)
               "fingerprint": fp, "ok": matches!(r, Ok(Via::Lan | Via::Link)),
               "error": r.as_ref().err(),
               // Held for the link: taken by the Site Manager, not yet by the machine
               // (its `node/update` says how it goes; a refusal there comes later).
               "held": matches!(r, Ok(Via::Link)),
               "via": r.as_ref().ok().map(|v| via_name(*v)),
               "state": delivery_state(r),
           })).collect::<Vec<_>>()})
}

/// The way a release went to a machine, as the API and the audit say it (`lan`, `link`;
/// one with no answer in time went on the LAN).
fn via_name(v: Via) -> &'static str {
    match v {
        Via::Lan | Via::Unanswered => "lan",
        Via::Link => "link",
    }
}

/// How sending a release to a machine went, as the API and the audit say it.
fn delivery_state(r: &Result<Via, String>) -> &'static str {
    match r {
        Ok(Via::Lan) => "sent",
        Ok(Via::Link) => "held for the link",
        Ok(Via::Unanswered) => "unanswered",
        Err(_) => "refused",
    }
}

/// The answer when no machine chosen takes the release: their reasons, each once (one
/// machine's: its reason as is).
fn all_refused(refused: &[SendResult]) -> String {
    let mut why: Vec<&str> = Vec::new();
    for w in refused
        .iter()
        .filter_map(|(_, r)| r.as_ref().err().map(String::as_str))
    {
        if !why.contains(&w) {
            why.push(w);
        }
    }
    if why.is_empty() {
        "choose the machines".into()
    } else {
        why.join("; ")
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
        name: report.attr("name").unwrap_or("").to_owned(),
        carrier: managed_by_of(report).unwrap_or_default(),
        update: u.map(|u| {
            (
                u.attr("state").unwrap_or("").to_owned(),
                u.attr("version").unwrap_or("").to_owned(),
            )
        }),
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
            .map(|r| (r.fingerprint.clone(), facts_of_report(&r.report)))
            .collect()
    }

    fn connected(&self, fp: &str) -> bool {
        crate::reach::node_reporting(&self.authority, fp)
    }

    fn send(&self, fp: &str, r: &Release, token: &str, when: &str, _by: &str) -> Tried<()> {
        let b64 = |b: &[u8]| idn_common::text::base64(b);
        let e = Element::new("update")
            .with_attr("version", &r.manifest.version)
            .with_attr("when", when)
            .with_attr("port", &self.port.to_string())
            .with_attr("token", token)
            .with_attr("manifest", &b64(&r.manifest_bytes))
            .with_attr("signature", &b64(&r.signature));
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
mod tests {
    use super::*;

    /// A way standing in for the LAN or the link: its machines, what it was sent.
    pub(crate) struct FakeWay {
        pub(crate) name: &'static str,
        pub(crate) machines: Mutex<Vec<(String, UpdateFacts)>>,
        pub(crate) sent: Mutex<Vec<String>>,
        pub(crate) refuse: Option<String>,
        /// The machines whose held offer it was told to withdraw.
        pub(crate) withdrawn: Mutex<Vec<String>>,
        /// The machines it reaches now (`connected`).
        pub(crate) connected: Mutex<Vec<String>>,
        /// Gives no answer to a send (`Some(sent)`: whether it went out first).
        pub(crate) silent: Mutex<Option<bool>>,
    }

    impl UpdateWay for FakeWay {
        fn name(&self) -> &'static str {
            self.name
        }
        fn machines(&self) -> Vec<(String, UpdateFacts)> {
            self.machines.lock_ok().clone()
        }
        fn connected(&self, fp: &str) -> bool {
            self.connected.lock_ok().iter().any(|f| f == fp)
        }
        fn send(&self, fp: &str, _: &Release, _: &str, _: &str, _: &str) -> Tried<()> {
            if let Some(why) = &self.refuse {
                return Tried::Refused(why.clone());
            }
            if let Some(sent) = *self.silent.lock_ok() {
                return Tried::NoAnswer {
                    why: "the machine didn't answer".into(),
                    sent,
                };
            }
            self.sent.lock_ok().push(fp.to_owned());
            Tried::Taken(())
        }
        fn rollback(&self, fp: &str, _: &str) -> io::Result<()> {
            self.sent.lock_ok().push(format!("rollback {fp}"));
            Ok(())
        }
        fn withdraw(&self, fp: &str, _: &str) {
            self.withdrawn.lock_ok().push(fp.to_owned());
        }
    }

    fn fake(name: &'static str, machines: &[(&str, &str, &str)]) -> Arc<FakeWay> {
        Arc::new(FakeWay {
            name,
            machines: Mutex::new(
                machines
                    .iter()
                    .map(|(fp, n, c)| {
                        (
                            fp.to_string(),
                            UpdateFacts {
                                name: n.to_string(),
                                carrier: c.to_string(),
                                ..Default::default()
                            },
                        )
                    })
                    .collect(),
            ),
            sent: Mutex::default(),
            refuse: None,
            withdrawn: Mutex::default(),
            connected: Mutex::default(),
            silent: Mutex::default(),
        })
    }

    /// A signed release of `product` `version` kept in a manager's folder, its key trusted.
    fn with_release(dir: &Path, product: &str, version: &str) -> Arc<Updates> {
        let key = dir.join("release.key");
        let public = release::keygen(&key, None).unwrap();
        let base = product.split('@').next().unwrap_or(product);
        release::write_carrier_keys(dir, &[(base.to_owned(), public)]).unwrap();
        let pkg = dir.join("pkg.bin");
        std::fs::write(&pkg, b"package").unwrap();
        let out = dir.join("r.idnrelease");
        release::make(
            &key,
            None,
            product,
            version,
            "a test",
            &[(release::platform(), pkg)],
            &out,
        )
        .unwrap();
        let a = Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.join("authority"),
            passphrase: None,
        })
        .unwrap();
        let u = Updates::new(dir, a, test_store(dir));
        u.add_release(&out, "test").unwrap();
        u
    }

    /// A store of its own for a test's manager, in its folder (not `site.redb`, which a
    /// test may open beside it).
    fn test_store(dir: &Path) -> idn_store::Store {
        idn_store::Store::open_redb(&dir.join("updates-test.redb")).unwrap()
    }

    /// One manager over both ways (E7): a machine on both is sent it on the LAN, one on
    /// the link only there; another carrier's or a pinned one isn't; rollback goes the
    /// way the machine is reached.
    #[test]
    fn one_manager_over_both_ways() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-ways");
        let u = with_release(&dir, "example-player", "2.0.0");
        let lan = fake(
            "lan",
            &[
                ("aa", "Stage PC", "example-player"),
                ("bb", "Lobby", "other-app"),
            ],
        );
        let link = fake(
            "link",
            &[
                ("aa", "aa-link", "example-player"),
                ("cc", "Booth", "example-player"),
                ("dd", "Pinned", "example-player"),
            ],
        );
        u.set_lan(lan.clone());
        u.set_link(link.clone());
        u.set_pin("dd", true, "test").unwrap();
        let o = u
            .offer("example-player", "2.0.0", "all", "now", "test")
            .unwrap();
        assert_eq!(o.machines, ["Stage PC", "Booth"]);
        // (Booth: known to the link, not connected now. Held, and the answer says so.)
        assert_eq!(o.held, ["Booth"]);
        assert_eq!(
            o.refused,
            [(
                "Lobby".to_owned(),
                "carried by other-app, not example-player: its releases only".to_owned()
            )]
        );
        assert_eq!(*lan.sent.lock_ok(), ["aa"]);
        assert_eq!(*link.sent.lock_ok(), ["cc"]);
        // Named: another carrier's is an error with its name; a pinned one is sent it.
        let e = u
            .offer("example-player", "2.0.0", "machine:bb", "now", "test")
            .unwrap_err();
        assert!(
            e.to_string().starts_with("Lobby: carried by other-app"),
            "{e}"
        );
        let o = u
            .offer("example-player", "2.0.0", "machine:dd", "now", "test")
            .unwrap();
        assert_eq!(o.machines, ["Pinned"]);
        // Neither way: nothing.
        let o = u
            .offer("example-player", "2.0.0", "machine:ee", "now", "test")
            .unwrap();
        assert_eq!(o, Offered::default());
        u.rollback("cc", "test").unwrap();
        assert_eq!(link.sent.lock_ok().last().unwrap(), "rollback cc");
        assert_eq!(
            u.rollback("ee", "test").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    /// A machine reached both ways is offered by its link record's tag (the LAN's facts
    /// have none), and rolled back on the LAN with what the link
    /// held for it withdrawn (2b-5).
    #[test]
    fn tags_and_rollback_across_the_ways() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-tags");
        let u = with_release(&dir, "example-player", "2.0.0");
        let lan = fake("lan", &[("aa", "Stage PC", "example-player")]);
        let link = fake(
            "link",
            &[
                ("aa", "aa-link", "example-player"),
                ("cc", "Booth", "example-player"),
            ],
        );
        for (fp, f) in link.machines.lock_ok().iter_mut() {
            if fp == "aa" {
                f.tags.insert("plant".into(), "PD".into());
            }
        }
        u.set_lan(lan.clone());
        u.set_link(link.clone());
        let o = u
            .offer("example-player", "2.0.0", "tag:plant=PD", "now", "test")
            .unwrap();
        assert_eq!(o.machines, ["Stage PC"]);
        assert_eq!(*lan.sent.lock_ok(), ["aa"]);
        assert!(link.sent.lock_ok().is_empty());
        link.withdrawn.lock_ok().clear();
        u.rollback("aa", "test").unwrap();
        assert_eq!(lan.sent.lock_ok().last().unwrap(), "rollback aa");
        assert_eq!(*link.withdrawn.lock_ok(), ["aa"]);
    }

    /// The staged rollout through the same ways: the first machine, then the rest once
    /// its way says it is done; refusals said in the job.
    #[test]
    fn a_staged_rollout_over_both_ways() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-staged");
        let u = with_release(&dir, "example-player", "2.0.0");
        let lan = fake("lan", &[("aa", "Stage PC", "example-player")]);
        let link = fake(
            "link",
            &[
                ("cc", "Booth", "example-player"),
                ("bb", "Lobby", "other-app"),
            ],
        );
        u.set_lan(lan.clone());
        u.set_link(link.clone());
        let to = ["aa", "bb", "cc"].map(String::from).to_vec();
        let j = u
            .start("example-player", "2.0.0", to, "now", true, "test")
            .unwrap();
        assert_eq!(j["state"], "first");
        assert_eq!(j["first"], "aa");
        assert_eq!(j["waiting"], json!(["cc"]));
        let states: Vec<&str> = j["sent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["refused", "sent"]);
        // Not done yet: waits.
        u.tick();
        assert!(link.sent.lock_ok().is_empty());
        lan.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
        u.tick();
        assert_eq!(*link.sent.lock_ok(), ["cc"]);
        let s = u.state();
        assert_eq!(s["job"]["state"], "sent");
        assert_eq!(s["job"]["sent"][2]["state"], "held for the link");
        // Every machine refused: the reasons, each once.
        let e = u
            .start(
                "example-player",
                "2.0.0",
                vec!["bb".into()],
                "now",
                true,
                "test",
            )
            .unwrap_err();
        assert_eq!(
            e,
            "carried by other-app, not example-player: its releases only"
        );
        assert_eq!(all_refused(&[]), "choose the machines");
    }

    /// The LAN gives no answer (a lab check): a machine whose link is connected is offered
    /// it there, and the answer says which way; one with no link is "unanswered", not
    /// refused, until what it reports settles it. The offer's audit entry comes first,
    /// then one a machine with its way.
    #[test]
    fn no_answer_on_the_lan_goes_by_the_link() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-fallback");
        let u = with_release(&dir, "example-player", "2.0.0");
        let lan = fake(
            "lan",
            &[
                ("aa", "Stage PC", "example-player"),
                ("bb", "Lobby", "example-player"),
            ],
        );
        let link = fake("link", &[("aa", "aa-link", "example-player")]);
        link.connected.lock_ok().push("aa".into());
        *lan.silent.lock_ok() = Some(true);
        u.set_lan(lan.clone());
        u.set_link(link.clone());
        let audit: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::default();
        let a = audit.clone();
        u.set_audit(Arc::new(
            move |_: &str, fp: &str, action: &str, d: Value| {
                a.lock_ok().push((fp.to_owned(), action.to_owned(), d));
            },
        ));
        let o = u
            .offer("example-player", "2.0.0", "all", "now", "test")
            .unwrap();
        assert_eq!(o.machines, ["Stage PC"]);
        assert_eq!(o.via["Stage PC"], "link");
        assert!(o.held.is_empty(), "its link is connected: {:?}", o.held);
        assert_eq!(o.unanswered, ["Lobby"]);
        assert!(o.refused.is_empty(), "{:?}", o.refused);
        assert!(lan.sent.lock_ok().is_empty());
        assert_eq!(*link.sent.lock_ok(), ["aa"]);
        let entries = audit.lock_ok().clone();
        let actions: Vec<&str> = entries.iter().map(|(_, a, _)| a.as_str()).collect();
        assert_eq!(
            actions,
            ["update.offer", "update.delivery", "update.delivery"]
        );
        let of = |fp: &str| {
            entries
                .iter()
                .find(|(f, a, _)| f == fp && a == "update.delivery")
                .map(|(_, _, d)| d.clone())
                .unwrap()
        };
        assert_eq!(of("aa")["via"], "link");
        assert_eq!(of("aa")["result"], "held for the link");
        assert_eq!(of("bb")["via"], "lan");
        assert_eq!(of("bb")["result"], "unanswered");
        // Nothing reported yet: still waited for.
        u.tick();
        assert_eq!(audit.lock_ok().len(), 3);
        // Its report of the version offered settles it, once.
        lan.machines.lock_ok()[1].1.update = Some(("installing".into(), "2.0.0".into()));
        u.tick();
        let last = audit.lock_ok().last().unwrap().clone();
        assert_eq!(
            (last.0.as_str(), last.1.as_str()),
            ("bb", "update.delivery")
        );
        assert_eq!(last.2["result"], "sent");
        assert_eq!(last.2["settled"], true);
        u.tick();
        assert_eq!(audit.lock_ok().len(), 4, "settled once");
    }

    /// A machine whose carrier is installing one, or on the stable track for a beta
    /// release, is refused alike whichever way reaches it.
    #[test]
    fn refusals_are_one_rule() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-rule");
        let u = with_release(&dir, "example-player@beta", "2.1.0-Beta1");
        let r = u.open("example-player", "2.1.0-Beta1").unwrap();
        let facts = |update: Option<(&str, &str)>| UpdateFacts {
            name: "PC".into(),
            carrier: "example-player".into(),
            update: update.map(|(s, v)| (s.to_owned(), v.to_owned())),
            tags: BTreeMap::new(),
        };
        let why = u.refusal("aa", &facts(None), &r).unwrap();
        assert_eq!(
            why,
            format!(
                "a {} release, and the machine is on the {} track",
                release::BETA,
                release::STABLE
            )
        );
        let none = UpdateFacts::default();
        assert!(
            u.refusal("aa", &none, &r)
                .unwrap()
                .starts_with("no carrier registered")
        );
        let report = Element::new("idn_node_report")
            .with_attr("name", "PC")
            .with_child(
                Element::new("update")
                    .with_attr("managed_by", "example-player")
                    .with_attr("state", "installing")
                    .with_attr("version", "2.0.0"),
            );
        let f = facts_of_report(&report);
        assert_eq!(f.update, Some(("installing".into(), "2.0.0".into())));
        assert_eq!(managed_by_of(&report).as_deref(), Some("example-player"));
    }

    #[test]
    fn versions_as_names_and_pieces_by_token() {
        for v in ["0.3.0", "0.3.0-rv9", "1.0.0+build.5", "v2_beta"] {
            assert!(release::safe_version(v), "{v}");
        }
        for v in ["", "../x", "a/b", ".hidden", "a b", "x\\y"] {
            assert!(!release::safe_version(v), "{v}");
        }
        let dir = idn_common::testing::TempDir::new("idn-site-updates");
        let a = Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.join("authority"),
            passphrase: None,
        })
        .unwrap();
        let u = Updates::new(&dir, a, test_store(&dir));
        // Uploads in order only.
        u.upload_piece(0, b"abc").unwrap();
        assert!(u.upload_piece(10, b"x").is_err());
        u.upload_piece(3, b"def").unwrap();
        assert_eq!(
            std::fs::read(dir.join("releases").join("upload.part")).unwrap(),
            b"abcdef"
        );
        // Not a release: refused, and gone.
        assert!(u.upload_done("test").is_err());
        assert!(!dir.join("releases").join("upload.part").exists());
        let later = Instant::now() + Duration::from_secs(60);
        const P: &str = "example-player";
        u.tokens
            .lock_ok()
            .insert("t1".into(), (P.into(), "0.3.0".into(), later));
        u.tokens.lock_ok().insert(
            "t0".into(),
            (
                P.into(),
                "0.3.0".into(),
                Instant::now() - Duration::from_millis(1),
            ),
        );
        // No token, a wrong one, another version's, another product's, an expired one.
        for (p, v, t) in [
            (P, "0.3.0", ""),
            (P, "0.3.0", "t2"),
            (P, "0.2.0", "t1"),
            ("other-app", "0.3.0", "t1"),
            (P, "0.3.0", "t0"),
        ] {
            assert_eq!(
                u.piece(p, v, "linux-x86_64", 0, 10, t),
                Err("403 Forbidden"),
                "{p} {v} {t}"
            );
        }
        // The right token: then whether the release is here.
        assert_eq!(
            u.piece(P, "0.3.0", "linux-x86_64", 0, 10, "t1"),
            Err("404 Not Found")
        );
        // A new token drops the expired ones, the others kept.
        let t = u.new_token(P, "0.3.0");
        let tokens = u.tokens.lock_ok();
        assert!(tokens.contains_key(&t) && tokens.contains_key("t1"));
        assert!(!tokens.contains_key("t0"));
    }

    /// A staged rollout's release can't be removed while the rest wait; one gone all the
    /// same (its files taken away) stops the rollout with the rest said, where it said
    /// "sent" with them never sent.
    #[test]
    fn a_rollout_whose_release_goes() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-gone");
        let u = with_release(&dir, "example-player", "2.0.0");
        let lan = fake(
            "lan",
            &[
                ("aa", "Stage PC", "example-player"),
                ("cc", "Booth", "example-player"),
            ],
        );
        u.set_lan(lan.clone());
        let to = vec!["aa".to_owned(), "cc".to_owned()];
        let j = u
            .start("example-player", "2.0.0", to, "now", true, "test")
            .unwrap();
        assert_eq!(j["state"], "first");
        let e = u
            .remove_release("example-player", "2.0.0", "test")
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        std::fs::remove_dir_all(dir.join("releases")).unwrap();
        lan.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
        u.tick();
        let job = u.job();
        assert_eq!(job["state"], "stopped: the release is gone", "{job}");
        assert_eq!(job["sent"][1]["fingerprint"], "cc", "{job}");
        assert_eq!(job["sent"][1]["ok"], false, "{job}");
        assert_eq!(*lan.sent.lock_ok(), ["aa"]);
    }

    /// The rollout under way is kept in the store: a manager made again (a restart) goes
    /// on with it, the rest sent once the first is done (it was in memory only).
    #[test]
    fn a_rollout_goes_on_after_a_restart() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-kept");
        let made = with_release(&dir, "example-player", "2.0.0");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let lan = fake(
            "lan",
            &[
                ("aa", "Stage PC", "example-player"),
                ("cc", "Booth", "example-player"),
            ],
        );
        let u = Updates::new(&dir, made.authority.clone(), store.clone());
        u.set_lan(lan.clone());
        let to = vec!["aa".to_owned(), "cc".to_owned()];
        u.start("example-player", "2.0.0", to, "now", true, "test")
            .unwrap();
        drop(u);
        let again = Updates::new(&dir, made.authority.clone(), store);
        again.set_lan(lan.clone());
        assert_eq!(again.job()["state"], "first");
        assert_eq!(again.job()["waiting"], json!(["cc"]));
        lan.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
        again.tick();
        assert_eq!(*lan.sent.lock_ok(), ["aa", "cc"]);
        assert_eq!(again.job()["state"], "sent");
    }

    /// A rollout taken up again after a restart keeps only the life its pieces' token had
    /// left, not a fresh day each start.
    #[test]
    fn a_rollouts_token_keeps_only_the_life_it_had_left() {
        let start = 1_765_000_000_000;
        let day = TOKEN_FOR.as_millis() as i64;
        assert_eq!(
            token_left(start, start + 3_600_000),
            Some(TOKEN_FOR - Duration::from_secs(3600))
        );
        assert_eq!(token_left(start, start + day), None);
        assert_eq!(token_left(start, start + 30 * day), None, "a month on");
        assert_eq!(
            token_left(start, start - day),
            Some(TOKEN_FOR),
            "a clock set back"
        );
    }

    /// A machine pinned while a staged rollout waits on its first machine isn't sent the
    /// release once the first is done.
    #[test]
    fn a_machine_pinned_during_a_staged_rollout_is_held_back() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-pin-staged");
        let u = with_release(&dir, "example-player", "2.0.0");
        let lan = fake(
            "lan",
            &[
                ("aa", "Stage PC", "example-player"),
                ("cc", "Booth", "example-player"),
            ],
        );
        u.set_lan(lan.clone());
        let to = vec!["aa".to_owned(), "cc".to_owned()];
        u.start("example-player", "2.0.0", to, "now", true, "test")
            .unwrap();
        u.set_pin("cc", true, "test").unwrap();
        lan.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
        u.tick();
        assert_eq!(*lan.sent.lock_ok(), ["aa"]);
        assert!(u.job().to_string().contains("pinned"), "{}", u.job());
    }

    /// While the rest are sent, the kept rollout still lists each not yet sent: a stop then
    /// (the kept job as it was) goes on at the next start and sends them (
    /// it was kept "sent" with none waiting before any was sent).
    #[test]
    fn a_stop_while_the_rest_are_sent_goes_on_after_a_restart() {
        /// A LAN way that notes the kept rollout as the rest's first send starts.
        struct Peek {
            way: Arc<FakeWay>,
            store: idn_store::Store,
            kept: Mutex<Option<Vec<u8>>>,
        }
        impl UpdateWay for Peek {
            fn name(&self) -> &'static str {
                self.way.name()
            }
            fn machines(&self) -> Vec<(String, UpdateFacts)> {
                self.way.machines()
            }
            fn connected(&self, fp: &str) -> bool {
                self.way.connected(fp)
            }
            fn send(&self, fp: &str, r: &Release, t: &str, w: &str, b: &str) -> Tried<()> {
                if fp != "aa" {
                    let job = self.store.read(|x| x.get(JOB, "job")).unwrap();
                    let mut kept = self.kept.lock_ok();
                    if kept.is_none() {
                        *kept = job;
                    }
                }
                self.way.send(fp, r, t, w, b)
            }
            fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
                self.way.rollback(fp, by)
            }
        }
        let dir = idn_common::testing::TempDir::new("idn-site-updates-cut-short");
        let u = with_release(&dir, "example-player", "2.0.0");
        let machines = [
            ("aa", "Stage PC", "example-player"),
            ("cc", "Booth", "example-player"),
        ];
        let lan = Arc::new(Peek {
            way: fake("lan", &machines),
            store: u.store.clone(),
            kept: Mutex::default(),
        });
        u.set_lan(lan.clone());
        let to = vec!["aa".to_owned(), "cc".to_owned()];
        u.start("example-player", "2.0.0", to, "now", true, "test")
            .unwrap();
        lan.way.machines.lock_ok()[0].1.update = Some(("done".into(), "2.0.0".into()));
        u.tick();
        assert_eq!(u.job()["state"], "sent");
        // What a stop in the middle of the send would have left kept.
        let kept = lan
            .kept
            .lock_ok()
            .take()
            .expect("the store read as cc was sent");
        let job: Job = serde_json::from_slice(&kept).unwrap();
        assert_eq!(job.rest, ["cc"], "cc still waiting while it is sent");
        assert_eq!(job.state, SENDING);
        u.store
            .write(|w| w.insert(JOB, "job", kept.as_slice()))
            .unwrap();
        let again = Updates::new(&dir, u.authority.clone(), u.store.clone());
        let lan = fake("lan", &machines);
        again.set_lan(lan.clone());
        assert_eq!(again.job()["waiting"], json!(["cc"]));
        again.tick();
        assert_eq!(
            *lan.sent.lock_ok(),
            ["cc"],
            "the rest sent after the restart"
        );
        assert_eq!(again.job()["state"], "sent");
        assert_eq!(again.job()["waiting"], json!([]));
    }

    /// A rollout taken up after a restart waits for a machine of its rest that hasn't
    /// reported yet (the LAN lists one once it reports) and sends it then: it was said "no
    /// longer reachable" at the first tick.
    #[test]
    fn a_rollout_after_a_restart_waits_for_machines_not_listed_yet() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-not-listed");
        let u = with_release(&dir, "example-player", "2.0.0");
        let lan = fake(
            "lan",
            &[
                ("aa", "Stage PC", "example-player"),
                ("cc", "Booth", "example-player"),
            ],
        );
        u.set_lan(lan);
        let to = vec!["aa".to_owned(), "cc".to_owned()];
        u.start("example-player", "2.0.0", to, "now", true, "test")
            .unwrap();
        // What a stop while the rest were sent leaves kept: cc still waiting.
        {
            let mut g = u.job.lock_ok();
            let j = g.as_mut().unwrap();
            j.first = None;
            j.state = SENDING.into();
            u.keep_job(Some(&*j));
        }
        let again = Updates::new(&dir, u.authority.clone(), u.store.clone());
        // Only aa has reported since the restart.
        let lan = fake("lan", &[("aa", "Stage PC", "example-player")]);
        again.set_lan(lan.clone());
        again.tick();
        assert!(lan.sent.lock_ok().is_empty());
        assert_eq!(again.job()["state"], SENDING);
        assert_eq!(again.job()["waiting"], json!(["cc"]));
        lan.machines.lock_ok().push((
            "cc".to_owned(),
            UpdateFacts {
                name: "Booth".into(),
                carrier: "example-player".into(),
                ..Default::default()
            },
        ));
        again.tick();
        assert_eq!(*lan.sent.lock_ok(), ["cc"]);
        assert_eq!(again.job()["state"], "sent");
        assert_eq!(again.job()["waiting"], json!([]));
    }

    /// The pins live in the site's store: the file a Site Manager
    /// from before kept is moved in once and removed, a pin lands in the store, a restart
    /// reads it back; a file that can't be read stays an error, left in place.
    #[test]
    fn the_pins_move_into_the_store() {
        let dir = idn_common::testing::TempDir::new("idn-site-updates-pins");
        let a = Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.join("authority"),
            passphrase: None,
        })
        .unwrap();
        std::fs::write(dir.join(PINS), br#"{"pinned": ["dd"]}"#).unwrap();
        let open = || idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        {
            let u = Updates::new(&dir, a.clone(), open());
            assert!(!dir.join(PINS).exists(), "moved, the file gone");
            assert_eq!(u.pins().unwrap(), ["dd"]);
            u.set_link(fake("link", &[("ee", "Booth", "example-player")]));
            u.set_pin("ee", true, "test").unwrap();
            u.set_pin("dd", false, "test").unwrap();
            assert!(!dir.join(PINS).exists(), "never a file again");
        }
        let u = Updates::new(&dir, a.clone(), open());
        assert_eq!(u.pins().unwrap(), ["ee"], "read back after a restart");
        drop(u);
        // A damaged file where the store has none: an error, left in place.
        let other = idn_common::testing::TempDir::new("idn-site-updates-pins-bad");
        std::fs::write(other.join(PINS), b"{not json").unwrap();
        let u = Updates::new(&other, a, test_store(&other));
        let e = u.pins().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(other.join(PINS).exists());
        // Mended, it moves in at the next look.
        std::fs::write(other.join(PINS), br#"{"pinned": ["ff"]}"#).unwrap();
        assert_eq!(u.pins().unwrap(), ["ff"]);
        assert!(!other.join(PINS).exists());
    }
}
