//! The Node's local API for programs (§N.46), on loopback, for the machine's own
//! programs in any language: send messages, values and files (each answered once it is
//! on disk), ask the application server, take the Site Manager's commands, read the
//! status. A program gives the token kept in the Node's state folder (`api.token`,
//! readable by administrators and the service only) as a bearer token.
//!
//! - `POST /messages` `{"type": "...", "payload": <string or JSON>}` → `{"id": "..."}`
//! - `POST /values` `[{"name": "...", "value": ..., "quality": "good"}]`
//! - `POST /files?name=...` (the body streamed to disk, up to `[files] max_gb`) → `{"id":
//!   "..."}`; `GET /files`, `GET /files/{id}` (ranges), `DELETE /files/{id}`: the files the
//!   Site Manager sent (idn-link.md §L.9.2)
//! - `POST /requests` `{"type": "...", "payload": ..., "timeout_s": 30}` → the answer
//! - `GET /commands` → the next command `{"id", "type", "payload"}`, or 204 after 25 s
//! - `POST /commands/{id}` `{"ok": true, "payload": ...}`
//! - `GET /status`: the Node's status as its panel gives it (`NodeStatus`, with `link`:
//!   the link's), and `tags`, `sql`
//! - `POST /join` `{"token": "IDNJ1-..."}` or `{"code": "482 913"}`: joins a site, by
//!   token or by a join code from its Site Manager; `POST /leave`: leaves the active site
//! - `GET /streams/{service}?class=realtime|normal|bulk`: a WebSocket to a site service
//!   (idn-link.md §L.9.3), binary messages carrying the bytes both ways; `class` its place
//!   on the link (normal by default), and a text message `{"class": ...}` changes the
//!   class of the program's bytes after it, answered `{"class", "at"}` (another text
//!   message: `{"error"}`)
//! - the settings (§N.45): `GET /settings`, `PUT|DELETE /settings/files/{name}` (JSON, or
//!   the file's TOML as given with any other content type; `node`, the settings document,
//!   takes the Node's settings in it through the Node), `PUT /settings/node` (the Node's
//!   settings given, one table or more, the rest of the document kept), `PUT
//!   /settings/files/{name}/enabled` `{"enabled": bool}` (a module file on or off),
//!   `GET /settings/backup`, `POST /settings/restore`, `PUT|DELETE /secrets/{name}`
//! - the storage locations ([`crate::storage`]): `GET /storage/locations`, `POST
//!   /storage/locations` (one added), `PUT|DELETE /storage/locations/{id}`, `POST
//!   /storage/locations/{id}/test`, `POST /storage/recovery_export` `{"passphrase"}`,
//!   `POST /storage/live` `{"mode", "limit"?, "lift_after_s"?}`; in a site the list is the
//!   site's: looked at and tested here, changed at its Site Manager
//!
//! No pages: the application that carries the Node shows its state and settings.
//!
//! Loopback only: the address it listens on must be a loopback one
//! ([`crate::link::service::check_listen`]), every request must come from a loopback
//! address (served with [`serve`], which gives the handlers the peer's address) and name
//! a loopback host.

use crate::link::client::{Command, LinkClient, Value};
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use idn_common::sync::LockOk as _;
use idn_web as web;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The one refusal (`{"ok": false, "error", "code"}`), and the shared layer for the
/// framework's own (`idn_web::axum`).
use crate::refused::{Code, axum as err};
use crate::server::operations::{Join, LocalAccess, OPERATIONS};
use idn_web::axum::json_errors;

#[derive(Clone)]
pub(crate) struct Api {
    sup: Option<Arc<crate::link::modules::Supervisor>>,
    pub(super) node: LinkClient,
    token: Arc<String>,
    /// Commands handed to a program, waiting for its answer, by id.
    open: Arc<Mutex<HashMap<String, Command>>>,
    commands: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Command>>>,
}

/// The local API's routes for `node`, with `token` required. Serve them with [`serve`]:
/// served otherwise, the peer's address is unknown and every request is refused.
pub fn router(node: LinkClient, token: String) -> Router {
    let commands = node
        .commands()
        .unwrap_or_else(|| tokio::sync::mpsc::channel(1).1);
    router_with(node, token, commands, None)
}

/// As [`router`], with the commands for programs coming from `commands` (the Node's
/// modules take theirs first, `modules::dispatch`).
pub fn router_with(
    node: LinkClient,
    token: String,
    commands: tokio::sync::mpsc::Receiver<Command>,
    sup: Option<Arc<crate::link::modules::Supervisor>>,
) -> Router {
    let api = Api {
        sup,
        node,
        token: Arc::new(token),
        open: Arc::default(),
        commands: Arc::new(tokio::sync::Mutex::new(commands)),
    };
    // The table's routes. Every one but the two with tokens of their own takes the API
    // token, checked before anything of the request is read ([`token_needed`]).
    let routes = |access: LocalAccess| {
        OPERATIONS
            .iter()
            .flat_map(|o| o.local)
            .filter(|d| d.access == access)
            .fold(Router::new(), |r, d| r.route(d.path, (d.route)(d.method)))
    };
    let with_token = routes(LocalAccess::ApiToken).route_layer(
        axum::middleware::from_fn_with_state(api.clone(), token_needed),
    );
    let own_tokens = routes(LocalAccess::OwnToken);
    with_token
        .merge(own_tokens)
        .layer(axum::middleware::map_response(json_errors))
        .layer(axum::middleware::from_fn(loopback_peer))
        .with_state(api)
}

/// Serves `router` (the local API's) on `listener` until `stop`, giving the handlers each
/// peer's address.
pub async fn serve(
    listener: tokio::net::TcpListener,
    router: Router,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(stop)
    .await
}

/// Requests from a loopback address only (an IPv4-mapped one too); an unknown peer (the
/// router served without [`serve`]) is refused as well.
async fn loopback_peer(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    if !peer.is_some_and(|p| p.ip().to_canonical().is_loopback()) {
        return err(
            StatusCode::FORBIDDEN,
            Code::NotAllowed.why("the local API answers this machine's programs only (loopback)"),
        );
    }
    next.run(req).await
}

/// The token in `dir/api.token`, made on first use (32 random bytes, base32).
pub fn token(dir: &std::path::Path) -> std::io::Result<String> {
    let path = dir.join("api.token");
    match std::fs::read_to_string(&path) {
        Ok(t) if !t.trim().is_empty() => return Ok(t.trim().to_owned()),
        // There but unreadable: an error, not a new token made over the programs' one.
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let t = data_encoding::BASE32_NOPAD.encode(&idn_open_protocol::random::secure_random::<32>());
    idn_common::fsutil::write_private(&path, t.as_bytes())?;
    Ok(t)
}

/// The desktop worker's token off Windows (idn-node.md §N.48.2): opens only
/// `/remote/worker`. Derived from the API token (nothing more to keep), and written in
/// the state folder (`session/worker.token`) for the session agent, whose user may read
/// that folder: that user can read anything the agent holds, so what it holds mustn't
/// open the rest of the API. Not on Windows: there the service hands the worker it
/// launches a one-time secret ([`crate::link::worker::Launches`]), and this token opens
/// nothing.
pub fn worker_token_of(api_token: &str) -> String {
    let d = idn_open_protocol::hash::sha256(format!("idn-node worker\0{api_token}").as_bytes());
    data_encoding::BASE32_NOPAD.encode(&d)
}

/// Writes [`worker_token_of`] to `dir/session/worker.token` (the Node, at its start).
pub fn write_worker_token(dir: &std::path::Path, api_token: &str) -> std::io::Result<()> {
    let d = dir.join("session");
    std::fs::create_dir_all(&d)?;
    idn_common::fsutil::write_atomic(
        &d.join("worker.token"),
        worker_token_of(api_token).as_bytes(),
    )
}

/// The helper's token: `session/worker.token`.
pub fn worker_token(dir: &std::path::Path) -> std::io::Result<String> {
    Ok(
        std::fs::read_to_string(dir.join("session").join("worker.token"))?
            .trim()
            .to_owned(),
    )
}

/// A loopback Host ([`local`]) and the API token, for every route but the two with tokens
/// of their own (`/webhooks/{name}`, `/remote/worker`). A layer, not a line in each
/// handler: checked before the request's body or path is read (a caller without the
/// token got their JSON's errors first), and a route added later can't be left open.
async fn token_needed(
    State(api): State<Api>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !local(req.headers()) || !authorised(&api, req.headers()) {
        return denied(req.headers());
    }
    next.run(req).await
}

pub(super) fn authorised(api: &Api, h: &HeaderMap) -> bool {
    let given = web::bearer(h).unwrap_or("");
    idn_open_protocol::trust::proto::same_secret(given.as_bytes(), api.token.as_bytes())
}

/// No cross-site requests from a browser (a page elsewhere can't drive the Node through
/// the user's browser, by a name that resolves to loopback): the Host must be loopback
/// (any case, with or without a port; `localhost` and the names under it, `127.x.y.z`,
/// `::1`). The peer's own address is checked first, for every route ([`loopback_peer`]).
pub(super) fn local(h: &HeaderMap) -> bool {
    h.get("host")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|host| web::is_loopback_host(web::split_host(host).0))
}

/// A refusal: 403 for a Host that isn't a loopback name ([`local`]), else 401 for the
/// token.
pub(super) fn denied(h: &HeaderMap) -> Response {
    if !local(h) {
        return err(
            StatusCode::FORBIDDEN,
            Code::NotAllowed.why("Host must be a loopback name"),
        );
    }
    err(
        StatusCode::UNAUTHORIZED,
        Code::NotSignedIn.why("the Node's API token is needed (api.token)"),
    )
}

fn payload_bytes(v: serde_json::Value) -> Vec<u8> {
    match v {
        serde_json::Value::String(s) => s.into_bytes(),
        serde_json::Value::Null => Vec::new(),
        v => serde_json::to_vec(&v).unwrap_or_default(),
    }
}

/// The work's own thread ended without an answer.
fn ended(e: tokio::task::JoinError) -> Response {
    err(
        StatusCode::INTERNAL_SERVER_ERROR,
        Code::Internal.why(e.to_string()),
    )
}

fn io_fail(e: std::io::Error) -> Response {
    let code = match e.kind() {
        std::io::ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
        std::io::ErrorKind::NotConnected => StatusCode::SERVICE_UNAVAILABLE,
        std::io::ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    err(code, e)
}

#[derive(Deserialize)]
pub(crate) struct MessageBody {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    payload: serde_json::Value,
}

pub(crate) async fn message(State(api): State<Api>, Json(b): Json<MessageBody>) -> Response {
    // `audit.*` messages are the Node's own records (Modbus writes, actions, remote
    // support), which the Site Manager stores as the machine's audit: a program sending
    // one would forge them, as `/values` refuses `node/` names.
    if b.kind.starts_with("audit.") {
        return err(
            StatusCode::FORBIDDEN,
            Code::NotAllowed.why(format!(
                "{}: message types under audit. are the Node's own",
                b.kind
            )),
        );
    }
    let node = api.node.clone();
    let r = tokio::task::spawn_blocking(move || node.send(&b.kind, payload_bytes(b.payload))).await;
    match r {
        Ok(Ok(id)) => Json(serde_json::json!({ "id": id })).into_response(),
        Ok(Err(e)) => io_fail(e),
        Err(e) => ended(e),
    }
}

pub(crate) async fn values(State(api): State<Api>, Json(v): Json<Vec<Value>>) -> Response {
    // The Node's own names (`node/…`: its update; `health/…`) are the Node's: a program
    // sending them stood in for it, and the Site Manager's pages trust them (a bug
    // round).
    if let Some(n) = v
        .iter()
        .find(|x| x.name.starts_with("node/") || x.name.starts_with("health/"))
    {
        return err(
            StatusCode::FORBIDDEN,
            Code::NotAllowed.why(format!(
                "{}: names under node/ and health/ are the Node's own",
                n.name
            )),
        );
    }
    let node = api.node.clone();
    match tokio::task::spawn_blocking(move || node.send_values(&v)).await {
        Ok(Ok(id)) => Json(serde_json::json!({ "id": id })).into_response(),
        Ok(Err(e)) => io_fail(e),
        Err(e) => ended(e),
    }
}

#[derive(Deserialize)]
pub(crate) struct RequestBody {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    payload: serde_json::Value,
    timeout_s: Option<f64>,
}

pub(crate) async fn request(State(api): State<Api>, Json(b): Json<RequestBody>) -> Response {
    let node = api.node.clone();
    let t = Duration::from_secs_f64(b.timeout_s.unwrap_or(30.0).clamp(1.0, 300.0));
    let r = tokio::task::spawn_blocking(move || node.request(&b.kind, payload_bytes(b.payload), t))
        .await;
    match r {
        Ok(Ok((ok, p))) => Json(serde_json::json!({
            "ok": ok,
            "payload": String::from_utf8_lossy(&p),
        }))
        .into_response(),
        Ok(Err(e)) => io_fail(e),
        Err(e) => ended(e),
    }
}

pub(crate) async fn next_command(State(api): State<Api>) -> Response {
    // The receiver's lock taken within the 25 s too: a second program polling waits for
    // its turn inside its own 25 s, not for the first one's whole poll and then 25 s more.
    let got = tokio::time::timeout(Duration::from_secs(25), async {
        let mut rx = api.commands.lock().await;
        // (One the Node gave up on isn't handed out.)
        loop {
            match rx.recv().await {
                Some(c) if c.given_up() => continue,
                other => return other,
            }
        }
    })
    .await;
    // Answers no longer waited for, gone (they were kept for ever).
    api.open.lock_ok().retain(|_, c| !c.given_up());
    match got {
        Ok(Some(c)) => {
            let body = serde_json::json!({
                "id": c.id,
                "type": c.kind,
                "payload": String::from_utf8_lossy(&c.payload),
            });
            api.open.lock_ok().insert(c.id.clone(), c);
            Json(body).into_response()
        }
        _ => StatusCode::NO_CONTENT.into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct AnswerBody {
    ok: bool,
    #[serde(default)]
    payload: serde_json::Value,
}

pub(crate) async fn answer(
    State(api): State<Api>,
    Path(id): Path<String>,
    Json(b): Json<AnswerBody>,
) -> Response {
    let Some(c) = api.open.lock_ok().remove(&id) else {
        return err(
            StatusCode::NOT_FOUND,
            Code::NotFound.why("no such command (answered, or timed out)"),
        );
    };
    c.answer(b.ok, payload_bytes(b.payload));
    StatusCode::NO_CONTENT.into_response()
}

/// The one status (§N.46): the Node's as its panel gives it (`NodeStatus`, its `link`
/// the link's), with the site's `tags` and the SQL module's queries (`sql`). A link with
/// no Node's panel here: `node_version` and `link` only.
pub(crate) async fn status(State(api): State<Api>) -> Response {
    let sites = api.node.sites();
    let node = tokio::task::spawn_blocking(move || sites.node_status())
        .await
        .ok()
        .flatten()
        .filter(serde_json::Value::is_object);
    let mut v =
        node.unwrap_or_else(|| serde_json::json!({ "node_version": env!("CARGO_PKG_VERSION") }));
    if v["link"].is_null() {
        v["link"] = serde_json::json!(api.node.status());
    }
    v["tags"] = serde_json::json!(api.node.tags());
    // The SQL module's queries (idn-node.md §N.47.6): ok, unavailable, timeout, error,
    // waiting, refused, with the last error.
    v["sql"] = serde_json::json!(api.sup.as_ref().map(|s| s.sql_states()).unwrap_or_default());
    Json(v).into_response()
}

#[derive(Deserialize)]
pub(crate) struct JoinBody {
    token: Option<String>,
    code: Option<String>,
}

/// The one join (§N.46): by an `IDNJ1-…` token through the link (the site joined is kept
/// as a remembered site and made the active one), or by a join code from the site's Site
/// Manager through the Node. `{"ok": true, "link"}`.
pub(crate) async fn join(State(api): State<Api>, Json(b): Json<JoinBody>) -> Response {
    let node = api.node.clone();
    let r = tokio::task::spawn_blocking(move || {
        let joined = Join::as_named(b.token, b.code).and_then(|j| j.join(&node));
        joined.map(|()| node.status())
    })
    .await;
    match r {
        Ok(Ok(st)) => Json(serde_json::json!({"ok": true, "link": st})).into_response(),
        // A join the Node refuses (its site locked it, it runs its Site Manager) or the
        // Site Manager refused: 403; anything else wrong with the token or code: 400.
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            err(StatusCode::FORBIDDEN, e)
        }
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, e),
        Err(e) => ended(e),
    }
}

/// Leaves the active site (§N.43.3): the Site Manager told first when the link is up, the
/// site forgotten. Refused on a machine its site locked.
pub(crate) async fn leave(State(api): State<Api>) -> Response {
    let node = api.node.clone();
    match tokio::task::spawn_blocking(move || node.leave()).await {
        Ok(Ok(())) => Json(serde_json::json!({ "ok": true })).into_response(),
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, e),
        Err(e) => ended(e),
    }
}

#[derive(Deserialize)]
pub(crate) struct HookQuery {
    token: Option<String>,
}

/// A webhook (idn-node.md §N.47, `[[webhook]]`): the body becomes a message of the webhook's type.
/// With its own token, that token (query or bearer); without, the API token.
pub(crate) async fn webhook(
    State(api): State<Api>,
    h: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<HookQuery>,
    body: axum::body::Bytes,
) -> Response {
    if !local(&h) {
        return denied(&h);
    }
    let Some(hook) = api.sup.as_ref().and_then(|s| {
        s.settings()
            .webhook
            .into_iter()
            .find(|w| w.name == name && w.enabled)
    }) else {
        return err(StatusCode::NOT_FOUND, Code::NotFound.why("no such webhook"));
    };
    let bearer = web::bearer(&h).map(str::to_owned);
    // An empty token is none: the API's (it matched nothing).
    let own = hook.token.as_deref().filter(|t| !t.is_empty());
    let ok = match own {
        Some(t) => [q.token, bearer]
            .into_iter()
            .flatten()
            .any(|g| idn_open_protocol::trust::proto::same_secret(g.as_bytes(), t.as_bytes())),
        None => authorised(&api, &h),
    };
    if !ok {
        // A webhook with its own token gets a webhook-specific message; one that falls
        // back to the API token gets the api.token message.
        return if own.is_some() {
            err(
                StatusCode::UNAUTHORIZED,
                Code::NotSignedIn.why("a valid webhook token is needed"),
            )
        } else {
            denied(&h)
        };
    }
    let node = api.node.clone();
    match tokio::task::spawn_blocking(move || node.send(&hook.kind, body.to_vec())).await {
        Ok(Ok(id)) => Json(serde_json::json!({ "id": id })).into_response(),
        Ok(Err(e)) => io_fail(e),
        Err(e) => ended(e),
    }
}

/// The chat waiting for the operator (and clears it), for a session helper to show at
/// login (idn-site-manager.md §SM.10.5).
pub(crate) async fn remote_chat(State(api): State<Api>) -> Response {
    let pending = api
        .sup
        .as_ref()
        .map(|s| s.pending_chat())
        .unwrap_or_default();
    Json(pending).into_response()
}

/// The remote-support screen sessions running now (for a helper's banner).
pub(crate) async fn remote_sessions(State(api): State<Api>) -> Response {
    let s = api
        .sup
        .as_ref()
        .map(|s| s.remote().sessions())
        .unwrap_or_default();
    Json(s).into_response()
}

/// The desktop worker's channel (idn-node.md §N.48.2): a WebSocket on loopback. Taken from
/// the worker the service launched (its one-time secret, from its own process: Windows),
/// which replaces a worker connected; from the session agent with the worker's token (off
/// Windows) or a program with the API token only while no worker is connected. The
/// helper captures and injects on the interactive desktop; the Node relays.
pub(crate) async fn remote_worker(
    State(api): State<Api>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    h: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !local(&h) {
        return denied(&h);
    }
    let given = web::bearer(&h).unwrap_or("").to_owned();
    let Some(sup) = api.sup.clone() else {
        return if authorised(&api, &h) {
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                Code::NotRunning.why("no modules supervisor"),
            )
        } else {
            denied(&h)
        };
    };
    let remote = sup.remote().clone();
    let replace = match remote.launches().matches(&given) {
        // The worker the service launched last: from that process, else refused (the
        // secret was taken from it).
        Some(pid) => {
            if !launched_from(pid, peer).await {
                idn_open_protocol::log::log(&format!(
                    "remote: a desktop worker refused: its secret came from another process than the one launched ({pid})"
                ));
                return err(
                    StatusCode::FORBIDDEN,
                    Code::NotAllowed.why("not the desktop worker the service launched"),
                );
            }
            true
        }
        None => {
            // (No API token set: no worker token either; it would be derived from "".)
            let worker = cfg!(not(windows))
                && !api.token.is_empty()
                && idn_open_protocol::trust::proto::same_secret(
                    given.as_bytes(),
                    worker_token_of(&api.token).as_bytes(),
                );
            if !(worker || authorised(&api, &h)) {
                return denied(&h);
            }
            // (Checked again as it attaches: two may come at once.)
            if remote.has_worker() {
                return err(
                    StatusCode::CONFLICT,
                    Code::InUse.why("a desktop worker is connected already"),
                );
            }
            false
        }
    };
    ws.on_upgrade(move |socket| crate::link::worker::serve(remote, socket, replace))
}

/// Whether the connection from `peer` is process `pid`'s (the system's TCP table).
#[cfg(windows)]
async fn launched_from(pid: u32, peer: SocketAddr) -> bool {
    match tokio::task::spawn_blocking(move || crate::link::peer::connection_pid(peer)).await {
        Ok(Ok(Some(p))) => p == pid,
        Ok(Ok(None)) => false,
        Ok(Err(e)) => {
            idn_open_protocol::log::log(&format!(
                "remote: the desktop worker's process couldn't be checked: {e}"
            ));
            false
        }
        Err(_) => false,
    }
}

/// Off Windows nothing is launched with a secret: never asked.
#[cfg(not(windows))]
async fn launched_from(_pid: u32, _peer: SocketAddr) -> bool {
    false
}

// ---- the settings (idn-node.md §N.45)

/// The supervisor, for a settings request. (The refusal is returned as it is, at once:
/// its size doesn't matter here.)
#[allow(clippy::result_large_err)]
fn settings_sup(api: &Api) -> Result<Arc<crate::link::modules::Supervisor>, Response> {
    api.sup.clone().ok_or_else(|| {
        err(
            StatusCode::NOT_FOUND,
            Code::NotRunning.why("no modules here"),
        )
    })
}

/// A settings change refused or failed: bad input 400, a setting the site locked (or
/// another refusal) 403, a file not there 404, no answer in time (a storage tried) 504, else
/// 500.
fn bad(e: std::io::Error) -> Response {
    let code = match e.kind() {
        // (An id in use here already is the caller's too.)
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::AlreadyExists => {
            StatusCode::BAD_REQUEST
        }
        std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        std::io::ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    err(code, e)
}

/// What a settings change answers: the problems found, and what needs a restart.
fn settings_state(sup: &crate::link::modules::Supervisor) -> serde_json::Value {
    serde_json::json!({
        "warnings": sup.warnings(),
        "sql_problems": sup.sql_problems(),
        "restart_needed": sup.restart_needed(),
    })
}

pub(crate) async fn settings_get(State(api): State<Api>) -> Response {
    let sup = match settings_sup(&api) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut v = settings_state(&sup);
    v["files"] = serde_json::json!(crate::link::settings::list(sup.state()));
    v["secrets"] = serde_json::json!(crate::link::settings::secret_names(sup.state()));
    Json(v).into_response()
}

/// One change of the settings, for every handler that makes one: `change` is given the
/// state folder and the Node (its part of the settings document goes through it), then the
/// modules read their settings again. Answered with [`settings_state`] and what `change`
/// gives beside it, a field and its value. (Off the runtime: a change may wait for the Node
/// saving its part, and a reload reads files and writes the outbox, a disk sync.)
async fn settings_change(
    api: Api,
    change: impl FnOnce(
        &std::path::Path,
        &dyn crate::link::sites::SiteStore,
    ) -> std::io::Result<Option<(&'static str, serde_json::Value)>>
    + Send
    + 'static,
) -> Response {
    let sup = match settings_sup(&api) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let (s2, sites) = (sup.clone(), api.node.sites());
    let r = tokio::task::spawn_blocking(move || {
        let beside = change(s2.state(), sites.as_ref())?;
        s2.reload();
        Ok::<_, std::io::Error>(beside)
    })
    .await
    .unwrap_or_else(|e| Err(idn_common::err::other(e)));
    match r {
        Ok(beside) => {
            let mut v = settings_state(&sup);
            if let Some((field, value)) = beside {
                v[field] = value;
            }
            Json(v).into_response()
        }
        Err(e) => bad(e),
    }
}

/// A file of the machine's own: JSON (`Content-Type: application/json`) written as TOML,
/// or anything else taken as the file's TOML, written as given (`idn-node module set`).
pub(crate) async fn settings_put(
    State(api): State<Api>,
    h: HeaderMap,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let json = h
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    settings_change(api, move |state, node| {
        let toml = if json {
            let v: serde_json::Value =
                serde_json::from_slice(&body).map_err(idn_common::err::invalid_input)?;
            crate::link::settings::write(state, &name, &v, Some(node))?
        } else {
            let text = String::from_utf8(body.to_vec())
                .map_err(|_| idn_common::err::invalid_input("the file isn't UTF-8"))?;
            crate::link::settings::write_text(state, &name, &text, Some(node))?
        };
        Ok(Some(("toml", toml.into())))
    })
    .await
}

/// The Node's settings given (JSON: one table, a few keys, or all of them), through the
/// Node; the rest of the settings document kept.
pub(crate) async fn settings_node(
    State(api): State<Api>,
    Json(v): Json<serde_json::Value>,
) -> Response {
    settings_change(api, move |state, node| {
        let toml = crate::link::settings::set_node(state, &v, Some(node))?;
        Ok(Some(("toml", toml.into())))
    })
    .await
}

#[derive(Deserialize)]
pub(crate) struct EnabledBody {
    enabled: bool,
}

/// A module file's modules on or off (`idn-node module on|off NAME`).
pub(crate) async fn settings_enabled(
    State(api): State<Api>,
    Path(name): Path<String>,
    Json(b): Json<EnabledBody>,
) -> Response {
    settings_change(api, move |state, _| {
        let n = crate::link::settings::set_enabled(state, &name, b.enabled)?;
        Ok(Some(("modules", n.into())))
    })
    .await
}

pub(crate) async fn settings_delete(State(api): State<Api>, Path(name): Path<String>) -> Response {
    settings_change(api, move |state, _| {
        if !crate::link::settings::remove(state, &name)? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no settings file {name} (nothing to remove)"),
            ));
        }
        Ok(None)
    })
    .await
}

pub(crate) async fn settings_backup(State(api): State<Api>) -> Response {
    let sup = match settings_sup(&api) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let name = api.node.status().name;
    let file: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    (
        [
            ("content-type", "application/json".to_owned()),
            (
                "content-disposition",
                format!("attachment; filename=\"idn-node-settings-{file}.json\""),
            ),
        ],
        serde_json::to_string_pretty(&crate::link::settings::backup(sup.state()))
            .unwrap_or_default(),
    )
        .into_response()
}

#[derive(Deserialize)]
pub(crate) struct RestoreBody {
    backup: serde_json::Value,
    #[serde(default)]
    replace: bool,
}

pub(crate) async fn settings_restore(
    State(api): State<Api>,
    Json(b): Json<RestoreBody>,
) -> Response {
    settings_change(api, move |state, node| {
        let missing = crate::link::settings::restore(state, &b.backup, b.replace, Some(node))?;
        Ok(Some(("secrets_missing", serde_json::json!(missing))))
    })
    .await
}

#[derive(Deserialize)]
pub(crate) struct SecretBody {
    value: String,
}

pub(crate) async fn secret_put(
    State(api): State<Api>,
    Path(name): Path<String>,
    Json(b): Json<SecretBody>,
) -> Response {
    secret_change(api, &name, Some(&b.value)).await
}

pub(crate) async fn secret_delete(State(api): State<Api>, Path(name): Path<String>) -> Response {
    secret_change(api, &name, None).await
}

/// Secret `name` set, or deleted (`None`); the modules take the change at once.
async fn secret_change(api: Api, name: &str, value: Option<&str>) -> Response {
    let sup = match settings_sup(&api) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match crate::link::settings::set_secret(sup.state(), name, value) {
        Ok(()) => {
            // (Off the runtime: a reload reads files and writes the outbox, a disk sync.)
            let _ = tokio::task::spawn_blocking(move || sup.reload()).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => bad(e),
    }
}

// ---- streams over the link (idn-link.md §L.9.3)

/// `GET /streams/{service}?class=realtime|normal|bulk` (idn-link.md §L.9.3): the site's
/// service opened over the link in `class` (normal when left out, 400 for another word),
/// then the WebSocket's binary messages are its bytes; a text message `{"class": ...}`
/// sends the program's bytes after it in that class (the site's side keeps its own),
/// answered `{"class", "at"}`; another text message is answered `{"error"}`.
pub(crate) async fn stream_ws(
    State(api): State<Api>,
    Path(service): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let class = match q.get("class") {
        None => idn_link::stream::Class::Normal,
        Some(c) => match idn_link::stream::class_from(c) {
            Some(c) => c,
            None => return err(StatusCode::BAD_REQUEST, idn_link::stream::CLASS_REFUSED),
        },
    };
    crate::link::streams_ws::websocket(api.node.clone(), service, class, ws).await
}

// ---- the storage locations (crate::storage)

/// `f` run on this machine's storage locations, off the async threads (a disk, a remote);
/// `in_site`: whether the machine is in a site.
async fn storage_do(
    api: Api,
    f: impl FnOnce(&Arc<crate::storage::NodeStorage>, bool) -> std::io::Result<serde_json::Value>
    + Send
    + 'static,
) -> Response {
    let sup = match settings_sup(&api) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let in_site = api.node.status().site.is_some();
    let r = tokio::task::spawn_blocking(move || f(sup.storage(), in_site))
        .await
        .unwrap_or_else(|e| Err(idn_common::err::other(e)));
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(e),
    }
}

pub(crate) async fn storage_list(State(api): State<Api>) -> Response {
    storage_do(api, |s, _| Ok(s.locations().list_json())).await
}

pub(crate) async fn storage_add(
    State(api): State<Api>,
    Json(v): Json<serde_json::Value>,
) -> Response {
    storage_do(api, move |s, in_site| s.add(&v, in_site)).await
}

pub(crate) async fn storage_change(
    State(api): State<Api>,
    Path(id): Path<String>,
    Json(v): Json<serde_json::Value>,
) -> Response {
    storage_do(api, move |s, in_site| s.change(&id, &v, in_site)).await
}

pub(crate) async fn storage_remove(State(api): State<Api>, Path(id): Path<String>) -> Response {
    storage_do(api, move |s, _| s.remove(&id)).await
}

pub(crate) async fn storage_test(State(api): State<Api>, Path(id): Path<String>) -> Response {
    storage_do(api, move |s, _| s.test(&id)).await
}

pub(crate) async fn storage_recovery(
    State(api): State<Api>,
    Json(v): Json<serde_json::Value>,
) -> Response {
    storage_do(api, move |s, in_site| s.recovery_export(&v, in_site)).await
}

pub(crate) async fn storage_live(
    State(api): State<Api>,
    Json(v): Json<serde_json::Value>,
) -> Response {
    storage_do(api, move |s, in_site| s.live(&v, in_site)).await
}

// ---- the carrier (idn-node.md §N.12)

/// The carrier registered: `{product, key, run, version}`, or `{}` for none.
pub(crate) async fn carrier_get(State(api): State<Api>) -> Response {
    let sup = match settings_sup(&api) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match crate::update::carrier(sup.state()) {
        Some(c) => Json(serde_json::json!({
            "product": c.product, "key": c.key, "run": c.run, "version": c.version,
        }))
        .into_response(),
        None => Json(serde_json::json!({})).into_response(),
    }
}

#[cfg(test)]
mod refusal_tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    /// A storage that gives no answer in time isn't a fault of this program's; an id in use
    /// is the caller's, and an error of the system's stays a failure.
    #[test]
    fn a_failed_change_is_answered_by_whose_fault_it_is() {
        let of = |k: ErrorKind| bad(Error::new(k, "why")).status().as_u16();
        assert_eq!(of(ErrorKind::TimedOut), 504);
        assert_eq!(of(ErrorKind::AlreadyExists), 400);
        assert_eq!(of(ErrorKind::InvalidInput), 400);
        assert_eq!(of(ErrorKind::Other), 500);
        let gone = io_fail(Error::new(ErrorKind::NotFound, "why"));
        assert_eq!(gone.status().as_u16(), 500);
    }
}

#[cfg(test)]
mod caller_tests {
    use super::*;
    use crate::link::client::{LinkConfig, runtime};
    use std::io::{Read as _, Write as _};

    /// The start of a request to `at` and of its answer, the connection kept: a header of
    /// its own in `more`.
    fn ask(
        at: SocketAddr,
        method: &str,
        path: &str,
        token: &str,
        more: &str,
        body: &str,
    ) -> (u16, std::net::TcpStream) {
        let mut s = std::net::TcpStream::connect(at).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: {at}\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n{more}\r\n{body}",
            body.len()
        )
        .unwrap();
        // `HTTP/1.1 ` and the status.
        let mut start = [0u8; 12];
        s.read_exact(&mut start).unwrap();
        let status = std::str::from_utf8(&start[9..]).unwrap().parse().unwrap();
        (status, s)
    }

    /// Who the local API lets in: nobody whose address it doesn't know, for the Node's own
    /// values no program, and for the desktop worker's channel its own token, which opens
    /// nothing else, one worker at a time.
    #[test]
    fn each_caller_gets_its_own_part_of_the_local_api() {
        let d = idn_common::testing::TempDir::new("local-api-callers");
        let node = LinkClient::start(LinkConfig {
            state_dir: d.to_path_buf(),
            name: "callers".into(),
            version: "test".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let sup = crate::link::modules::Supervisor::start(node.clone(), d.to_path_buf());
        let token = "an-api-token-of-a-test";
        let listen = |known: bool| {
            let commands = tokio::sync::mpsc::channel(1).1;
            let r = router_with(node.clone(), token.into(), commands, Some(sup.clone()));
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.set_nonblocking(true).unwrap();
            let at = l.local_addr().unwrap();
            runtime().spawn(async move {
                let l = tokio::net::TcpListener::from_std(l).unwrap();
                let _ = match known {
                    true => serve(l, r, std::future::pending()).await,
                    // (Without the peers' addresses, as a program serving it by itself.)
                    false => axum::serve(l, r).await,
                };
            });
            at
        };
        let close = "Connection: close\r\n";
        let own = r#"[{"name":"plc/speed","value":1}]"#;
        let unknown = listen(false);
        assert_eq!(ask(unknown, "POST", "/values", token, close, own).0, 403);

        let at = listen(true);
        let values = |token: &str, name: &str| {
            let body =
                format!(r#"[{{"name":"plc/speed","value":1}},{{"name":"{name}","value":1}}]"#);
            ask(at, "POST", "/values", token, close, &body).0
        };
        for name in ["node/update", "node/name", "health/disk"] {
            assert_eq!(values(token, name), 403, "{name}");
        }
        for name in ["plc/node/speed", "nodes/one"] {
            let status = values(token, name);
            assert!(!matches!(status, 401 | 403), "{name}: {status}");
        }

        let upgrade = "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                       Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
        let worker = |token: &str| ask(at, "GET", "/remote/worker", token, upgrade, "");
        let own_token = worker_token_of(token);
        assert_eq!(
            values(&own_token, "plc/x"),
            401,
            "the worker's opens no more"
        );
        assert_eq!(worker("another").0, 401);
        assert_eq!(worker("").0, 401);
        if cfg!(windows) {
            // (There the service hands its worker a secret of its own.)
            assert_eq!(worker(&own_token).0, 401);
        } else {
            let (status, first) = worker(&own_token);
            assert_eq!(status, 101);
            let has = || sup.remote().has_worker();
            idn_common::testing::wait_for("the worker", Duration::from_secs(10), has);
            assert_eq!(worker(&own_token).0, 409, "one at a time");
            assert_eq!(worker(token).0, 409);
            drop(first);
            idn_common::testing::wait_for("its end", Duration::from_secs(10), || !has());
        }
        sup.stop();
        node.stop();
    }
}
