//! Updates from the Site Manager (G10, idn-site-manager.md §SM.9): **one** update manager
//! (E7, 2026-12-08) for both ways a machine is reached.
//!
//! It keeps the releases of the applications carrying IDN (`releases/`, each checked as it
//! comes against IDN's release keys and the carriers' keys, [`release::site_keys`]), the
//! machines pinned to what they run (`updates.json`), the staged rollout, and decides for
//! every machine alike: carried by the release's application, on a track that takes it,
//! no install under way. Each machine is then sent the release the way it is reached
//! ([`UpdateWay`]): on the LAN trust connection when it reports its update state there
//! ([`LanWay`]), else over the link, held until it connects (the link's `LinkWay`). Both
//! HTTP APIs (`/api/v1/release…`, `/api/v1/update`, `/api/releases`, `/api/updates`,
//! `/api/machines/{fp}/rollback|pin`) and a host call this one manager.

use idn_common::sync::LockOk as _;
use idn_open_protocol::release::{self, Release};
use idn_open_protocol::trust::Authority;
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
/// How long a LAN machine may fetch the pieces with an update's token: a day ("at the
/// next restart" fetches now).
const TOKEN_FOR: Duration = Duration::from_secs(24 * 3600);
/// The file in the Site Manager's folder listing the pinned machines (`{"pinned": [fp]}`).
const PINS: &str = "updates.json";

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
    /// Its tags (the link's record; none on the LAN).
    pub tags: BTreeMap<String, String>,
}

/// One way releases reach machines (§SM.9.3): the LAN trust connection or the link.
pub trait UpdateWay: Send + Sync {
    /// `lan` or `link`.
    fn name(&self) -> &'static str;
    /// The machines this way reaches for updates now, each with what it knows of it.
    fn machines(&self) -> Vec<(String, UpdateFacts)>;
    /// Sends release `r` to machine `fp` (`when`: `now` or `restart`): on the LAN with
    /// `token` for its pieces, on the link held until it connects.
    fn send(&self, fp: &str, r: &Release, token: &str, when: &str, by: &str) -> Result<(), String>;
    /// Asks machine `fp` to go back to the release it ran before.
    fn rollback(&self, fp: &str, by: &str) -> io::Result<()>;
    /// Anything still held for machine `fp` withdrawn (it was pinned).
    fn withdraw(&self, _fp: &str, _by: &str) {}
}

/// How a machine was sent a release: on the LAN trust connection (it took it), or held
/// for the link until it connects (its `node/update` says how it goes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    Lan,
    Link,
}

/// A machine and how sending it an update went (`Err`: why not).
pub(crate) type SendResult = (String, Result<Via, String>);

/// What an update offer reached: the machines it went to (their names), and those of its
/// scope it didn't, with why (`(machine, why)`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Offered {
    /// The machines it went to, by name.
    pub machines: Vec<String>,
    /// The machines of its scope it didn't go to: (name, why).
    pub refused: Vec<(String, String)>,
}

/// A rollout under way.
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
    started: Instant,
    state: String,
    /// Each machine sent to, and whether it took it.
    sent: Vec<SendResult>,
}

/// A machine as the manager sees it: its fingerprint, the way that reaches it, and what
/// that way knows of it.
type Reach = (String, Arc<dyn UpdateWay>, UpdateFacts);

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
    /// [`release::CARRIER_KEYS`], the pins in [`PINS`].
    dir: PathBuf,
    authority: Authority,
    /// The site's one store: the folder's files sent at once after a change here.
    store: Option<idn_store::Store>,
    /// Tokens for the LAN's pieces: the product and version they open, until when.
    tokens: Mutex<HashMap<String, (String, String, Instant)>>,
    job: Mutex<Option<Job>>,
    lan: RwLock<Option<Arc<dyn UpdateWay>>>,
    link: RwLock<Option<Arc<dyn UpdateWay>>>,
    audit: RwLock<Option<Audit>>,
    /// One pin change at a time (read and written as one).
    pins_lock: Mutex<()>,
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
    /// store `store` (the folder's files sent after a change; `None`: nothing sent).
    pub fn new(dir: &Path, authority: Authority, store: Option<idn_store::Store>) -> Arc<Updates> {
        Arc::new(Updates {
            dir: dir.to_owned(),
            authority,
            store,
            tokens: Mutex::default(),
            job: Mutex::default(),
            lan: RwLock::default(),
            link: RwLock::default(),
            audit: RwLock::default(),
            pins_lock: Mutex::default(),
        })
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
        if let Some(s) = &self.store
            && let Err(e) = s.files_sync(&self.dir)
        {
            idn_open_protocol::log::log(&format!("site manager: store: files: {e}"));
        }
    }

    /// The releases kept.
    pub(crate) fn store(&self) -> release::Store {
        release_store(&self.dir)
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

    /// Removes `product`'s `version`; `false`: none kept.
    pub fn remove_release(&self, product: &str, version: &str, by: &str) -> io::Result<bool> {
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

    /// The pinned machines; an error when the file is there but can't be read (left in
    /// place: an offer to a tag or every machine then waits, rather than reaching the
    /// machines held back, and no pin is written over the others; bug review 3).
    pub fn pins(&self) -> io::Result<Vec<String>> {
        let path = self.dir.join(PINS);
        let b = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let v = serde_json::from_slice::<Value>(&b).map_err(|e| {
            idn_common::err::invalid_data(format_args!("{}: can't be read: {e}", path.display()))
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
            idn_common::fsutil::write_atomic(
                &self.dir.join(PINS),
                &serde_json::to_vec_pretty(&json!({ "pinned": p })).unwrap_or_default(),
            )?;
        }
        self.changed();
        self.audit(by, fp, "update.pin", json!({ "pinned": on }));
        if on {
            // An offer held for it from before the pin isn't installed when it connects.
            for w in self.ways() {
                w.withdraw(fp, by);
            }
        }
        Ok(())
    }

    // ---- which machine, which way

    /// Every machine an update reaches, once, by the site's one presence list
    /// ([`crate::reach::presence_of`], E9) and its one rule for an update's way
    /// ([`crate::reach::Purpose::Update`]): the trust connection when its Node reports its
    /// update state there, else the link, held until it connects. What is known of it is
    /// that way's; its tags the link record's (a LAN machine with one is offered by tag
    /// too).
    fn census(&self) -> Vec<Reach> {
        use crate::reach::{LinkSeen, Purpose, TrustSeen, Way};
        let get = |w: &RwLock<Option<Arc<dyn UpdateWay>>>| {
            w.read().unwrap_or_else(|e| e.into_inner()).clone()
        };
        let (lan, link) = (get(&self.lan), get(&self.link));
        let facts_of = |w: &Option<Arc<dyn UpdateWay>>| w.as_ref().map(|w| w.machines()).unwrap_or_default();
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
        // update waits there.)
        let seen: Vec<LinkSeen> = link_facts
            .iter()
            .map(|(fp, f)| LinkSeen {
                fingerprint: fp.clone(),
                name: f.name.clone(),
                tags: f.tags.clone(),
                online: false,
                revoked: false,
            })
            .collect();
        let find = |facts: &[(String, UpdateFacts)], fp: &str| {
            facts.iter().find(|(f, _)| f == fp).map(|(_, x)| x.clone())
        };
        crate::reach::presence_of(&trust, &seen)
            .into_iter()
            .filter_map(|r| {
                let (way, mut facts) = match r.way_for(Purpose::Update)? {
                    Way::Trust => (lan.clone()?, find(&lan_facts[..], &r.fingerprint)?),
                    Way::Link => (link.clone()?, find(&link_facts[..], &r.fingerprint)?),
                };
                if facts.tags.is_empty() {
                    facts.tags = r.tags.clone();
                }
                if facts.name.is_empty() {
                    facts.name = r.fingerprint.clone();
                }
                Some((r.fingerprint, way, facts))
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

    /// Sends `r` to each of `to` (each checked first), all at once; their results in
    /// order.
    fn send_all(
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
                .map(|(fp, way, facts)| {
                    let t = s.spawn(move || {
                        if let Some(why) = self.refusal(fp, facts, r) {
                            return Err(why);
                        }
                        way.send(fp, r, token, when, by)?;
                        // The newest offer only, the one way: anything held for it the
                        // other way withdrawn (lab N36: sent on the LAN, nothing held for
                        // the link).
                        for w in self.ways() {
                            if w.name() != way.name() {
                                w.withdraw(fp, by);
                            }
                        }
                        Ok(if way.name() == "lan" {
                            Via::Lan
                        } else {
                            Via::Link
                        })
                    });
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
                Ok(_) => out.machines.push(name(fp)),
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
        self.audit(
            by,
            "",
            "update.offer",
            json!({
                "version": version, "product": r.manifest.product, "track": r.manifest.track,
                "scope": scope, "when": when, "machines": out.machines,
                "refused": out.refused.iter().map(|(m, why)| json!({"machine": m, "why": why})).collect::<Vec<_>>(),
            }),
        );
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
            started: Instant::now(),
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
        *self.job.lock_ok() = Some(job);
        Ok(out)
    }

    /// The staged rollout's next step (every few seconds): the first machine done → the
    /// rest; failed or too long → stopped. How its install goes is what its way says.
    pub fn tick(&self) {
        let mut g = self.job.lock_ok();
        let Some(job) = g.as_mut() else { return };
        let Some(first) = job.first.clone() else {
            return;
        };
        let census = self.census();
        let (state, version) = census
            .iter()
            .find(|(f, ..)| *f == first)
            .and_then(|(_, _, x)| x.update.clone())
            .unwrap_or_default();
        let limit = if job.when == "now" {
            FIRST_NOW
        } else {
            FIRST_RESTART
        };
        if version == job.version && state == "done" {
            job.first = None;
            job.state = "sent".into();
            let rest = std::mem::take(&mut job.rest);
            let (product, version, token, when, by) = (
                job.product.clone(),
                job.version.clone(),
                job.token.clone(),
                job.when.clone(),
                job.by.clone(),
            );
            // Sent without the job locked (the status waits on it: else up to 10 s a
            // machine, one after another).
            drop(g);
            let Ok(r) = self.open(&product, &version) else {
                return;
            };
            let reach: Vec<&Reach> = rest
                .iter()
                .filter_map(|fp| census.iter().find(|(f, ..)| f == fp))
                .collect();
            let mut sent = self.send_all(&reach, &r, &token, &when, &by);
            // (Gone from both ways since: said, not dropped.)
            sent.extend(
                rest.iter()
                    .filter(|fp| !reach.iter().any(|(f, ..)| f == *fp))
                    .map(|fp| (fp.clone(), Err("no longer reachable".to_owned()))),
            );
            if let Some(job) = self.job.lock_ok().as_mut()
                && job.token == token
            {
                job.sent.extend(sent);
            }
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
        } else if job.started.elapsed() > limit {
            job.first = None;
            job.state = "stopped: the first machine didn't finish in time".into();
        }
    }

    /// Stops a staged rollout before the rest are sent.
    pub fn stop(&self) {
        if let Some(j) = self.job.lock_ok().as_mut()
            && j.first.is_some()
        {
            j.first = None;
            j.state = "stopped".into();
        }
    }

    /// Back to the release installed on `fp` before its current one (the machine hands the
    /// package it kept to its carrier), the way it is reached; audited. `NotFound`: neither
    /// way reaches it.
    pub fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
        let census = self.census();
        let Some((_, way, _)) = census.iter().find(|(f, ..)| f == fp) else {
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
            for w in self.ways() {
                if w.name() != way.name() {
                    w.withdraw(fp, by);
                }
            }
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
               "fingerprint": fp, "ok": r.is_ok(), "error": r.as_ref().err(),
               // Held for the link: taken by the Site Manager, not yet by the machine
               // (its `node/update` says how it goes; a refusal there comes later).
               "held": matches!(r, Ok(Via::Link)),
               "state": match r {
                   Ok(Via::Lan) => "sent",
                   Ok(Via::Link) => "held for the link",
                   Err(_) => "refused",
               },
           })).collect::<Vec<_>>()})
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
        self.authority
            .node_reports()
            .into_iter()
            .filter(|r| r.report.child("update").is_some())
            .map(|r| (r.fingerprint.clone(), facts_of_report(&r.report)))
            .collect()
    }

    fn send(
        &self,
        fp: &str,
        r: &Release,
        token: &str,
        when: &str,
        _by: &str,
    ) -> Result<(), String> {
        let b64 = |b: &[u8]| idn_common::text::base64(b);
        let e = Element::new("update")
            .with_attr("version", &r.manifest.version)
            .with_attr("when", when)
            .with_attr("port", &self.port.to_string())
            .with_attr("token", token)
            .with_attr("manifest", &b64(&r.manifest_bytes))
            .with_attr("signature", &b64(&r.signature));
        answer(self.authority.update_node(fp, e, Duration::from_secs(10)))
    }

    fn rollback(&self, fp: &str, _by: &str) -> io::Result<()> {
        // (Not reached, no answer in time: as the trust connection said, for the APIs'
        // 503/504; refused by the machine: the request's, a 400.)
        let reply = self
            .authority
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
    }

    impl UpdateWay for FakeWay {
        fn name(&self) -> &'static str {
            self.name
        }
        fn machines(&self) -> Vec<(String, UpdateFacts)> {
            self.machines.lock_ok().clone()
        }
        fn send(&self, fp: &str, _: &Release, _: &str, _: &str, _: &str) -> Result<(), String> {
            if let Some(why) = &self.refuse {
                return Err(why.clone());
            }
            self.sent.lock_ok().push(fp.to_owned());
            Ok(())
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
        let a = Authority::open(idn_open_protocol::trust::AuthorityConfig {
            state_dir: dir.join("authority"),
            passphrase: None,
        })
        .unwrap();
        let u = Updates::new(dir, a, None);
        u.add_release(&out, "test").unwrap();
        u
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
    /// have none: bug run 2026-12-08-2b-4), and rolled back on the LAN with what the link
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
        let a = Authority::open(idn_open_protocol::trust::AuthorityConfig {
            state_dir: dir.join("authority"),
            passphrase: None,
        })
        .unwrap();
        let u = Updates::new(&dir, a, None);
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
}
