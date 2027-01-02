//! The link's way for updates (idn-site-manager.md §SM.9.3): the one update manager
//! ([`crate::updates::Updates`]) decides what goes to which machine; a machine reached over
//! the link is offered it here (the command `idn.update.offer`, held and claimed like any
//! command, for a day; the offer kept in the site's store, [`UPDATE_OFFERS`]), fetches
//! the pieces over its link (`idn.update.piece`, answered here only for the release
//! offered to that machine), and goes back by hand with `idn.update.rollback` (the
//! machine's earlier release).

use super::*;
use crate::site_state::UPDATE_OFFERS;
use idn_common::code::{Code, Refusal};
use idn_link::update::PIECE_BYTES;
use idn_open_protocol::release::{self, Release};

/// How long an offer waits for a machine that isn't connected.
const OFFER_FOR_MS: i64 = 24 * 3600 * 1000;
/// How long after its offer a machine may fetch the release's pieces: the offer's wait,
/// and a day for the download.
const PIECES_FOR_MS: i64 = OFFER_FOR_MS + 24 * 3600 * 1000;
/// The file a Site Manager from before 2026-12-09 kept the offers in on the volume
/// (`{"<fingerprint>": {"product", "version", "until_ms"}}`), moved into the store
/// ([`load_offers`]).
const OFFERS_FILE: &str = "update-offers.json";

/// The release last offered to a machine over the link: its pieces are served to that
/// machine only, until `until_ms` (a row of [`UPDATE_OFFERS`], by its fingerprint).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Offer {
    product: String,
    version: String,
    until_ms: i64,
}

/// The offers kept in the site's store `store`, by machine, for the Site Manager's copy.
/// The file a Site Manager from before kept on the volume `dir` is moved in first, one row
/// a machine, in one transaction, then removed; while the store has offers, such a file is
/// not read (said). Its old rule kept: a file that can't be read counts as no offers
/// (it was read as none, and written over at the next offer); it is set aside
/// (`update-offers.json.bad-…`) and said rather than written over unseen. A row that
/// doesn't read is left out (as a damaged entry was: not offered). Its lines in the log
/// after `name` ([`Config::log_name`]).
pub(super) fn load_offers(
    store: &Store,
    dir: &std::path::Path,
    name: Option<&str>,
) -> io::Result<BTreeMap<String, Offer>> {
    store.write(|w| w.create_table(UPDATE_OFFERS))?;
    let path = dir.join(OFFERS_FILE);
    match idn_common::fsutil::load_json::<BTreeMap<String, Offer>>(&path) {
        Ok(None) => {}
        Err(e) => log_as(name, &format!("site manager: the update offers: {e}")),
        Ok(Some(file)) => {
            let moved = store.write(|w| {
                if !w.is_empty(UPDATE_OFFERS)? {
                    return Ok(false);
                }
                for (fp, o) in &file {
                    let b = serde_json::to_vec(o).map_err(err)?;
                    w.insert(UPDATE_OFFERS, fp.as_str(), b.as_slice())?;
                }
                Ok(true)
            })?;
            if moved {
                let _ = std::fs::remove_file(&path);
                log_as(
                    name,
                    &format!("site manager: {OFFERS_FILE} moved into the site's store"),
                );
            } else {
                log_as(
                    name,
                    &format!(
                        "site manager: {} is not read: the site's store keeps the offers now",
                        path.display()
                    ),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    store.read(|r| {
        r.scan(UPDATE_OFFERS, .., false, |fp, b| {
            if let Ok(o) = serde_json::from_slice::<Offer>(&b) {
                out.insert(fp, o);
            }
            Ok(true)
        })
    })?;
    Ok(out)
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
    crate::updates::release_store(data_dir).sweep_uploads();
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
    pub(super) fn note_carrier(&self, fp: &str, vals: &[idn_link::Value]) {
        let Some(v) = vals
            .iter()
            .rev()
            .find(|v| v.name == crate::updates::CARRIER_VALUE)
        else {
            return;
        };
        let carrier = carrier_of(&v.value);
        if self.machine(fp).is_some_and(|m| m.carrier != carrier)
            && let Err(e) = self.update_machine(fp, |m| m.carrier = carrier)
        {
            self.log(&format!("site manager: a machine's carrier: {e}"));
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
        let len = ask["len"].as_u64().unwrap_or(PIECE_BYTES as u64) as usize;
        if let Err(why) = self.may_fetch(fp, product, version) {
            return wire::refused(wire::ST_ERROR, why);
        }
        match self
            .0
            .updates
            .store()
            .piece(product, version, platform, offset, len.min(PIECE_BYTES))
        {
            Ok(b) => (wire::ST_OK, b),
            Err(e) => wire::refused(wire::ST_ERROR, e),
        }
    }

    /// Whether machine `fp` may fetch `product`'s `version`: offered to it (and not
    /// expired, cancelled or replaced) and its carrier that product.
    fn may_fetch(&self, fp: &str, product: &str, version: &str) -> Result<(), Refusal> {
        let carrier = self.machine(fp).map(|m| m.carrier).unwrap_or_default();
        if carrier.is_empty() || carrier != product {
            return Err(Code::NotAllowed.why(format!(
                "not offered: this machine is carried by {}",
                if carrier.is_empty() {
                    "none"
                } else {
                    carrier.as_str()
                }
            )));
        }
        // (The Site Manager's copy of the store's offers: no store read or parse for each
        // piece.)
        let offered = self.0.update_offers.lock_ok().get(fp).is_some_and(|o| {
            o.product == product && o.version == version && wire::now_ms() < o.until_ms
        });
        if offered {
            Ok(())
        } else {
            Err(Code::NotAllowed.why(format!("{product} {version} isn't offered to this machine")))
        }
    }

    /// Machine `fp`'s offer set to `product`'s `version` (`None`: none, its pieces no
    /// longer served); expired ones dropped. Kept in the site's store in one transaction,
    /// and the copy the pieces are checked against changed with it, under its lock; a store
    /// that can't be written leaves both as they were (said). Always off the runtime's
    /// workers (every [`crate::updates::UpdateWay`] call is). The store's error returned
    /// too: an offer sent though not kept here had every piece refused, and its send was
    /// counted done.
    fn set_offer(&self, fp: &str, offer: Option<(&str, &str)>) -> io::Result<()> {
        let mut all = self.0.update_offers.lock_ok();
        let now = wire::now_ms();
        let expired: Vec<String> = all
            .iter()
            .filter(|(_, o)| o.until_ms <= now)
            .map(|(k, _)| k.clone())
            .collect();
        let new = offer.map(|(product, version)| Offer {
            product: product.to_owned(),
            version: version.to_owned(),
            until_ms: now + PIECES_FOR_MS,
        });
        let kept = self.0.store.write(|w| {
            for k in &expired {
                w.remove(UPDATE_OFFERS, k.as_str())?;
            }
            match &new {
                Some(o) => {
                    let b = serde_json::to_vec(o).map_err(err)?;
                    w.insert(UPDATE_OFFERS, fp, b.as_slice())?;
                }
                None => {
                    w.remove(UPDATE_OFFERS, fp)?;
                }
            }
            Ok(())
        });
        if let Err(e) = kept {
            self.log(&format!("site manager: the update offers: {e}"));
            return Err(e);
        }
        for k in &expired {
            all.remove(k);
        }
        match new {
            Some(o) => {
                all.insert(fp.to_owned(), o);
            }
            None => {
                all.remove(fp);
            }
        }
        Ok(())
    }

    /// Holds a command of the Site Manager's own for a machine (no response topic: its
    /// answer goes to the audit): held here and now, so a withdraw or a newer offer after
    /// this call finds it (held on a task, one could come first and miss it);
    /// only its run is spawned. Always on the caller's thread, which is
    /// never one of the runtime's workers: every [`crate::updates::UpdateWay`] call is made
    /// off them (a thread of a rollout, the APIs' blocking work). The check this replaces
    /// (`Handle::try_current`) took a `spawn_blocking` thread for a worker and held it on a
    /// task after all.
    fn hold_own(&self, m: &Machine, kind: &str, payload: Vec<u8>, for_ms: i64) -> io::Result<()> {
        let held = broker_side::Held::own(
            m,
            &Item::new(wire::OP_REQUEST, kind, payload),
            wire::now_ms() + for_ms,
        );
        match self.hold_command_pub(&held) {
            Ok(()) => {
                let me = self.clone();
                self.0.rt.spawn(async move { me.run_held_pub(held).await });
                Ok(())
            }
            // (Not held: said in the log and to the caller, not dropped without a word.)
            Err(e) => {
                self.log(&format!(
                    "site manager: an update command for {} couldn't be held: {e}",
                    m.name
                ));
                Err(e)
            }
        }
    }

    /// What machine `m` said last of an install (`node/update`): (state, version), and the
    /// error.
    fn update_state(&self, m: &Machine) -> Option<((String, String), String)> {
        if m.topic.is_empty() {
            return None;
        }
        let at = idn_mqtt::topic::value(&m.topic, crate::updates::UPDATE_VALUE);
        self.0
            .broker
            .retained_under(std::slice::from_ref(&at))
            .into_iter()
            .filter(|msg| msg.topic == at)
            .filter_map(|msg| serde_json::from_slice::<serde_json::Value>(&msg.payload).ok())
            .map(|v| {
                let s = |k: &str| v["value"][k].as_str().unwrap_or("").to_owned();
                ((s("state"), s("version")), s("error"))
            })
            .next()
    }

    /// Offers release `r` to machine `fp` over the link (`when`: now or restart): the
    /// newest offer only (an earlier one held for it withdrawn), its pieces served to it,
    /// held until it connects (a day).
    /// `downgrade`: also where a newer one is installed.
    fn hold_offer(
        &self,
        fp: &str,
        r: &Release,
        when: &str,
        downgrade: bool,
        by: &str,
    ) -> Result<(), String> {
        let m = self
            .find_machine(fp)
            .map_err(|e| e.to_string())?
            .ok_or("no such machine")?;
        let b64 = |b: &[u8]| idn_common::text::base64(b);
        let body = serde_json::json!({
            "manifest": b64(&r.manifest_bytes), "signature": b64(&r.signature), "when": when,
            "version": r.manifest.version, "downgrade": downgrade,
        });
        self.cancel_updates_for(fp, by);
        self.set_offer(fp, Some((&r.manifest.product, &r.manifest.version)))
            .map_err(|e| format!("the offer couldn't be kept: {e}"))?;
        self.hold_own(
            &m,
            KIND_UPDATE_OFFER,
            serde_json::to_vec(&body).unwrap_or_default(),
            OFFER_FOR_MS,
        )
        .map_err(|e| format!("the offer couldn't be held: {e}"))
    }

    /// Holds `idn.update.rollback` for machine `fp` (the package it kept, handed to its
    /// carrier), an offer held for it withdrawn.
    fn hold_rollback(&self, fp: &str, by: &str) -> Result<(), String> {
        let m = self
            .find_machine(fp)
            .map_err(|e| e.to_string())?
            .ok_or("no such machine")?;
        self.cancel_updates_for(fp, by);
        self.set_offer(fp, None)
            .map_err(|e| format!("the offer couldn't be withdrawn: {e}"))?;
        self.hold_own(&m, KIND_UPDATE_ROLLBACK, b"{}".to_vec(), 3600 * 1000)
            .map_err(|e| format!("the rollback couldn't be held: {e}"))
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
                let (update, error) = sm.update_state(&m).unzip();
                let facts = crate::updates::UpdateFacts {
                    name: m.name.clone(),
                    carrier: m.carrier.clone(),
                    update,
                    error: error.unwrap_or_default(),
                    // (Said again when the Node starts, an old one too.)
                    heard_ms: None,
                    tags: m.tags.clone(),
                };
                (m.fingerprint, facts)
            })
            .collect()
    }

    fn connected(&self, fp: &str) -> bool {
        self.0
            .upgrade()
            .is_some_and(|sm| sm.0.online.lock_ok().contains_key(fp))
    }

    fn send(
        &self,
        fp: &str,
        r: &Release,
        _token: &str,
        when: &str,
        downgrade: bool,
        by: &str,
    ) -> crate::updates::Tried<()> {
        use crate::updates::Tried;
        // Held here (taken by the Site Manager for the machine), or not held, with why:
        // the machine's own answer comes later, into the audit.
        let Some(sm) = self.0.upgrade() else {
            return Tried::NoAnswer {
                why: "the link isn't running".into(),
                sent: false,
            };
        };
        match sm.hold_offer(fp, r, when, downgrade, by) {
            Ok(()) => Tried::Taken(()),
            Err(why) => Tried::Refused(why),
        }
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
            // (A failure is in the log: a withdrawal has no one to tell.)
            let _ = sm.set_offer(fp, None);
        }
    }
}
