//! The Site Manager's HTTP side (idn-site-manager.md §SM.11): `/healthz`, the WebSocket link at `/idn/link`
//! (what a Cloudflare Tunnel points at), and the application's API under `/api`, with an
//! API key as a bearer token. No pages: the application is the UI (a screen session's
//! pictures come over a WebSocket opened with a one-time ticket, drawn by the application).

use crate::link::server::{Role, SiteManager};
use crate::ops::link_needs;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post, put};
use axum::{Json, Router};
use idn_common::code::{Code, Refusal};
use idn_web::{self as web, TrustedProxies};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;

mod api;
mod app_data;
mod conns;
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
pub use conns::{HTTP_CONNECTIONS, HTTP_PER_ADDRESS, HttpLimits, http_refused, serve_until};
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
    /// Voice's routes are mounted at `/voice` here (phones are told this origin once it runs).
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
    /// The Site Manager's Voice, already started ([`crate::host`]): its routes mounted at
    /// `/voice` (one Voice per Site Manager).
    pub voice_routes: Option<Router>,
    /// Whose forwarded-address headers are believed.
    pub trust: TrustedProxies,
}

/// The most bytes of one message on a machine's WebSocket link, whose client nobody has
/// vouched for until the TLS inside is up: the link writes a TLS record (16 KB) at a time.
const LINK_WS_MESSAGE: usize = 128 << 10;

/// The HTTP port served: `router` on `listener` (bound by the caller), each request
/// knowing its peer's address, until `true` is sent on the stop returned (connections
/// still open then finish). TCP_NODELAY: Voice's packets (§V.8) and the API's live
/// updates go at once, not held by Nagle until the last one is acknowledged (up to 40 ms,
/// profile round 8); little unsent in the socket ([`idn_open_protocol::mux::limit_unsent`]),
/// so a link's realtime streams pass its bulk ones on the WebSocket. Within the environment's
/// limits ([`HttpLimits::from_env`]). Call on a runtime.
pub fn serve(
    listener: tokio::net::TcpListener,
    router: Router,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    serve_with(listener, router, HttpLimits::from_env())
}

/// [`serve`], within `limits`.
pub fn serve_with(
    listener: tokio::net::TcpListener,
    router: Router,
    limits: HttpLimits,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let (go, mut gone) = tokio::sync::watch::channel(false);
    let served = tokio::spawn(serve_until(listener, router, limits, async move {
        let _ = gone.wait_for(|g| *g).await;
    }));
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
    // What the table (`crate::ops`) doesn't hold: sockets, each with an access of its own, and
    // a machine's display API passed on as it is.
    let mut r = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route(idn_link::transport::WS_PATH, get(link))
        // A machine's display API, forwarded over its link (idn-link.md §L.9.5).
        .route(
            "/api/machines/{fp}/display/{*path}",
            axum::routing::any(streams::machine_display).layer(
                axum::extract::DefaultBodyLimit::max(idn_link::http::MAX_BODY),
            ),
        )
        // A screen session's WebSocket, opened with the one-time ticket `screen_start` gives
        // (idn-site-manager.md §SM.10).
        .route("/api/screen/{session}/ws", get(screen_ws))
        // The sidecar's event stream (idn-site-manager-sidecar.md), for the API key.
        .route("/api/stream", get(sidecar::stream));
    if mqtt {
        r = r.route("/mqtt", get(mqtt_ws));
    }
    r = with_operations(r, app.storage.is_some());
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

/// `r` with the routes of the operations in the table (`crate::ops`); those of the storage
/// locations only where they are `storage`'s here.
fn with_operations(mut r: Router<App>, storage: bool) -> Router<App> {
    for (name, door) in crate::ops::link_doors() {
        if name.starts_with("storage.") && !storage {
            continue;
        }
        // (Routes of one path, each with a method of its own, are joined by the router.)
        if let Some(h) = handler(door.0, name) {
            r = r.route(door.1, h);
        }
    }
    r
}

/// What answers the operation `name` by `method` here.
fn handler(method: &str, name: &str) -> Option<MethodRouter<App>> {
    Some(match (method, name) {
        ("GET", "storage.locations") => get(storage::list),
        ("POST", "storage.location_add") => post(storage::add),
        ("PUT", "storage.location_change") => put(storage::put),
        ("DELETE", "storage.location_remove") => delete(storage::remove),
        ("POST", "storage.location_test") => post(storage::test),
        ("POST", "snapshot") => post(sidecar::snapshot),
        ("GET", "users") => get(users),
        ("POST", "user") => post(user_set),
        ("DELETE", "user") => delete(user_remove),
        ("POST", "token") => post(engine_token),
        ("POST", "tokens") => post(mint),
        ("GET", "tokens") => get(tokens),
        ("DELETE", "tokens") => delete(withdraw),
        ("POST", "token_admit") => post(admit),
        ("POST", "token_refuse") => post(refuse),
        ("GET", "waiting") => get(waiting),
        ("GET", "machines") => get(machines),
        ("POST", "revoke") => post(revoke),
        ("GET", "revocations") => get(sidecar::revocations),
        ("POST", "revocations_apply") => post(sidecar::revocations_apply),
        ("PUT", "tags") => put(machine_tags),
        ("POST", "restart") => post(machine_restart),
        ("POST", "identify") => post(machine_identify),
        ("POST", "logs") => post(machine_logs),
        ("POST", "link_test") => post(machine_link_test),
        ("POST", "command") => post(command),
        ("GET", "values") => get(machine_values),
        ("POST", "chat") => post(chat_send),
        ("GET", "streams") => get(streams::machine_stream),
        ("POST", "update") => post(updates_offer),
        ("POST", "update/stop") => post(updates_stop),
        ("GET", "updates") => get(updates_get),
        ("POST", "rollback") => post(machine_rollback),
        ("POST", "pin") => post(machine_pin),
        ("GET", "releases") => get(releases_list),
        ("PUT", "releases") => put(release_put),
        ("DELETE", "release/delete") => delete(release_delete),
        ("GET", "release_keys") => get(release_keys_get),
        ("PUT", "release_keys") => put(release_keys_put),
        ("GET", "site") => get(site),
        ("PUT", "site") => put(site_put),
        ("GET", "remote_access") => get(remote_access),
        ("PUT", "remote_access") => put(remote_access_put),
        ("GET", "reach") => get(reach),
        ("GET", "voice") => get(voice_info),
        ("GET", "voice_sessions") => get(app_data::sessions),
        ("POST", "voice_data") => post(app_data::push),
        ("GET", "voice_push") => get(app_data::pushed),
        ("POST", "voice_data_answer") => post(app_data::answer),
        ("GET", "modules") => get(modules),
        ("PUT", "modules") => put(module_put),
        ("DELETE", "modules") => delete(module_delete),
        ("GET", "audit") => get(audit),
        ("GET", "events") => get(sidecar::events),
        ("GET", "health") => get(sidecar::health),
        ("GET", "inbox") => get(inbox),
        ("POST", "inbox_done") => post(inbox_done),
        ("POST", "inbox_reject") => post(sidecar::inbox_reject),
        ("POST", "request_answer") => post(request_answer),
        ("GET", "dead_letters") => get(dead_list),
        ("POST", "dead_letters") => post(dead_refuse),
        ("GET", "dead_letter") => get(dead_one),
        ("POST", "dead_letter_retry") => post(dead_retry),
        ("POST", "dead_letter_resolve") => post(dead_resolve),
        ("GET", "commands") => get(held_commands),
        ("DELETE", "commands") => delete(held_cancel),
        ("GET", "to_machine") => get(down_list),
        ("POST", "to_machine") => post(send_to),
        ("DELETE", "to_machine") => delete(down_drop),
        ("GET", "files") => get(files::files_list),
        ("GET", "file") => get(files::file_get),
        ("PUT", "file") => put(files::file_put),
        ("DELETE", "file") => delete(files::file_delete),
        ("POST", "file_offer") => post(files::machine_file),
        ("GET", "screens") => get(screens),
        ("POST", "screen") => post(screen_start),
        ("GET", "monitors") => get(machine_monitors),
        ("POST", "screen_stop") => post(screen_stop),
        _ => return None,
    })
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
    // (Too many upgraded already whose TLS inside isn't done.)
    if !app.sm.link_has_room(&from) {
        return idn_web::axum::refused(
            StatusCode::SERVICE_UNAVAILABLE,
            idn_web::Code::Busy,
            "busy: too many links being set up; try again",
        );
    }
    ws.protocols([idn_link::transport::WS_PROTOCOL])
        // (Anyone's until the TLS inside: a message is a part of a TLS record's bytes.)
        .max_message_size(LINK_WS_MESSAGE)
        .max_frame_size(LINK_WS_MESSAGE)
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

/// How often the right to what stays open is looked at again ([`Holder::until_ended`]).
const HOLDER_LOOK_EVERY: Duration = Duration::from_secs(2);

/// Who holds something that stays open after its request (a screen session, a stream into a
/// machine): what their right to it is asked by while it lasts. (No `Debug`: the token is a
/// secret.)
#[derive(Clone)]
struct Holder {
    /// The access token or named key it was opened with; `None`: the application's own API
    /// key, which nothing withdraws while the Site Manager runs.
    token: Option<String>,
    /// The role it takes.
    need: Role,
}

impl Holder {
    /// Whoever made the request with the headers `h`, for what takes the role `need`.
    fn of(app: &App, h: &HeaderMap, need: Role) -> Holder {
        Holder {
            token: (!key_given(&app.key, h)).then(|| web::bearer(h).unwrap_or_default().to_owned()),
            need,
        }
    }

    /// Why what they hold ends now (§SM.3.2); `None`: it goes on. Signed out, removed or their
    /// password or role changed (their tokens are withdrawn then), the token or named key at
    /// its end or taken back, or their role too low for it. Users that can't be read now end it
    /// too, as they refuse a new one. (From memory, but for a look at whether the users' file
    /// changed.)
    fn ended(&self, sm: &SiteManager) -> Option<Refusal> {
        let token = self.token.as_deref()?;
        let Some(now) = sm.site_api_token(token) else {
            return Some(Code::NotSignedIn.why("you aren't signed in any more: this ends"));
        };
        (now.role < self.need)
            .then(|| Code::NotAllowed.why("your role can't do that any more: this ends"))
    }

    /// Waits until their right ends ([`ended`](Self::ended), asked at once and then every
    /// [`HOLDER_LOOK_EVERY`]): why.
    async fn until_ended(&self, sm: &SiteManager) -> Refusal {
        let mut look = tokio::time::interval(HOLDER_LOOK_EVERY);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            look.tick().await;
            if let Some(why) = self.ended(sm) {
                return why;
            }
        }
    }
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

    /// Every route in the table has its handler here, and no two are the same.
    #[test]
    fn every_operations_route_is_answered() {
        for (name, door) in crate::ops::link_doors() {
            assert!(
                handler(door.0, name).is_some(),
                "{name}: {} {}",
                door.0,
                door.1
            );
        }
        let _ = with_operations(Router::new(), true);
    }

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

    /// Every route of the table asks its caller's role itself: with no key or token it is
    /// 401, and 403 for each role below the one the table gives, before anything is looked
    /// up or done; so are a machine's display API and a screen session that controls. A
    /// caller of the least role isn't refused for its role.
    #[test]
    fn every_route_refuses_a_role_below_its_own() {
        use crate::link::server::{Config, OffSite, SidecarOptions};
        use idn_open_protocol::trust::token::Scope;
        use tungstenite::client::IntoClientRequest as _;
        let d = idn_common::testing::TempDir::new("idn-sm-http-roles");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // (An application's endpoint: it has every route, the storage locations' too.)
        let (sm, port, stop, served) = rt.block_on(async {
            let sm = SiteManager::start(Config {
                data_dir: d.join("site"),
                endpoint: Some(SidecarOptions {
                    revocations_first: false,
                    voice: false,
                    voice_elsewhere: false,
                    messaging: None,
                    voice_https: Some(None),
                }),
                off_site: OffSite {
                    stun: Vec::new(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
            let api = router_with(sm.clone(), "the-key".into(), false);
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            let (stop, served) = serve(l, api);
            (sm, port, stop, served)
        });
        let token = |scope: Scope| {
            let engine = crate::tokens::SITE_API;
            sm.authority()
                .issue_token("app:x", "app:x", engine, "*", scope, 600)
                .unwrap()
                .0
        };
        let (viewer, operator) = (token(Scope::Read), token(Scope::Control));
        let auth = |t: &str| ("Authorization".to_owned(), format!("Bearer {t}"));
        let call = |method: &str, path: &str, t: &str, body: &serde_json::Value| {
            let sent = (method != "GET").then(|| body.to_string());
            let (status, out) = idn_web::httpc::request(
                method,
                &format!("http://127.0.0.1:{port}{path}"),
                &[auth(t), ("Content-Type".into(), "application/json".into())],
                sent.as_deref().map(str::as_bytes),
                false,
                Duration::from_secs(30),
            )
            .unwrap();
            let v: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
            (status, v["error"].as_str().unwrap_or_default().to_owned())
        };
        // (A WebSocket's request: refused before it is one.)
        let socket = |path: &str, t: &str| {
            let tcp = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut req = format!("ws://127.0.0.1:{port}{path}")
                .into_client_request()
                .unwrap();
            req.headers_mut()
                .insert("authorization", format!("Bearer {t}").parse().unwrap());
            match tungstenite::client(req, tcp) {
                Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r))) => {
                    r.status().as_u16()
                }
                Ok(_) => 101,
                Err(e) => panic!("{path}: {e}"),
            }
        };
        // What each handler reads as its body, so the answer is the role's and not the body's.
        let body = |method: &str, name: &str| match (method, name) {
            (_, "tags" | "request_answer" | "remote_access") => serde_json::json!({}),
            ("POST", "user") => serde_json::json!({"name": "x"}),
            ("POST", "update") => serde_json::json!({"product": "x", "version": "1.0.0"}),
            _ => serde_json::json!({
                "id": "x", "name": "x", "file": "x", "text": "x", "type": "x", "topic": "t",
                "payload": "x", "path": "/nowhere", "status": "ok", "pinned": false,
                "keys": [], "fingerprints": []
            }),
        };
        let why = "your role can't do that";
        for (name, door) in crate::ops::link_doors() {
            // (A number wherever a path has a part to fill in: some are.)
            let path: Vec<&str> = door
                .1
                .split('/')
                .map(|p| if p.starts_with('{') { "7" } else { p })
                .collect();
            let (method, path, b) = (door.0, path.join("/"), body(door.0, name));
            let told = format!("{name}: {method} {path}");
            if name == "streams" {
                assert_eq!(socket(&path, ""), 401, "{told}");
                assert_eq!(socket(&path, &viewer), 403, "{told}");
                assert_ne!(socket(&path, &operator), 403, "{told}");
                continue;
            }
            assert_eq!(call(method, &path, "", &b).0, 401, "{told}");
            for (role, t) in [
                (Role::Viewer, viewer.as_str()),
                (Role::Operator, operator.as_str()),
            ] {
                let (status, e) = call(method, &path, t, &b);
                if role < door.2 {
                    assert_eq!(
                        (status, e.as_str()),
                        (403, why),
                        "{told}, a {}",
                        role.as_str()
                    );
                } else {
                    assert!(status != 401 && e != why, "{told}, a {}", role.as_str());
                }
            }
        }
        let none = serde_json::json!({});
        for (path, b) in [
            ("/api/machines/7/display/api/v1/info", none.clone()),
            (
                "/api/machines/7/screen",
                serde_json::json!({"control": true}),
            ),
        ] {
            assert_eq!(call("POST", path, "", &b).0, 401, "{path}");
            let refused = call("POST", path, &viewer, &b);
            assert_eq!(refused, (403, why.to_owned()), "{path}");
            assert_ne!(call("POST", path, &operator, &b).1, why, "{path}");
        }
        // The event stream is the application's own key's.
        for t in ["", viewer.as_str(), operator.as_str()] {
            assert_eq!(socket("/api/stream", t), 401);
        }
        assert_eq!(socket("/api/stream", "the-key"), 101);
        rt.block_on(async {
            let within = Duration::from_secs(4);
            let _ = tokio::time::timeout(within, sm.shutdown()).await;
            let _ = stop.send(true);
            let _ = tokio::time::timeout(within, served).await;
        });
    }

    /// The setup checker reads the reach status by the names it is given out with: each
    /// field it goes by comes through, whether all is well or nothing is.
    #[test]
    fn the_setup_checker_reads_the_reach_status() {
        use crate::link::server::{Reach, Reached};
        use idn_doctor::{Group, Options, Report, SiteSource, Status, ids};
        let run = |reach: &Reach,
                   ddns: &crate::link::ddns::Status,
                   tunnel: &crate::link::tunnel::Status|
         -> Report {
            let status = serde_json::json!({"reach": reach, "ddns": ddns, "tunnel": tunnel});
            idn_doctor::run(&Options {
                groups: Some(vec![Group::OffSite]),
                use_node: false,
                site: Some(SiteSource::Status(status)),
                door_timeout: std::time::Duration::from_millis(50),
                ..Options::default()
            })
        };
        let said = |r: &Report, id: &str, subject: Option<&str>| {
            let c = r.check(id, subject).unwrap_or_else(|| panic!("no {id}"));
            (c.status, c.explanation.clone())
        };
        // (Every address on this machine, with nothing at it: the checker tries them.)
        let mut reach = Reach {
            quic: true,
            public: vec!["127.0.0.1:1".into()],
            stun: vec!["stun.example:3478".into()],
            learned: Some("[::1]:2".parse().unwrap()),
            learned_ms: 1,
            learned_v4: Some("127.0.0.1:3".parse().unwrap()),
            learned_v4_ms: 1,
            portmap: true,
            mapped: Some("127.0.0.1:4".into()),
            mapped_via: Some(idn_nat::portmap::Via::NatPmp),
            mapped_until_ms: 1,
            ..Reach::default()
        };
        reach.services.machine_link = Reached::Yes;
        reach.services.voice = Reached::ViaWebsocket;
        let mut ddns = crate::link::ddns::Status {
            provider: "duckdns".into(),
            hosts: vec!["site.example.com".into()],
            address: Some("127.0.0.1".into()),
            updated_ms: Some(1),
            ..Default::default()
        };
        let mut tunnel = crate::link::tunnel::Status::default();
        tunnel.mode = "token".into();
        tunnel.address = Some("wss://link.example.com/idn/link".into());
        tunnel.connected = true;
        let r = run(&reach, &ddns, &tunnel);
        let f = r.facts.off_site.as_ref().expect("the off-site facts");
        assert!(f.quic);
        assert_eq!(f.learned.as_deref(), Some("[::1]:2"));
        assert_eq!(f.learned_v4.as_deref(), Some("127.0.0.1:3"));
        assert_eq!(f.forwarded, ["127.0.0.1:1"]);
        assert_eq!(f.mapped.as_deref(), Some("127.0.0.1:4"));
        assert_eq!(f.mapped_via.as_deref(), Some("nat-pmp"));
        assert_eq!(f.tunnel_connected, Some(true));
        assert_eq!(f.ddns_address.as_deref(), Some("127.0.0.1"));
        let (st, why) = said(&r, ids::OFFSITE_TUNNEL, None);
        assert_eq!(st, Status::Ok, "{why}");
        assert!(why.contains("token") && why.contains("wss://link.example.com"));
        for (service, want) in [
            ("machine_link", Status::Ok),
            ("voice", Status::Warning),
            ("site_media", Status::Failed),
        ] {
            let (st, why) = said(&r, ids::OFFSITE_SERVICE, Some(service));
            assert_eq!(st, want, "{service}: {why}");
        }

        // What went wrong comes through in its own words.
        reach.public.clear();
        reach.mapped = None;
        reach.portmap_error = Some("the router refused".into());
        reach.stun_error = Some("no answer from STUN".into());
        reach.site_media.on = true;
        reach.site_media.error = Some("no encoder".into());
        ddns.error = Some("wrong token".into());
        tunnel.connected = false;
        tunnel.restarts = 2;
        tunnel.error = Some("no such tunnel".into());
        let r = run(&reach, &ddns, &tunnel);
        for (id, subject, words) in [
            (ids::OFFSITE_PUBLIC, None, "no answer from STUN"),
            (ids::OFFSITE_PORT, None, "the router refused"),
            (ids::OFFSITE_DDNS, None, "site.example.com: wrong token"),
            (ids::OFFSITE_TUNNEL, None, "no such tunnel"),
            (ids::OFFSITE_TUNNEL, None, "2 times"),
            (ids::OFFSITE_SERVICE, Some("site_media"), "no encoder"),
        ] {
            let (st, why) = said(&r, id, subject);
            assert_ne!(st, Status::Ok, "{id}: {why}");
            assert!(why.contains(words), "{id}: {why}");
        }
    }
}
