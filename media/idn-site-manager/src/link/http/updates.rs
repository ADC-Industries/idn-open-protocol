//! Updates (idn-site-manager.md §SM.9): releases, offers, rollback and pins, through the
//! site's one update manager (`crate::updates`); a machine's commands (logs, identify,
//! restart: `crate::machine_ops`) and tags.

use super::*;

pub(super) async fn releases_list(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Viewer) {
        return e;
    }
    Json(app.sm.updates().releases()).into_response()
}

/// The carrying applications' release keys set here, each with the product it signs for,
/// besides `IDN_RELEASE_KEYS`: `{"keys": [{"product", "key"}]}`
/// (admins).
pub(super) async fn release_keys_get(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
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
    h: HeaderMap,
    Json(b): Json<KeysBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let keys: Vec<(String, String)> = b.keys.into_iter().map(|k| (k.product, k.key)).collect();
    match app.sm.updates().set_release_keys(&keys, &who(&app, &h)) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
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
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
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
    let (sm, by) = (app.sm.clone(), who(&app, &h));
    match tokio::task::spawn_blocking(move || {
        let _part = part;
        sm.updates().add_release(&tmp, &by)
    })
    .await
    {
        Ok(Ok(m)) => Json(m).into_response(),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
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
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let by = who(&app, &h);
    match crate::site_api::release_delete(app.sm.updates(), &product, &version, &by) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

pub(super) async fn updates_get(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Viewer) {
        return e;
    }
    match app.sm.updates().pins() {
        Ok(p) => Json(serde_json::json!({ "pinned": p })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
pub(super) struct OfferBody {
    product: String,
    version: String,
    #[serde(default = "all_scope")]
    scope: String,
    #[serde(default = "now_when")]
    when: String,
}

pub(super) fn all_scope() -> String {
    "all".into()
}
pub(super) fn now_when() -> String {
    "now".into()
}

pub(super) async fn updates_offer(
    State(app): State<App>,
    h: HeaderMap,
    Json(b): Json<OfferBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    // (Off the runtime: a machine on the LAN only is sent it there, waiting on its answer.)
    let (sm, by) = (app.sm.clone(), who(&app, &h));
    let r = tokio::task::spawn_blocking(move || {
        sm.updates()
            .offer(&b.product, &b.version, &b.scope, &b.when, &by)
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    match r {
        Ok(o) => Json(serde_json::json!({
            "machines": o.machines,
            "refused": o.refused.iter().map(|(m, why)| serde_json::json!({"machine": m, "why": why})).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(e) => fail(e),
    }
}

pub(super) async fn machine_rollback(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    // (Off the runtime: a machine on the LAN is asked there, waiting on its answer.)
    let (sm, by) = (app.sm.clone(), who(&app, &h));
    let r = tokio::task::spawn_blocking(move || crate::site_api::rollback(sm.updates(), &fp, &by))
        .await
        .unwrap_or_else(|e| Err(crate::site_api::ApiError::Internal(e.to_string())));
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct PinBody {
    pinned: bool,
}

pub(super) async fn machine_pin(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
    Json(b): Json<PinBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    match app.sm.updates().set_pin(&fp, b.pinned, &who(&app, &h)) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(e),
    }
}

/// A command to a machine (`crate::machine_ops`: the site's one handler, on the LAN or over
/// the link, whichever the rule says), audited, off the runtime (it waits on the
/// machine's answer).
async fn machine_command(
    app: &App,
    h: &HeaderMap,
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
    app.sm.audit(&who(app, h), &fp, c.name(), detail);
    let sm = app.sm.clone();
    let r = tokio::task::spawn_blocking(move || crate::machine_ops::run(&sm.ways(), &fp, &c))
        .await
        .unwrap_or_else(|e| Err(crate::site_api::ApiError::Internal(e.to_string())));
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
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    machine_command(
        &app,
        &h,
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
    h: HeaderMap,
    Path(fp): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let seconds = serde_json::from_slice::<IdentifyBody>(&body)
        .ok()
        .and_then(|b| b.seconds);
    let c = idn_open_protocol::node::command::Command::identify(seconds);
    machine_command(&app, &h, fp, c).await
}

#[derive(Deserialize)]
pub(super) struct RestartBody {
    service: String,
}

/// One of the machine's services off, then on (admins: as a service's switch).
pub(super) async fn machine_restart(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    // The role first, then the body (a `Json` extractor answered a bad body with 415/422
    // before the role was looked at: bug run 2026-12-08-2a-5).
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let service = serde_json::from_slice::<RestartBody>(&body)
        .map(|b| b.service)
        .unwrap_or_default();
    let Some(c) = idn_open_protocol::node::command::Command::restart(&service) else {
        return err(StatusCode::BAD_REQUEST, "service: the service to restart");
    };
    machine_command(&app, &h, fp, c).await
}

/// A machine's tags, changed (admins): `{"plant": "PD", "role": "batch"}`.
pub(super) async fn machine_tags(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
    Json(tags): Json<BTreeMap<String, String>>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let before = app
        .sm
        .machines()
        .ok()
        .and_then(|v| v.into_iter().find(|m| m.fingerprint == fp))
        .map(|m| m.tags);
    match app.sm.set_tags(&fp, tags.clone()).await {
        Ok(()) => {
            app.sm.audit(
                &who(&app, &h),
                &fp,
                "machine.tags",
                serde_json::json!({ "from": before, "to": tags }),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(e) => fail(e),
    }
}
