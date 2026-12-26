//! Updates (idn-site-manager.md §SM.9): releases, offers, rollback and pins, through the
//! site's one update manager (`crate::updates`); a machine's commands (logs, identify,
//! restart: `crate::machine_ops`) and tags.

use super::*;

pub(super) async fn releases_list(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "releases")) {
        return e;
    }
    Json(app.sm.updates().releases()).into_response()
}

/// The carrying applications' release keys set here, each with the product it signs for,
/// besides `IDN_RELEASE_KEYS`: `{"keys": [{"product", "key"}]}`
/// (admins).
pub(super) async fn release_keys_get(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "release_keys")) {
        return e;
    }
    match app.sm.updates().release_keys() {
        Ok(k) => Json(serde_json::json!({
            "keys": k
                .iter()
                .map(|(p, k)| serde_json::json!({ "product": p, "key": k }))
                .collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct KeyEntry {
    product: String,
    key: String,
}

#[derive(Deserialize)]
pub(super) struct KeysBody {
    keys: Vec<KeyEntry>,
}

/// Sets the carrying applications' release keys (`{"keys": [{"product": "example-player",
/// "key": "<64 hex digits>"}, …]}`: each key signs its product's releases only; an empty
/// list: none), audited `release.keys`.
pub(super) async fn release_keys_put(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<KeysBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("PUT", "release_keys")) {
        return e;
    }
    let keys: Vec<(String, String)> = b.keys.into_iter().map(|k| (k.product, k.key)).collect();
    let sm = app.sm.clone();
    let r = tokio::task::spawn_blocking(move || sm.updates().set_release_keys(&keys, &c.name))
        .await
        .unwrap_or_else(|e| Err(idn_common::err::other(e)));
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(e),
    }
}

/// A release file as the body (`idn-release make --product example-player …`): the role checked
/// first, then the body written to the file as it comes (at most
/// [`idn_open_protocol::release::release_max_size`], `IDN_RELEASE_MAX_GB`), never held in
/// memory: the route is open to the network, and a body read before the check let anyone
/// fill the Site Manager's memory.
pub(super) async fn release_put(
    State(app): State<App>,
    h: HeaderMap,
    body: axum::body::Body,
) -> Response {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;
    let c = match require(&app, &h, link_needs("PUT", "releases")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let max = idn_open_protocol::release::release_max_size();
    let tmp = crate::link::server::release_part_path(app.sm.data_dir());
    // Removed however this ends: an error, the upload cut off (this future dropped), or
    // the release store done with it (kept files are moved away first).
    let part = PartFile(tmp.clone());
    let written: Result<(), Response> = async {
        let mut f = tokio::fs::File::create(&tmp).await.map_err(fail)?;
        let (mut stream, mut n) = (body.into_data_stream(), 0u64);
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| err(StatusCode::BAD_REQUEST, format!("the upload: {e}")))?;
            n += chunk.len() as u64;
            if n > max {
                return Err(err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("a release is at most {} GiB", max >> 30),
                ));
            }
            f.write_all(&chunk).await.map_err(fail)?;
        }
        f.flush().await.map_err(fail)
    }
    .await;
    if let Err(r) = written {
        return r;
    }
    let (sm, by) = (app.sm.clone(), c.name);
    match tokio::task::spawn_blocking(move || {
        let _part = part;
        sm.updates().add_release(&tmp, &by)
    })
    .await
    {
        Ok(Ok(m)) => Json(m).into_response(),
        Ok(Err(e)) => fail(e),
        Err(e) => fail(idn_common::err::other(e)),
    }
}

/// A file removed when dropped (an upload's part file).
struct PartFile(std::path::PathBuf);

impl Drop for PartFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `DELETE /api/releases/{product}/{version}`.
pub(super) async fn release_delete(
    State(app): State<App>,
    h: HeaderMap,
    Path((product, version)): Path<(String, String)>,
) -> Response {
    let c = match require(&app, &h, link_needs("DELETE", "release/delete")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let sm = app.sm.clone();
    let r = tokio::task::spawn_blocking(move || {
        crate::site_api::release_delete(sm.updates(), &product, &version, &c.name)
    })
    .await
    .unwrap_or_else(|e| Err(crate::site_api::ApiError::Internal(e.to_string().into())));
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

pub(super) async fn updates_get(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "updates")) {
        return e;
    }
    // (Off the runtime's workers: a store read, and a pins file from before moved in.)
    let u = app.sm.updates().clone();
    let job = u.job();
    let pins = tokio::task::spawn_blocking(move || u.pins())
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
    match pins {
        Ok(p) => Json(serde_json::json!({ "pinned": p, "job": job })).into_response(),
        Err(e) => fail(e),
    }
}

/// (A field it doesn't know is refused, by its name: one left unread that says which
/// machines would send the update to every one of them.)
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OfferBody {
    product: String,
    version: String,
    /// A list of fingerprints, `all`, `machine:<fingerprint>` or `tag:<key>=<value>`.
    #[serde(default = "every_machine")]
    to: serde_json::Value,
    #[serde(default = "now_when")]
    when: String,
    #[serde(default = "one_first")]
    staged: bool,
    #[serde(default)]
    downgrade: bool,
}

fn every_machine() -> serde_json::Value {
    "all".into()
}
fn now_when() -> String {
    "now".into()
}
fn one_first() -> bool {
    true
}

/// `POST /api/updates` (admins): [`crate::site_api::machine_admin::updates_offer`].
pub(super) async fn updates_offer(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<OfferBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "update")) {
        return e;
    }
    let to = match crate::updates::To::from_json(&b.to) {
        Ok(to) => to,
        Err(e) => return api_err(&crate::site_api::ApiError::BadRequest(e.into())),
    };
    let ask = crate::site_api::machine_admin::OfferAsk {
        product: b.product,
        version: b.version,
        to,
        when: b.when,
        staged: b.staged,
        downgrade: b.downgrade,
    };
    match crate::site_api::machine_admin::updates_offer(&app.sm, ask, c.name).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `POST /api/updates/stop` (admins): [`crate::site_api::machine_admin::updates_stop`].
pub(super) async fn updates_stop(State(app): State<App>, h: HeaderMap) -> Response {
    let c = match require(&app, &h, link_needs("POST", "update/stop")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match crate::site_api::machine_admin::updates_stop(&app.sm, &c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

pub(super) async fn machine_rollback(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
) -> Response {
    let c = match require(&app, &h, link_needs("POST", "rollback")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // (Off the runtime: a machine on the LAN is asked there, waiting on its answer.)
    let (sm, by) = (app.sm.clone(), c.name);
    let r = tokio::task::spawn_blocking(move || crate::site_api::rollback(sm.updates(), &fp, &by))
        .await
        .unwrap_or_else(|e| Err(crate::site_api::ApiError::Internal(e.to_string().into())));
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct PinBody {
    pinned: bool,
}

/// `POST /api/machines/{fp}/pin {pinned}` (admins):
/// [`crate::site_api::machine_admin::machine_pin`].
pub(super) async fn machine_pin(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    Json(b): Json<PinBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "pin")) {
        return e;
    }
    match crate::site_api::machine_admin::machine_pin(&app.sm, fp, b.pinned, c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

/// A command to a machine (`crate::machine_ops`: the site's one handler, on the LAN or over
/// the link, whichever the rule says), audited, off the runtime (it waits on the
/// machine's answer).
async fn machine_command(
    app: &App,
    by: &str,
    fp: String,
    c: idn_open_protocol::node::command::Command,
) -> Response {
    let detail = match &c {
        idn_open_protocol::node::command::Command::Identify { seconds } => {
            serde_json::json!({ "seconds": seconds })
        }
        idn_open_protocol::node::command::Command::Restart { service } => {
            serde_json::json!({ "service": service })
        }
        idn_open_protocol::node::command::Command::Logs => serde_json::json!({}),
    };
    app.sm.audit(by, &fp, c.name(), detail);
    let sm = app.sm.clone();
    let r = tokio::task::spawn_blocking(move || crate::machine_ops::run(&sm.ways(), &fp, &c))
        .await
        .unwrap_or_else(|e| Err(crate::site_api::ApiError::Internal(e.to_string().into())));
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// "Send me the logs" (idn-site-manager.md §SM.11): the machine's recent logs, if it is
/// connected either way (operators): `{via, at_ms, files: {name: {text, cut}}}`.
pub(super) async fn machine_logs(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
) -> Response {
    let c = match require(&app, &h, link_needs("POST", "logs")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    machine_command(
        &app,
        &c.name,
        fp,
        idn_open_protocol::node::command::Command::Logs,
    )
    .await
}

#[derive(Deserialize)]
struct IdentifyBody {
    seconds: Option<u64>,
}

/// The machine's name on its screens for `{"seconds"}` (1 to 60, default 10; the body
/// may be left out; operators).
pub(super) async fn machine_identify(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "identify")) {
        return e;
    }
    let seconds = serde_json::from_slice::<IdentifyBody>(&body)
        .ok()
        .and_then(|b| b.seconds);
    let cmd = idn_open_protocol::node::command::Command::identify(seconds);
    machine_command(&app, &c.name, fp, cmd).await
}

#[derive(Deserialize)]
pub(super) struct RestartBody {
    service: String,
}

/// One of the machine's services off, then on (admins: as a service's switch).
pub(super) async fn machine_restart(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    // The role first, then the body (a `Json` extractor answered a bad body with 415/422
    // before the role was looked at; the caller is found before
    // the body is read).
    if let Err(e) = c.need(&app, link_needs("POST", "restart")) {
        return e;
    }
    let service = serde_json::from_slice::<RestartBody>(&body)
        .map(|b| b.service)
        .unwrap_or_default();
    let Some(cmd) = idn_open_protocol::node::command::Command::restart(&service) else {
        return err(StatusCode::BAD_REQUEST, "service: the service to restart");
    };
    machine_command(&app, &c.name, fp, cmd).await
}

/// A machine's tags, changed (admins): `{"plant": "PD", "role": "batch"}`.
pub(super) async fn machine_tags(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    Json(tags): Json<BTreeMap<String, String>>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("PUT", "tags")) {
        return e;
    }
    match crate::site_api::machine_admin::machine_tags_set(&app.sm, &fp, tags, &c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}
