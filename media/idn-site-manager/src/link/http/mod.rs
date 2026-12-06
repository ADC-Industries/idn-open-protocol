//! The Site Manager's HTTP side (idn-site-manager.md §SM.11): `/healthz`, the WebSocket link at `/idn/link`
//! (what a Cloudflare Tunnel points at), and the application's API under `/api`, with an
//! API key as a bearer token. No pages but the embeddable screen viewer (`/screen`, opened
//! with a one-time ticket): the application is the UI.

use crate::link::server::{Role, SiteManager};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use idn_open_protocol::web::{self, TrustedProxies};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;

mod api;
mod dead;
mod files;
mod remote;
mod sidecar;
mod site;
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
    /// The screen viewer's one-time tickets ([`ScreenTickets`]).
    tickets: std::sync::Arc<ScreenTickets>,
    /// Whose forwarded-address headers this router believes.
    trust: std::sync::Arc<TrustedProxies>,
}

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
    let app = App {
        sm,
        key: std::sync::Arc::new(api_key),
        tickets: Default::default(),
        trust: trust.clone(),
    };
    let mut r = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/site", get(site).put(site_put))
        .route("/api/machines/{fp}/values", get(machine_values))
        .route(idn_link::transport::WS_PATH, get(link))
        .route("/api/tokens", post(mint).get(tokens))
        .route("/api/tokens/{id}", delete(withdraw))
        .route("/api/machines", get(machines))
        .route("/api/machines/{fp}/revoke", post(revoke))
        .route("/api/machines/{fp}/command", post(command))
        .route("/api/machines/{fp}/to", post(send_to))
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
        .route("/api/releases/keys", get(release_keys_get).put(release_keys_put))
        .route("/api/releases/{product}/{version}", delete(release_delete))
        .route("/api/updates", get(updates_get).post(updates_offer))
        .route("/api/machines/{fp}/rollback", post(machine_rollback))
        .route("/api/machines/{fp}/pin", post(machine_pin))
        .route("/api/machines/{fp}/logs", post(machine_logs))
        .route("/api/machines/{fp}/tags", axum::routing::put(machine_tags))
        .route("/api/machines/{fp}/chat", post(chat_send))
        // A machine's service over the link, as a WebSocket (idn-link.md §L.9.3).
        .route("/api/machines/{fp}/streams/{service}", get(streams::machine_stream))
        // Remote support (idn-site-manager.md §SM.10): users, screen sessions, and the screen viewer (a page
        // to embed, opened with the one-time ticket `screen_start` gives).
        .route("/api/users", get(users).post(user_set))
        .route("/api/users/{name}", delete(user_remove))
        .route("/api/screens", get(screens))
        .route("/api/machines/{fp}/screen", post(screen_start))
        .route("/api/screen/{session}/stop", post(screen_stop))
        .route("/api/screen/{session}/ws", get(screen_ws))
        .route("/screen", get(screen_page))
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
        r = r
            .route("/api/mqtt-users", post(mqtt_user).get(mqtt_users))
            .route("/api/mqtt-users/{name}", delete(mqtt_user_remove))
            .route("/mqtt", get(mqtt_ws));
    }
    // IDN Voice (§SM.12) at /voice: the Site Manager's own, or (a sidecar's) started here.
    let voice_routes = match opts.voice_routes {
        Some(v) => Some(v),
        None if opts.voice => voice::start(&app),
        None => None,
    };
    if let Some(v) = voice_routes {
        r = r.nest_service("/voice", v);
    }
    // An address with no route: the one error format too (axum's own answers an empty
    // 404; bug run 2026-12-02). The router's trusted proxies go with each request, for
    // `remote` (which the handlers call with the request's parts, not the state).
    r.fallback(|| async { err(StatusCode::NOT_FOUND, "no such page") })
        .layer(axum::middleware::map_response(idn_voice::http::json_errors))
        .layer(axum::middleware::from_fn(with_request_line))
        .layer(axum::Extension(trust))
        .with_state(app)
}

tokio::task_local! {
    /// The request being answered (`METHOD /path`), for the audit of a refusal.
    static REQUEST_LINE: String;
}

/// Runs the request with its method and path at hand ([`REQUEST_LINE`]): a handler's
/// refusal by role ([`require`]) is audited with them.
async fn with_request_line(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let line = format!("{} {}", req.method(), req.uri().path());
    REQUEST_LINE.scope(line, next.run(req)).await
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
    let tls = app.sm.tls();
    ws.protocols([idn_link::transport::WS_PROTOCOL])
        .max_message_size(1 << 20)
        .on_upgrade(move |socket| async move {
            match idn_link::transport::accept_ws(socket, tls, from.clone()).await {
                Ok(l) => app.sm.link(l).await,
                Err(e) => idn_open_protocol::log::log(&format!(
                    "site manager: WebSocket link from {from}: {e}"
                )),
            }
        })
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
/// (`api`, a full administrator), or a named API key or access token for the Site
/// Manager's API ([`crate::tokens::SITE_API`]) with its role. Its role and the name its
/// changes are audited under; `None`: neither.
pub(crate) fn caller(sm: &SiteManager, key: &str, h: &HeaderMap) -> Option<(Role, String)> {
    if key_given(key, h) {
        return Some((Role::Admin, "api".into()));
    }
    let given = web::bearer(h)?;
    if !given.starts_with(idn_open_protocol::trust::token::PREFIX) {
        return None;
    }
    sm.token_caller(given)
}

/// Any caller ([`caller`]), whatever its role: may read.
fn authorised(app: &App, h: &HeaderMap) -> bool {
    role_of(app, h).is_some()
}

/// The role for a request ([`caller`]). `None` without a key or token.
fn role_of(app: &App, h: &HeaderMap) -> Option<Role> {
    caller(&app.sm, &app.key, h).map(|(r, _)| r)
}

/// Requires at least `need`; the response to send back when the role is too low. A
/// caller whose role is too low is audited (`refused`, with the request's method and
/// path, the role it has and the one needed, §SM.3.2); one with no key or token isn't
/// (anyone can knock).
#[allow(clippy::result_large_err)] // the Err is an axum Response, returned straight on.
fn require(app: &App, h: &HeaderMap, need: Role) -> Result<Role, Response> {
    match caller(&app.sm, &app.key, h) {
        Some((r, _)) if r >= need => Ok(r),
        Some((r, who)) => {
            let path = REQUEST_LINE.try_with(Clone::clone).unwrap_or_default();
            app.sm.audit_refused(
                &who,
                serde_json::json!({ "path": path, "role": r.as_str(),
                    "needs": need.as_str() }),
            );
            Err(err(StatusCode::FORBIDDEN, "your role can't do that"))
        }
        None => Err(refused(h)),
    }
}

/// What machines sent left out of `v` (a journal event, a dead letter) for a caller below
/// Operator: a viewer sees that a request came or an item was refused, not its payload
/// (`payload`, `payload_b64`, `text`), as `/api/inbox` and the machines' values are an
/// operator's to read (§SM.3.2).
pub(crate) fn without_payload(v: &mut serde_json::Value) {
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

/// The caller's name for the audit: the API key is "api", a token its user (a named key
/// `key:<id>`).
fn who(app: &App, h: &HeaderMap) -> String {
    caller(&app.sm, &app.key, h)
        .map(|(_, n)| n)
        .unwrap_or_else(|| "api".into())
}

/// An error answer: `{"ok": false, "error": why}` as JSON with `status`, the one error
/// format of every IDN program's HTTP API (Media's `web::Response::json_err`; was plain
/// text here until 2026-12-02). Every refusal and failure of the Site Manager's and the
/// Node's local API goes through it; a success without a body stays an empty 204.
pub(crate) fn err(status: StatusCode, why: impl std::fmt::Display) -> Response {
    (
        status,
        Json(serde_json::json!({"ok": false, "error": why.to_string()})),
    )
        .into_response()
}

/// Not allowed: 401.
fn refused(_h: &HeaderMap) -> Response {
    err(
        StatusCode::UNAUTHORIZED,
        "an API key, a named key or an access token for the Site Manager's API needed",
    )
}

fn fail(e: std::io::Error) -> Response {
    let code = match e.kind() {
        std::io::ErrorKind::NotConnected => StatusCode::SERVICE_UNAVAILABLE,
        std::io::ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    err(code, e)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A viewer's copy of a request event or a dead letter: what came, not what it held.
    #[test]
    fn a_viewer_sees_no_payloads() {
        let mut ev = serde_json::json!({"event": "request", "request": "ab", "type": "recipe",
            "payload": {"secret": 1}});
        without_payload(&mut ev);
        assert!(ev.get("payload").is_none(), "{ev}");
        assert_eq!(ev["payload_hidden"], true);
        assert_eq!(ev["type"], "recipe");
        let mut dead = serde_json::json!({"n": 3, "text": "the item", "kept": true});
        without_payload(&mut dead);
        assert!(dead.get("text").is_none() && dead["kept"] == true, "{dead}");
        let mut plain = serde_json::json!({"event": "online"});
        without_payload(&mut plain);
        assert!(plain.get("payload_hidden").is_none(), "{plain}");
    }
}
