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

/// A package's pieces over the link.
pub const PIECE: usize = 1 << 20;

/// Whether this process runs as the system's service: a fact of the process, not of one
/// Node in it.
static SERVICE: AtomicBool = AtomicBool::new(false);

/// Whether this Node runs as the system's service (the helper stops and starts it so).
pub fn set_service(on: bool) {
    SERVICE.store(on, Ordering::Relaxed);
}

fn service() -> bool {
    SERVICE.load(Ordering::Relaxed)
}

fn bad(m: impl std::fmt::Display) -> String {
    format!("update: {m}")
}

/// Where each Node's update is, as last said (so a change is said once), by the Node's
/// state folder: one Node's progress never keeps another's from being said.
static SAID: Mutex<BTreeMap<PathBuf, up::Progress>> = Mutex::new(BTreeMap::new());

/// Says where the update of the Node at `state` is (`node/update`), if it changed.
pub fn report(node: &LinkClient, state: &Path, p: &up::Progress) {
    let mut said = SAID.lock_ok();
    if said.get(state) == Some(p) {
        return;
    }
    said.insert(state.to_owned(), p.clone());
    let _ = node.send_values(&[Value {
        name: "node/update".into(),
        value: json!({
            "state": p.state, "version": p.version, "error": p.error, "progress": p.progress,
        }),
        time_ms: 0,
        quality: "good".into(),
    }]);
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
/// "restart"}`: checked here, then fetched and installed on a thread of its own. The
/// answer says it was taken (or why not); how it goes follows as `node/update`.
pub fn offer(node: &LinkClient, state: &Path, body: &Json) -> Result<Json, String> {
    // Refused here: said as `node/update` too, not only in the command's answer.
    let refuse = |why: String| -> Result<Json, String> {
        let v = body["version"].as_str().unwrap_or("");
        idn_open_protocol::log::log(&format!("update {v} offered over the link refused: {why}"));
        report(node, state, &progress("failed", v, &why, 0));
        Err(why)
    };
    // The same checks as an offer over the trust connection: a carrier here, the
    // signature, the carrier's product.
    let proof = json!({
        "manifest": body["manifest"].as_str().unwrap_or(""),
        "signature": body["signature"].as_str().unwrap_or(""),
    });
    // (The machine's track is the Site Manager's to check on the link: the Node knows
    // none of its own here.)
    let (m, p) = match crate::update::check_new(state, &proof, None) {
        Ok(v) => v,
        Err(e) => return refuse(e.to_string()),
    };
    // One at a time, whichever path (this one, the trust connection's) asked; refused
    // while the carrier installs one.
    // (Not said as `node/update`: that value is the install under way's, and a
    // `failed` there would hide it.)
    let busy = up::take_busy(state).map_err(|e| e.to_string())?;
    let when = body["when"].as_str().unwrap_or("now").to_owned();
    let (node, state) = (node.clone(), state.to_owned());
    let version = m.version.clone();
    std::thread::Builder::new()
        .name("idn-update".into())
        .spawn(move || {
            let _busy = busy;
            report(&node, &state, &progress("downloading", &m.version, "", 0));
            let r = fetch(&node, &state, &m, &p).and_then(|pkg| {
                if when == "restart" {
                    up::stage(&state, &m.version, &pkg, &proof)
                        .map(|_| "staged")
                        .map_err(|e| e.to_string())
                } else {
                    crate::update::install(&state, &m, &pkg, &proof, service(), false)
                        .map(|_| "installing")
                        .map_err(|e| e.to_string())
                }
            });
            // (As the files say once handed over: a hosting program's install is done at
            // once.)
            match r {
                Ok(s) => {
                    let p = up::from_files(&state)
                        .filter(|p| p.version == m.version)
                        .unwrap_or_else(|| progress(s, &m.version, "", 100));
                    report(&node, &state, &p)
                }
                Err(e) => report(&node, &state, &progress("failed", &m.version, &e, 0)),
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(json!({ "accepted": version, "platform": release::platform() }))
}

/// How a package comes over the link: [`PIECE`]s, 4 tries each with 3 s between, the
/// progress said every 5 %.
fn fetch_options() -> up::FetchOptions {
    up::FetchOptions {
        piece: PIECE,
        tries: 4,
        pause: Duration::from_secs(3),
        max_pause: Duration::from_secs(3),
        progress_step: 5,
    }
}

/// The package from the Site Manager, in pieces over the link (`idn.update.piece`);
/// checked ([`up::fetch_package`]).
fn fetch(
    node: &LinkClient,
    state: &Path,
    m: &release::Manifest,
    p: &release::Package,
) -> Result<PathBuf, String> {
    let piece = |offset: u64, len: usize| -> io::Result<Vec<u8>> {
        let ask = json!({
            "product": m.product, "version": m.version, "platform": p.platform,
            "offset": offset, "len": len,
        });
        match node.request(
            "idn.update.piece",
            serde_json::to_vec(&ask).unwrap_or_default(),
            Duration::from_secs(60),
        )? {
            (true, b) => Ok(b),
            (false, b) => Err(idn_common::err::other(format_args!(
                "the Site Manager: {}",
                String::from_utf8_lossy(&b)
            ))),
        }
    };
    up::fetch_package(state, &m.product, &m.version, p, &fetch_options(), piece, |pc| {
        report(node, state, &progress("downloading", &m.version, "", pc))
    })
    .map_err(|e| e.to_string())
}

/// The command `idn.update.rollback`: the release installed before the current one, handed
/// to the carrier again.
pub fn rollback(state: &Path) -> Result<Json, String> {
    // Not while one downloads or installs, on either path.
    let _busy = up::take_busy(state)
        .map_err(|e| bad(format!("roll back once the update under way is done ({e})")))?;
    crate::update::rollback(state, service()).map_err(|e| e.to_string())?;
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
        name: "node/carrier".into(),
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
                if let Some(p) = up::from_files(&state) {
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
