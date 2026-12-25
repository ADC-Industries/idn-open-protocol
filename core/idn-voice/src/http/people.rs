//! People over HTTP (§V.13.9): the site's program signs a person in (its own dispatcher in
//! a browser, a driver on a shared tablet), changes them and withdraws them; and signing
//! in by a connection's first message, the WebSocket's (`?auth=first`, for browsers,
//! which can't set a header on a WebSocket) and the link's `auth` frame alike. Every
//! change is audited; credentials are never logged.

use super::{
    OverTls, admin, as_admin, asked_here, bad, err, identify, not_here, safe_for_handsets,
};
use crate::Voice;
use crate::hub::Who;
use crate::model::Driver;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use idn_common::code::{Code, Refusal};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::{IpAddr, SocketAddr};

pub(super) fn routes(r: Router<Voice>) -> Router<Voice> {
    r.route("/api/person", post(put))
        .route("/api/person/{id}", delete(remove))
        .route("/api/people", get(list))
}

/// Why a person's credential is refused (the WebSocket's and the link's word).
pub(crate) const NOT_A_PERSON: &str = "not a sign-in of this site (withdrawn, replaced or expired)";

/// Why a credential that crosses HTTPS only (a handset's, a person's, a site token) is
/// refused over plain HTTP.
pub(crate) fn https_only(v: &Voice) -> String {
    let to = if v.cfg.cert_sha256.is_some() {
        " (this server's HTTPS port)"
    } else {
        ""
    };
    format!("handsets only over HTTPS{to}")
}

#[derive(Deserialize)]
struct PersonGiven {
    /// Who they are: `id`, `name`, `roles`, `channels`, `talk_default`, `direct`.
    #[serde(flatten)]
    who: Driver,
    #[serde(default)]
    dispatch: bool,
}

#[derive(Deserialize)]
struct PersonBody {
    person: PersonGiven,
    /// How long the credential works, seconds; left out: the site's `person_ttl_s`.
    ttl_s: Option<u64>,
    /// `keep`: given again, the credential it had stays (its sessions with it); `new`
    /// (the default): a new one.
    credential: Option<String>,
}

/// `POST /api/person {person, ttl_s, credential}`: the site's program signs a person in,
/// or changes them ([`crate::hub::Hub::person_put`]).
async fn put(
    State(v): State<Voice>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Json(b): Json<PersonBody>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers).await {
        Ok(u) => u,
        Err(e) => return e,
    };
    // (A credential comes back in the answer: never over plain HTTP on the network.)
    if !safe_for_handsets(&v, &headers, peer.ip(), tls.is_some()) {
        return super::needs_https(&v);
    }
    let keep = match b.credential.as_deref() {
        None | Some("new") => false,
        Some("keep") => true,
        Some(_) => return bad("credential: new or keep"),
    };
    let hub = v.hub.clone();
    let done = tokio::task::spawn_blocking(move || {
        hub.person_put(b.person.who, b.person.dispatch, b.ttl_s, keep, &who.name)
    })
    .await
    .unwrap_or_else(|_| Err("the person couldn't be kept".into()));
    match done {
        Ok(r) => Json(r).into_response(),
        Err(e) => bad(e),
    }
}

/// `DELETE /api/person/{id}`: forgotten, its sessions ended.
async fn remove(State(v): State<Voice>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers).await {
        Ok(u) => u,
        Err(e) => return e,
    };
    let hub = v.hub.clone();
    let done = tokio::task::spawn_blocking(move || hub.person_remove(&id, &who.name))
        .await
        .unwrap_or_else(|_| Err("the person couldn't be removed".into()));
    match done {
        Ok(()) => Json(json!({})).into_response(),
        Err(e) if e.starts_with("no person") => err(StatusCode::NOT_FOUND, e),
        Err(e) => bad(e),
    }
}

/// `GET /api/people`: every person the program signed in, with their sessions on now.
async fn list(State(v): State<Voice>, headers: HeaderMap) -> Response {
    as_admin(v, headers, |v, _, _| {
        Json(json!(v.hub.people_list())).into_response()
    })
    .await
}

/// Who an `auth` message signed in, and a handset's way back to its session.
pub(crate) struct SignIn {
    pub who: Who,
    pub resume: Option<String>,
    pub have: Option<String>,
}

/// A connection's first message, if it is an `auth` (§12): the one way in for a
/// connection that signs in by its first message.
pub(crate) fn auth_message(first: Option<Value>) -> Result<Value, Refusal> {
    first
        .filter(|a| a["t"] == "auth")
        .ok_or_else(|| Code::BadRequest.why("the first frame is auth"))
}

/// Who an `auth` message signs in: its `credential` taken as the WebSocket's Bearer is
/// ([`identify`], asked off the runtime: the store, the host's users, a round trip on
/// Postgres); a handset's `resume` and `have`. `https`: whether the connection crossed
/// HTTPS (the link's QUIC, this server's TLS, a trusted tunnel's) or the site takes such
/// credentials over plain HTTP: a credential that crosses HTTPS only is refused
/// otherwise.
pub(crate) async fn sign_in(v: &Voice, auth: &Value, https: bool) -> Result<SignIn, Refusal> {
    let credential = auth["credential"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let v2 = v.clone();
    let (kind, who) = tokio::task::spawn_blocking(move || identify(&v2, &credential))
        .await
        .unwrap_or(Err(super::NOT_OURS))
        .map_err(|why| Code::NotSignedIn.why(why))?;
    if kind.needs_https() && !https {
        return Err(Code::NotAllowed.why(https_only(v)));
    }
    let resume = auth["resume"]
        .as_str()
        .map(str::to_owned)
        .filter(|_| who.handset.is_some());
    let have = auth["have"]
        .as_str()
        .map(str::to_owned)
        .filter(|_| resume.is_some());
    Ok(SignIn { who, resume, have })
}

/// `GET /ws?auth=first`: the WebSocket upgraded without a sign-in, which comes as its
/// first message ([`crate::ws::signing_in`]). Counted among the connections not yet signed
/// in, at most the site's `auth_waiting` in all and `auth_waiting_per_address` from one
/// address (behind a trusted proxy, the client's; IPv6 by its /64): one more is refused
/// (429), so the upgrade can't hold sockets open.
pub(super) fn auth_first(
    v: Voice,
    headers: &HeaderMap,
    peer: IpAddr,
    tls: bool,
    given: &str,
    up: WebSocketUpgrade,
) -> Response {
    if given != "first" {
        return bad("auth: first, or left out");
    }
    let host = v.hub.host.clone();
    let client = idn_web::client_ip(headers, peer, |p| host.trusted_proxy(p));
    let set = v.hub.settings();
    let Ok(waiting) = v.hub.signing_in.take_with(
        client,
        set.auth_waiting as usize,
        set.auth_waiting_per_address as usize,
    ) else {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many connections signing in; try again in a moment",
        );
    };
    let https = safe_for_handsets(&v, headers, peer, tls);
    up.max_message_size(crate::link::MAX_FRAME)
        .on_upgrade(move |socket| crate::ws::signing_in(v, socket, peer, client, https, waiting))
}
