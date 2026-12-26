//! Updates offered over the link (idn-site-manager.md §SM.9 through idn-link.md): the Site
//! Manager offers a signed release of the application carrying this Node as the command
//! `idn.update.offer` (held and claimed like any command). The Node checks it as it checks
//! an offer over its trust connection ([`crate::update::check_proof`]: a carrier here, the
//! signature by the carrier's key, the carrier's product), fetches its package
//! over the link in pieces (`idn.update.piece {"product", "version", "platform", "offset",
//! "len"}`, answered by the Site Manager itself for an offer it made this machine), and
//! hands it to the carrier now or at its next start ([`crate::update::install`],
//! [`crate::update::stage`]): the same updates folder in the Node's state as the LAN path.
//! `idn.update.rollback` puts back the release installed before (its package kept here).
//!
//! `state` here is the Node's state folder (the folder of `node.toml`). Where an update is
//! goes to the Site Manager as the value `node/update`: `{"state", "version", "error",
//! "progress"}`; the carrier's product as `node/carrier`: `{"product"}` (empty: none), so
//! the Site Manager offers this machine its carrier's releases only.

use crate::link::client::{LinkClient, Value};
use crate::refused::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_open_protocol::release;
use idn_open_protocol::update as up;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where each Node's update is, as last said (so a change is said once), by the Node's
/// state folder: one Node's progress never keeps another's from being said.
static SAID: Mutex<BTreeMap<PathBuf, up::Progress>> = Mutex::new(BTreeMap::new());

/// Forgets what was last said for the Node at `state`: another site is the active one, and
/// its Site Manager was told nothing yet.
pub fn forget_said(state: &Path) {
    SAID.lock_ok().remove(state);
}

/// Says where the update of the Node at `state` is (`node/update`), if it changed.
pub fn report(node: &LinkClient, state: &Path, p: &up::Progress) {
    let mut said = SAID.lock_ok();
    if said.get(state) == Some(p) {
        return;
    }
    let sent = node.send_values(&[Value {
        name: idn_mqtt::topic::NODE_UPDATE.into(),
        value: json!({
            "state": p.state, "version": p.version, "error": p.error, "progress": p.progress,
        }),
        time_ms: 0,
        quality: "good".into(),
    }]);
    // Taken as said once queued, as the carrier's product is: one not queued is said again
    // at the next look (taken as said before, it never was).
    if sent.is_ok() {
        said.insert(state.to_owned(), p.clone());
    }
}

fn progress(state: &str, version: &str, error: &str, pc: u8) -> up::Progress {
    up::Progress {
        state: state.into(),
        version: version.into(),
        error: error.into(),
        progress: pc,
    }
}

/// The command `idn.update.offer` `{"manifest", "signature" (base64), "when": "now" |
/// "restart", "downgrade": also one older than what is installed}` for the Node at `state` (`service`: it runs as the system's service):
/// checked here, then fetched over the link and handed over as an offer over the trust
/// connection is ([`crate::update::run_offer`]). The answer says it was taken (or why
/// not); how it goes follows as `node/update`.
pub fn offer(node: &LinkClient, state: &Path, body: &Json, service: bool) -> Result<Json, Refusal> {
    // Refused here: said as `node/update` too, not only in the command's answer.
    let refuse = |why: Refusal| -> Result<Json, Refusal> {
        let v = body["version"].as_str().unwrap_or("");
        idn_open_protocol::log::log(&format!("update {v} offered over the link refused: {why}"));
        report(node, state, &progress("failed", v, &why.text, 0));
        Err(why)
    };
    // The same checks as an offer over the trust connection: a carrier here, the
    // signature, the carrier's product.
    let proof = json!({
        "manifest": body["manifest"].as_str().unwrap_or(""),
        "signature": body["signature"].as_str().unwrap_or(""),
    });
    let downgrade = body["downgrade"].as_bool().unwrap_or(false);
    // (The machine's track is the Site Manager's to check on the link: the track is a
    // site option the trust connection brings, which a machine joined over the link
    // doesn't have.)
    let (m, p) = match crate::update::check_new(state, &proof, None, downgrade) {
        Ok(v) => v,
        Err(e) => return refuse(e.into()),
    };
    let version = m.version.clone();
    let piece = {
        let node = node.clone();
        let ask = json!({
            "product": m.product, "version": m.version, "platform": p.platform,
        });
        move |offset: u64, len: usize| -> io::Result<Vec<u8>> {
            let mut ask = ask.clone();
            ask["offset"] = offset.into();
            ask["len"] = len.into();
            match node.request(
                idn_link::update::PIECE,
                serde_json::to_vec(&ask).unwrap_or_default(),
                Duration::from_secs(60),
            )? {
                (true, b) => Ok(b),
                (false, b) => Err(io::Error::other(
                    Refusal::read(&b, Code::MachineRefused)
                        .said(|why| format!("the Site Manager: {why}")),
                )),
            }
        }
    };
    let tell = {
        let (node, state) = (node.clone(), state.to_owned());
        move |p: &up::Progress| report(&node, &state, p)
    };
    // (A refusal as one is under way already isn't said as `node/update`: that value is
    // the install under way's, and a `failed` there would hide it.)
    crate::update::run_offer(
        state,
        service,
        crate::update::Offer {
            manifest: m,
            package: p,
            proof,
            now: body["when"].as_str() != Some("restart"),
        },
        crate::update::OfferWay {
            piece: Box::new(piece),
            fetch: fetch_options(),
            tell: Box::new(tell),
            log: Box::new(|l: &str| idn_open_protocol::log::log(l)),
            stopped: {
                let node = node.clone();
                Arc::new(move || node.stopped())
            },
        },
    )?;
    Ok(json!({ "accepted": version, "platform": release::platform() }))
}

/// How a package comes over the link: in pieces, 4 tries each with 3 s between, the
/// progress said every 5 %.
fn fetch_options() -> up::FetchOptions {
    up::FetchOptions {
        piece: idn_link::update::PIECE_BYTES,
        tries: 4,
        pause: Duration::from_secs(3),
        max_pause: Duration::from_secs(3),
        progress_step: 5,
    }
}

/// The command `idn.update.rollback`: the release installed before the current one, handed
/// to the carrier again (`service`: the Node runs as the system's service).
pub fn rollback(state: &Path, service: bool) -> Result<Json, Refusal> {
    // Not while one downloads or installs, on either path.
    let _busy = crate::update::take_busy(state).map_err(|e| {
        Refusal::from(e)
            .said(|e| format!("update: roll back once the update under way is done ({e})"))
    })?;
    crate::update::forget_fetching(state);
    crate::update::rollback(state, service)?;
    Ok(json!({ "rolling_back": true }))
}

/// The carrier's product as last said, by the Node's state folder.
static CARRIER_SAID: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());

/// Says the carrier's product of the Node at `state` (`node/carrier`), if it changed.
fn report_carrier(node: &LinkClient, state: &Path) {
    let product = crate::update::managed_by(state)
        .map(|m| m.product)
        .unwrap_or_default();
    let mut said = CARRIER_SAID.lock_ok();
    if said.get(state) == Some(&product) {
        return;
    }
    let sent = node.send_values(&[Value {
        name: idn_mqtt::topic::NODE_CARRIER.into(),
        value: json!({ "product": product }),
        time_ms: 0,
        quality: "good".into(),
    }]);
    if sent.is_ok() {
        said.insert(state.to_owned(), product);
    }
}

/// Every few seconds while the Node runs: where an update is, and the carrier's product,
/// said again when they change (after a restart too: how the install went).
pub fn watch(node: LinkClient, state: PathBuf, stop: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("idn-update-watch".into())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) && !node.stopped() {
                report_carrier(&node, &state);
                if let Some(p) = crate::update::progress_now(&state) {
                    report(&node, &state, &p);
                }
                if crate::link::modules::wait_or_stop(&stop, Duration::from_secs(5)) {
                    return;
                }
            }
        });
}

/// What the carrier's install commands printed (in `updates/`).
pub fn log_path(state: &Path) -> PathBuf {
    up::dir(state).join("carrier.log")
}
