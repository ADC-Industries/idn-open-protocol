//! The Site Manager's HTTP side (idn-site-manager.md §SM.11): `/healthz`, the WebSocket link at `/idn/link`
//! (what a Cloudflare Tunnel points at), and the application's API under `/api`, with an
//! API key as a bearer token. No pages: the application is the UI (a screen session's
//! pictures come over a WebSocket opened with a one-time ticket, drawn by the application).

use crate::link::server::{Role, SiteManager};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use idn_web::{self as web, TrustedProxies};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;

mod api;
mod dead;
mod files;
mod remote;
mod sidecar;
mod site;
mod storage;
mod streams;
mod updates;
pub(crate) mod voice;
use api::*;
use dead::*;
use remote::*;
use site::*;
use updates::*;

#[derive(Clone)]
struct App {
    sm: SiteManager,
    key: std::sync::Arc<String>,
    /// The screen sessions' one-time tickets ([`ScreenTickets`]).
    tickets: std::sync::Arc<ScreenTickets>,
    /// Whose forwarded-address headers this router believes.
    trust: std::sync::Arc<TrustedProxies>,
    /// The storage locations ([`storage`]), for a sidecar or an application's endpoint;
    /// `None`: the LAN API has them.
    storage: Option<std::sync::Arc<idn_storage::Storage>>,
    /// Voice's routes are mounted at `/voice` here (phones are told this origin).
    voice_here: bool,
}

/// Put into a request's extensions by a program that calls these routes in process for itself
/// (never by a connection, which can't): what is held back from an endpoint's callers
/// ([`Config::storage_folders`](crate::link::server::Config::storage_folders)) isn't from it.
#[derive(Debug, Clone, Copy)]
pub struct HostCall;

/// How [`router_opts`] builds the routes.
#[derive(Debug, Clone)]
pub struct RouterOptions {
    /// IDN Voice (§SM.12) at `/voice`, started here with its own ports (a sidecar's),
    /// unless `voice_routes` gives the Site Manager's own.
    pub voice: bool,
    /// The Site Manager's Voice, already running ([`crate::host`]): its routes mounted at
    /// `/voice` (one Voice per Site Manager).
    pub voice_routes: Option<Router>,
    /// Whose forwarded-address headers are believed.
    pub trust: TrustedProxies,
}

/// The HTTP port served: `router` on `listener` (bound by the caller), each request
/// knowing its peer's address, until `true` is sent on the stop returned (connections
/// still open then finish). TCP_NODELAY: Voice's packets (§V.8) and the API's live
/// updates go at once, not held by Nagle until the last one is acknowledged (up to 40 ms,
/// profile round 8); little unsent in the socket ([`idn_open_protocol::mux::limit_unsent`]),
/// so a link's realtime streams pass its bulk ones on the WebSocket. Call on a runtime.
pub fn serve(
    listener: tokio::net::TcpListener,
    router: Router,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    use axum::serve::ListenerExt as _;
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
        idn_open_protocol::mux::limit_unsent(tcp);
    });
    let (go, mut gone) = tokio::sync::watch::channel(false);
    let served = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = gone.wait_for(|g| *g).await;
        })
        .await
    });
    (go, served)
}

/// The routes (see [`SiteManager::router`]): Voice's too unless the sidecar turned it
/// off.
pub fn router(sm: SiteManager, api_key: String) -> Router {
    let voice = sm.voice_served();
    router_with(sm, api_key, voice)
}

/// The routes, Voice's only with `voice`. Proxies trusted: loopback and `IDN_TRUST_PROXY`
/// ([`TrustedProxies::from_env`]).
pub fn router_with(sm: SiteManager, api_key: String, voice: bool) -> Router {
    router_opts(
        sm,
        api_key,
        RouterOptions {
            voice,
            voice_routes: None,
            trust: TrustedProxies::from_env(),
        },
    )
}

/// The routes, as `opts` says. The MQTT broker's routes only when the Site Manager isn't a
/// sidecar (a sidecar's inbox goes to the event stream).
pub fn router_opts(sm: SiteManager, api_key: String, opts: RouterOptions) -> Router {
    let mqtt = sm.sidecar().is_none();
    let trust = std::sync::Arc::new(opts.trust);
    let locations = sm.sidecar().is_some().then(|| storage::of(&sm));
    let mut app = App {
        storage: locations,
        sm,
        key: std::sync::Arc::new(api_key),
        tickets: Default::default(),
        trust: trust.clone(),
        voice_here: false,
    };
    let mut r = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/site", get(site).put(site_put))
        .route(
            "/api/remote-access",
            get(remote_access).put(remote_access_put),
        )
        .route("/api/reach", get(reach))
        .route("/api/voice", get(voice_info))
        .route("/api/token", post(api::engine_token))
        .route("/api/machines/{fp}/values", get(machine_values))
        .route(idn_link::transport::WS_PATH, get(link))
        .route("/api/tokens", post(mint).get(tokens))
        .route("/api/tokens/{id}", delete(withdraw))
        .route("/api/waiting", get(waiting))
        .route("/api/tokens/{id}/admit", post(admit))
        .route("/api/tokens/{id}/refuse", post(refuse))
        .route("/api/machines", get(machines))
        .route("/api/machines/{fp}/revoke", post(revoke))
        .route("/api/machines/{fp}/command", post(command))
        .route("/api/machines/{fp}/to", get(down_list).post(send_to))
        .route("/api/machines/{fp}/to/{id}", delete(down_drop))
        // Large files (idn-link.md §L.9.2): uploads streamed to disk, machines' files, offers.
        .route("/api/files", get(files::files_list))
        .route(
            "/api/files/{id}",
            get(files::file_get)
                .put(files::file_put)
                .delete(files::file_delete),
        )
        .route("/api/machines/{fp}/files", post(files::machine_file))
        .route("/api/inbox", get(inbox))
        .route("/api/inbox/{seq}/done", post(inbox_done))
        .route("/api/requests/{id}/answer", post(request_answer))
        .route("/api/modules", get(modules))
        .route(
            "/api/modules/{scope}/{name}",
            axum::routing::put(module_put).delete(module_delete),
        )
        .route("/api/audit", get(audit))
        .route("/api/dead-letters", get(dead_list).post(dead_refuse))
        .route("/api/dead-letters/{n}", get(dead_one))
        .route("/api/dead-letters/{n}/retry", post(dead_retry))
        .route("/api/dead-letters/{n}/resolve", post(dead_resolve))
        .route("/api/commands", get(held_commands))
        .route("/api/commands/{id}", delete(held_cancel))
        // Updates (idn-site-manager.md §SM.9): releases (a file of tens of MB, streamed to disk after the
        // role is checked: release_put), offers, pins, rollback.
        .route("/api/releases", get(releases_list).put(release_put))
        // The carrying applications' release keys (admins; audited).
        .route(
            "/api/releases/keys",
            get(release_keys_get).put(release_keys_put),
        )
        .route("/api/releases/{product}/{version}", delete(release_delete))
        .route("/api/updates", get(updates_get).post(updates_offer))
        .route("/api/updates/stop", post(updates_stop))
        .route("/api/machines/{fp}/rollback", post(machine_rollback))
        .route("/api/machines/{fp}/pin", post(machine_pin))
        .route("/api/machines/{fp}/logs", post(machine_logs))
        .route("/api/machines/{fp}/identify", post(machine_identify))
        .route("/api/machines/{fp}/restart", post(machine_restart))
        .route("/api/machines/{fp}/link-test", post(machine_link_test))
        .route("/api/machines/{fp}/tags", axum::routing::put(machine_tags))
        .route("/api/machines/{fp}/chat", post(chat_send))
        // A machine's service over the link, as a WebSocket (idn-link.md §L.9.3).
        .route(
            "/api/machines/{fp}/streams/{service}",
            get(streams::machine_stream),
        )
        // A machine's display API, forwarded over its link (idn-link.md §L.9.5).
        .route(
            "/api/machines/{fp}/display/{*path}",
            axum::routing::any(streams::machine_display).layer(
                axum::extract::DefaultBodyLimit::max(idn_link::http::MAX_BODY),
            ),
        )
        // Remote support (idn-site-manager.md §SM.10): users, screen sessions, and a
        // session's WebSocket (opened with the one-time ticket `screen_start` gives).
        .route("/api/users", get(users).post(user_set))
        .route("/api/users/{name}", delete(user_remove))
        .route("/api/screens", get(screens))
        .route("/api/machines/{fp}/screen", post(screen_start))
        .route("/api/machines/{fp}/monitors", get(machine_monitors))
        .route("/api/screen/{session}/stop", post(screen_stop))
        .route("/api/screen/{session}/ws", get(screen_ws))
        // The sidecar's (idn-site-manager-sidecar.md): the event stream, refusals,
        // snapshots, revocations, health, the journal.
        .route("/api/stream", get(sidecar::stream))
        .route("/api/inbox/{seq}/reject", post(sidecar::inbox_reject))
        .route("/api/snapshot", post(sidecar::snapshot))
        .route("/api/revocations", get(sidecar::revocations))
        .route("/api/revocations/apply", post(sidecar::revocations_apply))
        .route("/api/health", get(sidecar::health))
        .route("/api/events", get(sidecar::events));
    if mqtt {
        r = r.route("/mqtt", get(mqtt_ws));
    }
    if app.storage.is_some() {
        r = r
            .route("/api/storage", get(storage::list).post(storage::add))
            .route(
                "/api/storage/{id}",
                axum::routing::put(storage::put).delete(storage::remove),
            )
            .route("/api/storage/{id}/test", post(storage::test));
    }
    // IDN Voice (§SM.12) at /voice: the Site Manager's own, or (a sidecar's) started here.
    let voice_routes = match opts.voice_routes {
        Some(v) => Some(v),
        None if opts.voice => voice::start(&app),
        None => None,
    };
    if let Some(v) = voice_routes {
        r = r.nest_service("/voice", v);
        app.voice_here = true;
    }
    // An address with no route: the one error format too (axum's own answers an empty
    // 404). The router's trusted proxies go with each request, for
    // `remote` (which the handlers call with the request's parts, not the state).
    r.fallback(|| async { err(StatusCode::NOT_FOUND, "no such page") })
        .layer(axum::middleware::map_response(idn_web::axum::json_errors))
        .layer(axum::middleware::from_fn(with_request_line))
        .layer(axum::Extension(trust))
        .with_state(app)
}

tokio::task_local! {
    /// The request being answered (`METHOD /path`), for the audit of a refusal.
    static REQUEST_LINE: String;
    /// Where the request being answered came from and its client (`X-IDN-Client`), for
    /// the audit: every change over this API is written with them, as over the LAN API.
    static REQUEST_FROM: (String, String);
}

/// The longest client name the audit keeps (`X-IDN-Client`).
const CLIENT_CHARS: usize = 64;

/// Runs the request with its method and path, its address and client at hand
/// ([`REQUEST_LINE`], [`REQUEST_FROM`]): a handler's refusal by role ([`require`]) and
/// every change it audits are written with them.
async fn with_request_line(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let line = format!("{} {}", req.method(), req.uri().path());
    let h = req.headers();
    let peer = match req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
    {
        Some(c) => {
            let trust = req
                .extensions()
                .get::<std::sync::Arc<TrustedProxies>>()
                .cloned()
                .unwrap_or_default();
            remote_with(&trust, h, c.0)
        }
        None => "unknown".into(),
    };
    let client = client_of(h);
    REQUEST_FROM
        .scope((peer, client), REQUEST_LINE.scope(line, next.run(req)))
        .await
}

/// The client a request names (`X-IDN-Client`), as the audit keeps it.
pub(crate) fn client_of(h: &HeaderMap) -> String {
    h.get("x-idn-client")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(CLIENT_CHARS)
        .collect()
}

/// Where the request being answered came from and its client, for the audit; empty
/// outside a request of this API (a machine's own change, a task of the Site Manager's).
pub(crate) fn request_from() -> (String, String) {
    REQUEST_FROM.try_with(Clone::clone).unwrap_or_default()
}

/// Where a request came from: the connection's address (when the server was started with
/// it), else unknown; a tunnel's or proxy's header only when the connection is from one
/// this router trusts ([`TrustedProxies`], which every router's requests carry). Anyone
/// can send those headers, and the login limit counts by this address.
fn remote(h: &HeaderMap, parts: &axum::http::request::Parts) -> String {
    let Some(peer) = parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0)
    else {
        return "unknown".into();
    };
    // (Not there only for a request that didn't come through `router_opts`: loopback
    // alone, never more than asked.)
    let trust = parts
        .extensions
        .get::<std::sync::Arc<TrustedProxies>>()
        .cloned()
        .unwrap_or_default();
    remote_with(&trust, h, peer)
}

/// Where a request from `peer` came from, believing `trust`'s headers only.
fn remote_with(trust: &TrustedProxies, h: &HeaderMap, peer: std::net::SocketAddr) -> String {
    web::client_ip(h, peer.ip(), |ip| trust.trusts(ip)).to_string()
}

async fn link(
    State(app): State<App>,
    headers: HeaderMap,
    parts: axum::http::request::Parts,
    ws: WebSocketUpgrade,
) -> Response {
    let from = match parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
    {
        Some(c) => remote_with(&app.trust, &headers, c.0),
        None => "unknown".into(),
    };
    // (The address's limit, before anything is upgraded: `IDN_LINK_PER_ADDRESS`.)
    if app.sm.link_refused(&from) {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many links from this address",
        );
    }
    ws.protocols([idn_link::transport::WS_PROTOCOL])
        .max_message_size(1 << 20)
        .on_upgrade(move |socket| async move { app.sm.link_ws(socket, from).await })
}

/// Where phones find Voice (§SM.12), as the LAN API's `GET /api/v1/voice` says it: any
/// caller (a viewer reads it), or a valid token for Voice itself (`app:voice`: a phone
/// refreshing it). Its addresses: the origin this request came by first (Voice at
/// `/voice` here), then the configured ones. `{"enabled": false}` when the Site Manager's
/// Voice isn't running.
async fn voice_info(
    State(app): State<App>,
    h: HeaderMap,
    parts: axum::http::request::Parts,
) -> Response {
    if !authorised(&app, &h) {
        // A token for Voice (its check reads the users file: off the runtime's workers).
        let given = web::bearer(&h)
            .filter(|t| t.starts_with(idn_open_protocol::trust::token::PREFIX))
            .map(str::to_owned);
        let Some(t) = given else {
            return refused(&h);
        };
        let sm = app.sm.clone();
        let ok = tokio::task::spawn_blocking(move || {
            crate::voice::voice_token_ok(sm.authority(), sm.site_users(), &t)
        })
        .await
        .unwrap_or(false);
        if !ok {
            return refused(&h);
        }
    }
    // Its `Host`, or an HTTP/2 request's `:authority`.
    let host = h
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| parts.uri.authority().map(|a| a.as_str().to_owned()));
    let reached = if app.voice_here {
        let https = parts
            .extensions
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .is_some_and(|c| web::came_by_https(&h, c.0.ip(), false, |ip| app.trust.trusts(ip)));
        crate::voice::reached_origin(host.as_deref(), https)
    } else {
        None
    };
    let found = app.sm.voice_found();
    // (Off the runtime's workers: a Voice stopping meanwhile may be let go here last.)
    let v = tokio::task::spawn_blocking(move || {
        crate::voice::info(found.as_ref(), host.as_deref(), reached.as_deref())
    })
    .await
    .unwrap_or_else(|_| serde_json::json!({"enabled": false}));
    Json(v).into_response()
}

/// Whether the request carries the API key (`Authorization: Bearer …`, compared in
/// constant time): the application's (a sidecar's contract), a full administrator.
fn api_key_given(app: &App, h: &HeaderMap) -> bool {
    key_given(&app.key, h)
}

/// Whether `h` carries `key` as its bearer token (compared in constant time).
pub(crate) fn key_given(key: &str, h: &HeaderMap) -> bool {
    let given = web::bearer(h).unwrap_or("");
    idn_open_protocol::trust::proto::same_secret(given.as_bytes(), key.as_bytes())
}

/// Who a request is (§SM.3, §SM.11), from its `Authorization: Bearer …`: the API key
/// ([`LINK_KEY_CALLER`], a full administrator), or a named API key or access token for
/// the Site Manager's API ([`crate::tokens::SITE_API`]) with its role. Its role and the
/// name its changes are audited under; `None`: neither.
pub(crate) fn caller(sm: &SiteManager, key: &str, h: &HeaderMap) -> Option<(Role, String)> {
    if key_given(key, h) {
        return Some((Role::Admin, LINK_KEY_CALLER.into()));
    }
    let given = web::bearer(h)?;
    if !given.starts_with(idn_open_protocol::trust::token::PREFIX) {
        return None;
    }
    sm.token_caller(given)
}

/// Any caller ([`caller`]), whatever its role: may read.
fn authorised(app: &App, h: &HeaderMap) -> bool {
    caller(&app.sm, &app.key, h).is_some()
}

/// A request's caller (§SM.3, §SM.11), found once for the request ([`caller`]): their
/// role, and the name what they change is audited under, the same name from the check to
/// the audit however long the request takes (a second look after a
/// command's wait could name the API key). Taken as an extractor before a body
/// (`Json`, `Bytes`, `String`): a request with no key or token is answered 401 before its
/// body is read.
pub(super) struct Caller {
    role: Role,
    name: String,
    /// The program the endpoint is in, for itself ([`HostCall`]).
    host: bool,
}

impl Caller {
    /// At least `need`; else the response to send back. A caller whose role is too low
    /// is audited (`refused`, with the request's method and path, the role it has and the
    /// one needed, §SM.3.2).
    #[allow(clippy::result_large_err)] // the Err is an axum Response, returned straight on.
    fn need(&self, app: &App, need: Role) -> Result<(), Response> {
        if self.role >= need {
            return Ok(());
        }
        let path = REQUEST_LINE.try_with(Clone::clone).unwrap_or_default();
        app.sm.audit_refused(
            &self.name,
            serde_json::json!({ "path": path, "role": self.role.as_str(),
                "needs": need.as_str() }),
        );
        Err(err(StatusCode::FORBIDDEN, "your role can't do that"))
    }
}

/// Any caller with a key or token; one with neither is answered 401 and isn't audited
/// (anyone can knock).
impl axum::extract::FromRequestParts<App> for Caller {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        app: &App,
    ) -> Result<Caller, Response> {
        match caller(&app.sm, &app.key, &parts.headers) {
            Some((role, name)) => Ok(Caller {
                role,
                name,
                host: parts.extensions.get::<HostCall>().is_some(),
            }),
            None => Err(refused(&parts.headers)),
        }
    }
}

/// Requires a caller of at least `need` ([`Caller::need`]): the caller, or the response to
/// send back (401 with no key or token).
#[allow(clippy::result_large_err)] // the Err is an axum Response, returned straight on.
fn require(app: &App, h: &HeaderMap, need: Role) -> Result<Caller, Response> {
    let Some((role, name)) = caller(&app.sm, &app.key, h) else {
        return Err(refused(h));
    };
    let c = Caller {
        role,
        name,
        host: false,
    };
    c.need(app, need)?;
    Ok(c)
}

/// What machines sent left out of `v` (a journal event, a dead letter) for a caller below
/// Operator: a viewer sees that a request came or an item was refused, not its payload
/// (`payload`, `payload_b64`; a dead letter's item, `text`), as `/api/inbox` and the
/// machines' values are an operator's to read (§SM.3.2). A journal event's `text` is
/// its line for people, kept ([`crate::journal::without_payload`]).
pub(crate) fn hidden_for_viewer(v: &mut serde_json::Value) {
    if v.get("msg").and_then(|m| m.as_str()) == Some("event") {
        return crate::journal::without_payload(v);
    }
    if let Some(o) = v.as_object_mut() {
        let mut had = false;
        for k in ["payload", "payload_b64", "text"] {
            had |= o.remove(k).is_some();
        }
        if had {
            o.insert("payload_hidden".into(), true.into());
        }
    }
}

/// The name the application's own API key (`IDN_API_KEY`, else `<folder>/api.key`) is
/// audited under: the `key:<id>` of the named keys, its id `link` as the API key list has
/// it (named "IDN_API_KEY" there, §SM.3).
pub const LINK_KEY_CALLER: &str = "key:link";

/// An error answer: `{"ok": false, "error": why, "code"}` as JSON with `status`, the one error
/// format of every IDN program's HTTP API (the shared `idn_web::axum`).
/// Every refusal and failure of the Site Manager's API goes through it; a success
/// without a body stays an empty 204.
pub(crate) use idn_web::axum::err;

/// An operation's refusal or failure ([`crate::site_api::ApiError`]) in the one error
/// format, with the code and the status the LAN API answers it with.
pub(crate) fn api_err(e: &crate::site_api::ApiError) -> Response {
    let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    idn_web::axum::refused(status, e.code(), e.message())
}

/// Not allowed: 401.
fn refused(_h: &HeaderMap) -> Response {
    err(
        StatusCode::UNAUTHORIZED,
        "an API key, a named key or an access token for the Site Manager's API needed",
    )
}

/// A failure by its kind, with the status the LAN API gives it
/// ([`crate::site_api::ApiError`]'s one map: invalid input 400, permission denied 403, not
/// found 404, not connected 503, timed out 504, anything else 500).
fn fail(e: std::io::Error) -> Response {
    api_err(&crate::site_api::ApiError::from(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A viewer's copy of a request event or a dead letter: what came, not what it held.
    #[test]
    fn a_viewer_sees_no_payloads() {
        let mut ev = crate::journal::complete(serde_json::json!({"event": "request",
            "request": "ab", "item_type": "recipe", "name": "Batch 1",
            "payload": {"secret": 1}}));
        hidden_for_viewer(&mut ev);
        assert!(ev.get("payload").is_none(), "{ev}");
        assert_eq!(ev["payload_hidden"], true);
        assert_eq!(ev["item_type"], "recipe");
        assert_eq!(ev["type"], "event");
        // (An event's line for people kept.)
        assert_eq!(ev["text"], "Batch 1: request");
        let mut online = crate::journal::complete(serde_json::json!({"event": "online"}));
        hidden_for_viewer(&mut online);
        assert!(
            online.get("payload_hidden").is_none() && online["text"] == "online",
            "{online}"
        );
        let mut dead = serde_json::json!({"n": 3, "text": "the item", "kept": true});
        hidden_for_viewer(&mut dead);
        assert!(dead.get("text").is_none() && dead["kept"] == true, "{dead}");
        let mut plain = serde_json::json!({"event": "online"});
        hidden_for_viewer(&mut plain);
        assert!(plain.get("payload_hidden").is_none(), "{plain}");
    }
}
