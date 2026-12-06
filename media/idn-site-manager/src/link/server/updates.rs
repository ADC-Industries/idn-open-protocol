//! Updates of the machines (idn-site-manager.md §SM.9): signed releases of the applications
//! carrying IDN kept on the volume (`releases/<product>/<version>.idnrelease`, each checked
//! as it comes against IDN's release keys and its product's carrier keys:
//! `IDN_RELEASE_KEYS` and those set through the API, [`release::CARRIER_KEYS`]), offered
//! to one machine, a tag or every machine that the release's application carries and
//! whose update track takes it (the command `idn.update.offer`, held and claimed like any
//! command, for a day; the offer kept in [`OFFERS`]), the pieces each machine fetches over
//! its link (`idn.update.piece`, answered here only for the release offered to that
//! machine), rollback by hand (`idn.update.rollback`: the machine's earlier release), and
//! machines pinned to what they run.

use super::*;
use idn_open_protocol::release::{self, Release};

/// The longest piece a machine is sent.
const PIECE: usize = 1 << 20;
/// How long an offer waits for a machine that isn't connected.
const OFFER_FOR_MS: i64 = 24 * 3600 * 1000;
/// How long after its offer a machine may fetch the release's pieces: the offer's wait,
/// and a day for the download.
const PIECES_FOR_MS: i64 = OFFER_FOR_MS + 24 * 3600 * 1000;
/// The file on the volume that keeps the release last offered to each machine
/// (`{"<fingerprint>": {"product", "version", "until_ms"}}`): its pieces are served to
/// that machine only, until then.
const OFFERS: &str = "update-offers.json";

use idn_common::err::invalid_input as invalid;

/// The lock a Site Manager's pin changes take, one for each volume: Site Managers in one
/// process (an application's tenants, idn-site-manager-tenants.md) never wait on each
/// other's, and two can't share a volume (its database is opened by one only).
fn pins_lock(data_dir: &std::path::Path) -> Arc<std::sync::Mutex<()>> {
    static LOCKS: std::sync::Mutex<BTreeMap<std::path::PathBuf, Arc<std::sync::Mutex<()>>>> =
        std::sync::Mutex::new(BTreeMap::new());
    LOCKS
        .lock_ok()
        .entry(data_dir.to_owned())
        .or_default()
        .clone()
}

/// The carrier a machine's hello (or its `node/carrier` value) names: its releases'
/// product, as the rules take one ([`release::valid_product`]); anything else: none.
pub(crate) fn carrier_of(v: &serde_json::Value) -> String {
    v.get("carrier")
        .or_else(|| v.get("product"))
        .and_then(|c| c.as_str())
        .filter(|c| release::valid_product(c))
        .unwrap_or("")
        .to_owned()
}

/// What an upload of a release is written to while it comes (`release-upload-<hex>.part`
/// in the data folder), until the release store takes it.
pub(crate) fn release_part_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(format!(
        "release-upload-{}.part",
        idn_open_protocol::random::token_hex(8)
    ))
}

/// Removes the uploads a stop or a crash left half written (at the start: none is coming
/// in then).
pub(super) fn sweep_release_parts(data_dir: &std::path::Path) {
    let Ok(dir) = std::fs::read_dir(data_dir) else {
        return;
    };
    for e in dir.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("release-upload-")
            && name.ends_with(".part")
            && e.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

impl SiteManager {
    /// The releases kept (`releases/`), each checked against its product's
    /// carrier keys ([`release::site_keys`]) whenever it is opened; at most
    /// [`release::release_max_size`] each; pieces of at most [`PIECE`].
    fn release_store(&self) -> release::Store {
        release::Store::new(self.0.cfg.data_dir.join("releases"))
            .with_product_keys(release::site_keys(&self.0.cfg.data_dir))
            .max_size(release::release_max_size())
            .max_piece(PIECE)
    }

    /// The carrying applications' release keys set through the API, each with the product
    /// it signs for: `(product, hex key)`, besides IDN's own and `IDN_RELEASE_KEYS`.
    pub fn release_keys(&self) -> io::Result<Vec<(String, String)>> {
        Ok(release::read_carrier_keys(&self.0.cfg.data_dir)?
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
                    return Err(invalid(format!(
                        "product {p:?}: 1 to 40 of a-z, 0-9 and -"
                    )));
                }
                let k = release::parse_key(k).ok_or_else(|| {
                    invalid(format!("{k:?} isn't a release key's public half (64 hex digits)"))
                })?;
                Ok((p.clone(), k))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let was = self.release_keys().unwrap_or_default();
        release::write_carrier_keys(&self.0.cfg.data_dir, &parsed)?;
        self.files_changed();
        let now = self.release_keys().unwrap_or_default();
        self.audit(
            by,
            "",
            "release.keys",
            serde_json::json!({ "from": was, "to": now }),
        );
        Ok(())
    }

    fn release(&self, product: &str, version: &str) -> io::Result<Release> {
        self.release_store().open(product, version)
    }

    /// A machine's values: its carrier kept when `node/carrier` says another (the record
    /// then offers it that application's releases).
    pub(super) fn note_carrier(&self, fp: &str, payload: &[u8]) {
        let Ok(vals) = serde_json::from_slice::<Vec<idn_link::Value>>(payload) else {
            return;
        };
        let Some(v) = vals.iter().rev().find(|v| v.name == "node/carrier") else {
            return;
        };
        let carrier = carrier_of(&v.value);
        if self.machine(fp).is_some_and(|m| m.carrier != carrier)
            && let Err(e) = self.update_machine(fp, |m| m.carrier = carrier)
        {
            idn_open_protocol::log::log(&format!("site manager: a machine's carrier: {e}"));
        }
    }

    /// Takes a release file (uploaded to `path`): kept if it is signed by IDN's key or its
    /// product's carrier key (else removed, `InvalidInput` with why). Its manifest.
    pub fn add_release(&self, path: &std::path::Path, by: &str) -> io::Result<serde_json::Value> {
        let m = self.release_store().add(path);
        // Kept or refused (and removed), the volume's files changed.
        self.files_changed();
        let m = m?;
        self.audit(
            by,
            "",
            "release.add",
            serde_json::json!({ "version": m.version, "product": m.product }),
        );
        Ok(m.to_json())
    }

    /// The releases kept, by product, newest version first.
    pub fn releases(&self) -> Vec<serde_json::Value> {
        self.release_store()
            .list()
            .into_iter()
            .map(|r| {
                let m = r.manifest;
                serde_json::json!({
                    "version": m.version, "notes": m.notes, "created": m.created,
                    "product": m.product, "track": m.track,
                    "platforms": m.packages.iter().map(|p| serde_json::json!({
                        "platform": p.platform, "name": p.name, "size": p.size,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    /// Removes `product`'s `version` release kept here.
    pub fn remove_release(&self, product: &str, version: &str, by: &str) -> io::Result<bool> {
        let gone = self.release_store().remove(product, version)?;
        if gone {
            self.files_changed();
            self.audit(
                by,
                "",
                "release.remove",
                serde_json::json!({ "product": product, "version": version }),
            );
        }
        Ok(gone)
    }

    /// Machine `fp`'s `idn.update.piece` `{"product", "version", "platform", "offset",
    /// "len"}`: those bytes of its package, only for the release last offered to that
    /// machine (within [`PIECES_FOR_MS`] of the offer) and of the product its record says
    /// carries it (parity with the LAN path's token).
    pub(super) fn update_piece(&self, fp: &str, it: &Item) -> (u8, Vec<u8>) {
        let ask: serde_json::Value = serde_json::from_slice(&it.payload).unwrap_or_default();
        let product = ask["product"].as_str().unwrap_or("");
        let version = ask["version"].as_str().unwrap_or("");
        let platform = ask["platform"].as_str().unwrap_or("");
        let offset = ask["offset"].as_u64().unwrap_or(0);
        let len = ask["len"].as_u64().unwrap_or(PIECE as u64) as usize;
        if let Err(why) = self.may_fetch(fp, product, version) {
            return (wire::ST_ERROR, why.into_bytes());
        }
        match self.release_store().piece(product, version, platform, offset, len) {
            Ok(b) => (wire::ST_OK, b),
            Err(e) => (wire::ST_ERROR, e.to_string().into_bytes()),
        }
    }

    /// Whether machine `fp` may fetch `product`'s `version`: offered to it (and not
    /// expired, cancelled or replaced) and its carrier that product.
    fn may_fetch(&self, fp: &str, product: &str, version: &str) -> Result<(), String> {
        let carrier = self.machine(fp).map(|m| m.carrier).unwrap_or_default();
        if carrier.is_empty() || carrier != product {
            return Err(format!(
                "not offered: this machine is carried by {}",
                if carrier.is_empty() { "none" } else { carrier.as_str() }
            ));
        }
        let offers = self.offers().unwrap_or_default();
        let o = &offers[fp];
        let offered = o["product"].as_str() == Some(product)
            && o["version"].as_str() == Some(version)
            && o["until_ms"].as_i64().is_some_and(|u| wire::now_ms() < u);
        if offered {
            Ok(())
        } else {
            Err(format!("{product} {version} isn't offered to this machine"))
        }
    }

    /// The releases offered, by machine ([`OFFERS`]); none when there is no file.
    fn offers(&self) -> io::Result<serde_json::Value> {
        match std::fs::read(self.0.cfg.data_dir.join(OFFERS)) {
            Ok(b) => serde_json::from_slice(&b).map_err(idn_common::err::invalid_data),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(serde_json::json!({})),
            Err(e) => Err(e),
        }
    }

    /// Machine `fp`'s offer set to `product`'s `version` (`None`: none, its pieces no
    /// longer served); expired ones dropped.
    fn set_offer(&self, fp: &str, offer: Option<(&str, &str)>) {
        let changing = pins_lock(&self.0.cfg.data_dir);
        let _changing = changing.lock_ok();
        let mut all = match self.offers() {
            Ok(v) if v.is_object() => v,
            _ => serde_json::json!({}),
        };
        let now = wire::now_ms();
        if let Some(m) = all.as_object_mut() {
            m.retain(|_, o| o["until_ms"].as_i64().is_some_and(|u| now < u));
            match offer {
                Some((product, version)) => {
                    m.insert(
                        fp.to_owned(),
                        serde_json::json!({
                            "product": product, "version": version,
                            "until_ms": now + PIECES_FOR_MS,
                        }),
                    );
                }
                None => {
                    m.remove(fp);
                }
            }
        }
        if let Err(e) = idn_common::fsutil::write_atomic(
            &self.0.cfg.data_dir.join(OFFERS),
            &serde_json::to_vec_pretty(&all).unwrap_or_default(),
        ) {
            idn_open_protocol::log::log(&format!("site manager: the update offers: {e}"));
        }
    }

    /// The pinned machines; an error when the file is there but can't be read (left in
    /// place: an offer to a tag or every machine then waits, rather than reaching the
    /// machines held back, and no pin is written over the others; bug review 3).
    fn pinned(&self) -> io::Result<Vec<String>> {
        let path = self.0.cfg.data_dir.join("updates.json");
        let b = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let v = serde_json::from_slice::<serde_json::Value>(&b).map_err(|e| {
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

    /// Machines kept on what they run (offers to a tag or every machine skip them).
    /// (An unreadable pins file is said, not shown as none pinned.)
    pub fn update_pins(&self) -> io::Result<Vec<String>> {
        self.pinned()
    }

    /// Pins a machine (`true`) or lets it be updated again.
    pub fn set_pin(&self, fp: &str, on: bool, by: &str) -> io::Result<()> {
        // (Read and written as one: two pins at once lost one.)
        {
            let changing = pins_lock(&self.0.cfg.data_dir);
            let _changing = changing.lock_ok();
            let mut p = self.pinned()?;
            // A machine the site doesn't know isn't pinned (one already on the list can
            // still be let go).
            if self.machine(fp).is_none() && (on || !p.iter().any(|x| x == fp)) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"));
            }
            p.retain(|x| x != fp);
            if on {
                p.push(fp.to_owned());
            }
            idn_common::fsutil::write_atomic(
                &self.0.cfg.data_dir.join("updates.json"),
                &serde_json::to_vec_pretty(&serde_json::json!({ "pinned": p }))
                    .unwrap_or_default(),
            )?;
        }
        // (The lock let go first: dropping the offer takes it too.)
        self.files_changed();
        self.audit(by, fp, "update.pin", serde_json::json!({ "pinned": on }));
        if on {
            // An offer held for it from before the pin isn't installed when it connects.
            self.cancel_updates_for(fp, by);
            self.set_offer(fp, None);
        }
        Ok(())
    }

    /// The machines a scope names: `all`, `machine:<fingerprint>` or `tag:<key>=<value>`
    /// (not revoked; a pinned one only when named itself).
    fn scope_machines(&self, scope: &str) -> io::Result<Vec<Machine>> {
        // (Only `all` and tag offers skip pinned machines: one named needs no pin list.)
        let pinned = if scope.starts_with("machine:") {
            Vec::new()
        } else {
            self.pinned()?
        };
        let all: Vec<Machine> = self
            .machines()?
            .into_iter()
            .filter(|m| !m.revoked)
            .collect();
        Ok(if let Some(fp) = scope.strip_prefix("machine:") {
            all.into_iter().filter(|m| m.fingerprint == fp).collect()
        } else if let Some(tag) = scope.strip_prefix("tag:") {
            let (k, v) = tag
                .split_once('=')
                .ok_or_else(|| invalid("a tag scope is tag:<key>=<value>"))?;
            all.into_iter()
                .filter(|m| m.tags.get(k).map(String::as_str) == Some(v))
                .filter(|m| !pinned.contains(&m.fingerprint))
                .collect()
        } else if scope == "all" {
            all.into_iter()
                .filter(|m| !pinned.contains(&m.fingerprint))
                .collect()
        } else {
            return Err(invalid(
                "a scope is all, machine:<fingerprint> or tag:<key>=<value>",
            ));
        })
    }

    /// Holds a command of the Site Manager's own for a machine (no response topic: its
    /// answer goes to the audit).
    fn hold_own(&self, m: &Machine, kind: &str, payload: Vec<u8>, for_ms: i64) {
        let held = broker_side::Held::own(
            m,
            &Item::new(wire::OP_REQUEST, kind, payload),
            wire::now_ms() + for_ms,
        );
        let me = self.clone();
        let m_name = m.name.clone();
        // (On its own runtime: a caller may be a thread of the panel's rollout.)
        self.0.rt.spawn(async move {
            let h = held.clone();
            let m2 = me.clone();
            match tokio::task::spawn_blocking(move || m2.hold_command_pub(&h)).await {
                Ok(Ok(())) => me.run_held_pub(held).await,
                // (Not held: said in the log, not dropped without a word.)
                r => idn_open_protocol::log::log(&format!(
                    "site manager: an update command for {} couldn't be held: {}",
                    m_name,
                    match r {
                        Ok(Err(e)) => e.to_string(),
                        Err(e) => e.to_string(),
                        Ok(Ok(())) => String::new(),
                    }
                )),
            }
        });
    }

    /// Offers `product`'s `version` to the machines of `scope` that its application carries
    /// (their `carrier`, from the hello and `node/carrier`) and whose update track takes it
    /// (the device option `update.track`, stable unless set: a beta release to beta
    /// machines only, §SM.9.1), `when` `now` or `restart`. The machines it went to (each
    /// gets it when connected, within a day); a machine named that isn't carried by it, or
    /// is on the stable track for a beta release, is refused with why.
    pub fn offer_update(
        &self,
        product: &str,
        version: &str,
        scope: &str,
        when: &str,
        by: &str,
    ) -> io::Result<Vec<String>> {
        self.offer_update_to(product, version, scope, when, by)
            .map(|o| o.machines)
    }

    /// [`offer_update`](Self::offer_update), with the machines of the scope it didn't go to
    /// and why (another carrier, the track, an install under way, a refusal on the LAN):
    /// each machine either way, said alike (lab N37).
    pub fn offer_update_to(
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
            .release(product, version)
            .map_err(|e| invalid(e.to_string()))?;
        let b64 = |b: &[u8]| idn_common::text::base64(b);
        let body = serde_json::json!({
            "manifest": b64(&r.manifest_bytes), "signature": b64(&r.signature), "when": when,
            "version": version,
        });
        let product = r.manifest.product.clone();
        let track = r.manifest.track.clone();
        let in_scope = self.scope_machines(scope)?;
        // One rollout either way (lab N28): each machine reporting on the LAN trust
        // connection is sent it there (with `all`, those not on the link too); the rest are
        // held for the link. A machine may have both, or a link record it doesn't use.
        let named = scope.strip_prefix("machine:");
        let asked: Option<Vec<String>> = match (scope, named) {
            ("all", _) => None,
            (_, Some(fp)) => Some(vec![fp.to_owned()]),
            _ => Some(in_scope.iter().map(|m| m.fingerprint.clone()).collect()),
        };
        let skip = if named.is_some() { Vec::new() } else { self.pinned()? };
        let lan = self.0.lan_update.lock_ok().clone();
        let on_lan = lan
            .map(|f| f(asked.as_deref(), &skip, product.as_str(), version, when, by))
            .unwrap_or_default();
        // (Named as the machine list names it: its name on the LAN, else the link's; lab
        // N36.)
        let name_of = |fp: &str, lan_name: &str| {
            if !lan_name.is_empty() && lan_name != fp {
                return lan_name.to_owned();
            }
            self.machine(fp)
                .map(|m| m.name)
                .unwrap_or_else(|| lan_name.to_owned())
        };
        if let Some(fp) = named
            && let Some((_, n, r)) = on_lan.iter().find(|x| x.0 == fp)
        {
            return match r {
                Ok(()) => Ok(Offered {
                    machines: vec![name_of(fp, n)],
                    refused: Vec::new(),
                }),
                Err(why) => Err(invalid(format!("{}: {why}", name_of(fp, n)))),
            };
        }
        let mut refused: Vec<(String, String)> = on_lan
            .iter()
            .filter_map(|(fp, n, r)| r.as_ref().err().map(|why| (name_of(fp, n), why.clone())))
            .collect();
        let lan_names: Vec<String> = on_lan
            .iter()
            .filter(|x| x.2.is_ok())
            .map(|(fp, n, _)| name_of(fp, n))
            .collect();
        let in_scope: Vec<Machine> = in_scope
            .into_iter()
            .filter(|m| !on_lan.iter().any(|x| x.0 == m.fingerprint))
            .collect();
        let (machines, others): (Vec<Machine>, Vec<Machine>) = in_scope
            .into_iter()
            .partition(|m| m.carrier == product);
        let track_of = |m: &Machine| crate::updates::machine_track(self.authority(), &m.fingerprint);
        let (machines, off_track): (Vec<Machine>, Vec<Machine>) = machines
            .into_iter()
            .partition(|m| release::track_fits(&track, &track_of(m)));
        if let (true, Some(m)) = (scope.starts_with("machine:"), off_track.first()) {
            return Err(invalid(format!(
                "{}: a {track} release, and the machine is on the {} track (set its update.track to beta)",
                m.name,
                track_of(m)
            )));
        }
        if let (true, Some(m)) = (scope.starts_with("machine:"), others.first()) {
            return Err(invalid(if m.carrier.is_empty() {
                format!(
                    "{}: no carrier registered (the application that installed IDN there updates it)",
                    m.name
                )
            } else {
                format!("{}: carried by {}, not {product}", m.name, m.carrier)
            }));
        }
        for m in &others {
            refused.push((
                m.name.clone(),
                if m.carrier.is_empty() {
                    "no carrier registered".to_owned()
                } else {
                    format!("carried by {}, not {product}", m.carrier)
                },
            ));
        }
        for m in &off_track {
            refused.push((
                m.name.clone(),
                format!("a {track} release, and the machine is on the {} track", track_of(m)),
            ));
        }
        // An install under way (its last `node/update`, as the machine itself checks):
        // refused here, as the LAN's are, not only later in the audit (lab N37).
        let busy = "the carrier is installing one: wait until it is done";
        let (busy_now, machines): (Vec<Machine>, Vec<Machine>) =
            machines.into_iter().partition(|m| self.installing(m));
        if let (Some(_), Some(m)) = (named, busy_now.first()) {
            return Err(invalid(format!("{}: {busy}", m.name)));
        }
        refused.extend(busy_now.iter().map(|m| (m.name.clone(), busy.to_owned())));
        for m in &machines {
            // The newest offer only: two held for one machine would run in any order.
            self.cancel_updates_for(&m.fingerprint, by);
            self.set_offer(&m.fingerprint, Some((&product, version)));
            self.hold_own(
                m,
                "idn.update.offer",
                serde_json::to_vec(&body).unwrap_or_default(),
                OFFER_FOR_MS,
            );
        }
        let mut names: Vec<String> = machines.iter().map(|m| m.name.clone()).collect();
        names.extend(lan_names);
        self.audit(
            by,
            "",
            "update.offer",
            serde_json::json!({
                "version": version, "product": product, "track": track, "scope": scope,
                "when": when, "machines": names,
                "off_track": off_track.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
                "refused": refused.iter().map(|(m, why)| serde_json::json!({"machine": m, "why": why})).collect::<Vec<_>>(),
            }),
        );
        Ok(Offered {
            machines: names,
            refused,
        })
    }

    /// Whether machine `m` said last that an install is under way (`node/update`
    /// `downloading` or `installing`).
    fn installing(&self, m: &Machine) -> bool {
        if m.topic.is_empty() {
            return false;
        }
        let at = format!("idn/{}/v/node/update", m.topic);
        self.0
            .broker
            .retained_under(std::slice::from_ref(&at))
            .into_iter()
            .filter(|msg| msg.topic == at)
            .filter_map(|msg| serde_json::from_slice::<serde_json::Value>(&msg.payload).ok())
            .any(|v| matches!(v["value"]["state"].as_str(), Some("downloading" | "installing")))
    }

    /// Puts back the release a machine installed before its current one (the package it
    /// kept, handed to its carrier).
    pub fn rollback_machine(&self, fp: &str, by: &str) -> io::Result<()> {
        let m = self
            .machine(fp)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such machine"))?;
        self.cancel_updates_for(fp, by);
        self.set_offer(fp, None);
        self.hold_own(&m, "idn.update.rollback", b"{}".to_vec(), 3600 * 1000);
        self.audit(by, fp, "update.rollback", serde_json::json!({}));
        Ok(())
    }
}

/// What an update offer reached: the machines it went to, and those of its scope it
/// didn't, with why (`(machine, why)`).
#[derive(Debug, Clone, Default)]
pub struct Offered {
    pub machines: Vec<String>,
    pub refused: Vec<(String, String)>,
}
