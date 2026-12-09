//! The link's way for updates (idn-site-manager.md §SM.9.3): the one update manager
//! ([`crate::updates::Updates`]) decides what goes to which machine; a machine reached over
//! the link is offered it here (the command `idn.update.offer`, held and claimed like any
//! command, for a day; the offer kept in [`OFFERS`]), fetches the pieces over its link
//! (`idn.update.piece`, answered here only for the release offered to that machine), and
//! goes back by hand with `idn.update.rollback` (the machine's earlier release).

use super::*;
use idn_open_protocol::release::{self, Release};

/// The longest piece a machine is sent over its link.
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

/// The lock a Site Manager's offer changes take, one for each volume: Site Managers in one
/// process (an application's tenants, idn-site-manager-tenants.md) never wait on each
/// other's, and two can't share a volume (its database is opened by one only).
fn offers_lock(data_dir: &std::path::Path) -> Arc<std::sync::Mutex<()>> {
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
        match self
            .0
            .updates
            .store()
            .piece(product, version, platform, offset, len.min(PIECE))
        {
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
                if carrier.is_empty() {
                    "none"
                } else {
                    carrier.as_str()
                }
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
        let changing = offers_lock(&self.0.cfg.data_dir);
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
        // Off the runtime (a thread of a rollout, the APIs' blocking work): held here and
        // now, so a withdraw or a newer offer after this call finds it (held on a task, one
        // could come first and miss it: bug run 2026-12-08-2b-6); only its run is spawned.
        if tokio::runtime::Handle::try_current().is_err() {
            match self.hold_command_pub(&held) {
                Ok(()) => {
                    self.0.rt.spawn(async move { me.run_held_pub(held).await });
                }
                Err(e) => idn_open_protocol::log::log(&format!(
                    "site manager: an update command for {m_name} couldn't be held: {e}"
                )),
            }
            return;
        }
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

    /// What machine `m` said last of an install (`node/update`): (state, version).
    fn update_state(&self, m: &Machine) -> Option<(String, String)> {
        if m.topic.is_empty() {
            return None;
        }
        let at = format!("idn/{}/v/node/update", m.topic);
        self.0
            .broker
            .retained_under(std::slice::from_ref(&at))
            .into_iter()
            .filter(|msg| msg.topic == at)
            .filter_map(|msg| serde_json::from_slice::<serde_json::Value>(&msg.payload).ok())
            .map(|v| {
                let s = |k: &str| v["value"][k].as_str().unwrap_or("").to_owned();
                (s("state"), s("version"))
            })
            .next()
    }

    /// Offers release `r` to machine `fp` over the link (`when`: now or restart): the
    /// newest offer only (an earlier one held for it withdrawn), its pieces served to it,
    /// held until it connects (a day).
    fn hold_offer(&self, fp: &str, r: &Release, when: &str, by: &str) -> Result<(), String> {
        let m = self.machine(fp).ok_or("no such machine")?;
        let b64 = |b: &[u8]| idn_common::text::base64(b);
        let body = serde_json::json!({
            "manifest": b64(&r.manifest_bytes), "signature": b64(&r.signature), "when": when,
            "version": r.manifest.version,
        });
        self.cancel_updates_for(fp, by);
        self.set_offer(fp, Some((&r.manifest.product, &r.manifest.version)));
        self.hold_own(
            &m,
            "idn.update.offer",
            serde_json::to_vec(&body).unwrap_or_default(),
            OFFER_FOR_MS,
        );
        Ok(())
    }

    /// Holds `idn.update.rollback` for machine `fp` (the package it kept, handed to its
    /// carrier), an offer held for it withdrawn.
    fn hold_rollback(&self, fp: &str, by: &str) -> Result<(), String> {
        let m = self.machine(fp).ok_or("no such machine")?;
        self.cancel_updates_for(fp, by);
        self.set_offer(fp, None);
        self.hold_own(&m, "idn.update.rollback", b"{}".to_vec(), 3600 * 1000);
        Ok(())
    }

    /// The site's one update manager (§SM.9: releases, offers, the rollout, pins,
    /// rollback), shared with the Site Manager's API.
    pub fn updates(&self) -> &Arc<crate::updates::Updates> {
        &self.0.updates
    }
}

/// The link's way to the machines for updates ([`crate::updates::UpdateWay`]): every
/// machine of the link (not revoked), offered a release when it connects.
pub(crate) struct LinkWay(pub(crate) WeakSiteManager);

impl crate::updates::UpdateWay for LinkWay {
    fn name(&self) -> &'static str {
        "link"
    }

    fn machines(&self) -> Vec<(String, crate::updates::UpdateFacts)> {
        let Some(sm) = self.0.upgrade() else {
            return Vec::new();
        };
        sm.machines()
            .unwrap_or_default()
            .into_iter()
            .filter(|m| !m.revoked)
            .map(|m| {
                let facts = crate::updates::UpdateFacts {
                    name: m.name.clone(),
                    carrier: m.carrier.clone(),
                    update: sm.update_state(&m),
                    tags: m.tags.clone(),
                };
                (m.fingerprint, facts)
            })
            .collect()
    }

    fn send(
        &self,
        fp: &str,
        r: &Release,
        _token: &str,
        when: &str,
        by: &str,
    ) -> Result<(), String> {
        let sm = self.0.upgrade().ok_or("the link isn't running")?;
        sm.hold_offer(fp, r, when, by)
    }

    fn rollback(&self, fp: &str, by: &str) -> io::Result<()> {
        let sm = self
            .0
            .upgrade()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "the link isn't running"))?;
        sm.hold_rollback(fp, by)
            .map_err(|e| io::Error::new(io::ErrorKind::NotFound, e))
    }

    fn withdraw(&self, fp: &str, by: &str) {
        if let Some(sm) = self.0.upgrade() {
            sm.cancel_updates_for(fp, by);
            sm.set_offer(fp, None);
        }
    }
}
