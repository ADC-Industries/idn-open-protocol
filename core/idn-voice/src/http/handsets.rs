//! Handsets over HTTP (§V.13): enrolment with a code (the app), the administrators' and
//! the site program's handset list, codes and credentials, the driver assignment, and
//! SOS alerts. Every change is audited; credentials and codes are never logged.

use super::{
    Admin, NoOther, OverTls, answer_of, bad, body_of, failed, needs_https, off_runtime,
    refusal_response, safe_for_handsets, says_https, whole_body,
};
use crate::Voice;
use crate::model::{AtExpiry, Driver};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::time::Duration;

/// The administrators' routes (`http::admin_routes`).
pub(super) fn routes(r: Router<Voice>) -> Router<Voice> {
    r.route("/api/handsets", get(list).post(add))
        .route(
            "/api/handsets/{handset}",
            axum::routing::put(update).delete(remove),
        )
        .route("/api/handsets/{handset}/code", post(new_code))
        .route("/api/handsets/{handset}/credential", post(new_credential))
        .route("/api/handsets/{handset}/revoke", post(revoke))
        .route("/api/handsets/{handset}/reinstate", post(reinstate))
        .route("/api/handsets/{handset}/talk", post(talk))
        .route("/api/driver", post(driver))
        .route("/api/sos", get(sos_list))
        .route("/api/sos/{id}/ack", post(sos_ack))
}

/// The one route that asks for neither the page's header nor a sign-in: the code is the
/// permission.
pub(super) fn enrol_route() -> Router<Voice> {
    Router::new()
        .route("/api/enrol", post(enrol))
        .route_layer(axum::middleware::from_fn(whole_body))
}

fn not_found(why: impl ToString) -> Response {
    super::err(StatusCode::NOT_FOUND, why)
}

/// The answer when a handset wasn't revoked or removed (`action`), audited when the store
/// failed: the handset still signs in, and somebody wanted it not to.
fn still_there(v: &Voice, by: &str, action: &str, key: &str, e: Refusal) -> Response {
    if e.code == Code::Internal {
        v.hub
            .host
            .audit(by, action, json!({"handset": key.trim(), "error": e.text}));
    }
    refusal_response(e)
}

/// An `at_expiry` as given: `Ok(None)` left out; `Err` (why) one that isn't.
fn at_expiry_of(given: Option<&str>) -> Result<Option<AtExpiry>, &'static str> {
    match given {
        None => Ok(None),
        Some(s) => AtExpiry::parse(s)
            .map(Some)
            .ok_or("at_expiry: revoke or delete"),
    }
}

/// This server's address as the request reached it: `https` when it came by HTTPS (over
/// its own TLS, or behind a proxy that says so: [`says_https`], worked out by the
/// caller), else `http`; the Host header; the base path.
fn reached_as(v: &Voice, headers: &HeaderMap, https: bool) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?.trim();
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c == '/') {
        return None;
    }
    let scheme = if https { "https" } else { "http" };
    Some(format!("{scheme}://{host}{}", v.cfg.base))
}

/// The addresses a handset is told: the one it came by first, then the configured ones.
fn urls(v: &Voice, first: Option<String>) -> Vec<String> {
    let mut out: Vec<String> = first.into_iter().collect();
    for u in v.urls() {
        if !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

/// The site's certificate fingerprint as the QR code's `fp` (64 hex digits).
fn fp_param(v: &Voice) -> Option<String> {
    v.cert_sha256().map(|f| f.replace(':', ""))
}

#[derive(Deserialize, Default)]
struct CodeBody {
    /// The address to put in the QR code (`https://192.168.1.5:29203/voice`); else the
    /// first configured one, else the one this request came by.
    #[serde(default)]
    url: Option<String>,
}

/// A request's `url` (an address of this server to put in the answer), none for none given;
/// `Err`: it can't be one. (It was passed over, and the handset was given another address.)
fn wanted_url(want: Option<String>) -> Result<Option<String>, &'static str> {
    let Some(want) = want else {
        return Ok(None);
    };
    let u = want.trim().trim_end_matches('/');
    let ok = (u.starts_with("https://") || u.starts_with("http://"))
        && u.len() <= 300
        && !u.chars().any(|c| c.is_whitespace() || c == '?' || c == '#');
    if ok {
        Ok(Some(u.to_owned()))
    } else {
        Err("url: this server's address as the handset reaches it, https://HOST[:PORT]/PATH")
    }
}

/// A new enrolment code's answer: the code, its link and QR code. `want`: the request's
/// `url` ([`wanted_url`]).
fn code_answer(
    v: &Voice,
    headers: &HeaderMap,
    https: bool,
    want: Option<String>,
    h: &crate::model::Handset,
    code: &str,
) -> Response {
    let known = v.urls();
    let base = want
        .or_else(|| known.first().cloned())
        .or_else(|| reached_as(v, headers, https));
    let Some(base) = base else {
        return bad("no address for the QR code: give `url`");
    };
    let bare: String = code.chars().filter(char::is_ascii_alphanumeric).collect();
    let mut link = format!("{base}/api/enrol?code={bare}");
    if let Some(fp) = fp_param(v) {
        link += &format!("&fp={fp}");
    }
    // Voice over IDN's link (§V.14): its addresses (as `credential_answer`'s) and its
    // certificate's SHA-256.
    if let Some(o) = v.hub.link_offer() {
        let first = std::iter::once(base.as_str()).chain(known.iter().map(String::as_str));
        let addrs = crate::link::addrs_outside(o.port, first, &v.hub.link_outside()).join(",");
        link += &format!("&link={addrs}&link_fp={}", o.cert_sha256.replace(':', ""));
    }
    Json(json!({
        "handset": h.public(crate::hub::now_ms()),
        "code": code,
        "expires_ms": h.code_until_ms,
        "link": link,
        "qr": crate::web::qr_svg(&link),
    }))
    .into_response()
}

/// `want`: a request's `url` (§10; [`wanted_url`]), first in `urls` (and so first for the
/// link); else the one the request came by, then the configured ones.
fn credential_answer(
    v: &Voice,
    headers: &HeaderMap,
    https: bool,
    want: Option<String>,
    h: &crate::model::Handset,
    credential: &str,
) -> Response {
    let urls = urls(v, want.or_else(|| reached_as(v, headers, https)));
    // Voice over IDN's link (§V.14): each address's host at its UDP port (or as the door is
    // reached from outside there), the one it came by first, then the door's other outside
    // addresses; none where it isn't offered.
    let offer = v.hub.link_offer();
    let link = offer.as_ref().map_or(Vec::new(), |o| {
        crate::link::addrs_outside(
            o.port,
            urls.iter().map(String::as_str),
            &v.hub.link_outside(),
        )
    });
    let mut answer = json!({
        "handset": {"id": h.id, "name": h.name},
        "credential": credential,
        "urls": urls,
        "cert_sha256": v.cert_sha256(),
        "link": link,
        "link_cert_sha256": offer.as_ref().map(|o| o.cert_sha256.clone()),
    });
    // The TLS server name to send there (the site's name: on a door several sites
    // share, it picks this site's Voice).
    if let Some(name) = offer.and_then(|o| o.server_name) {
        answer["link_server_name"] = json!(name);
    }
    Json(answer).into_response()
}

#[derive(Deserialize)]
struct EnrolBody {
    code: String,
    /// What the app runs on (model, OS), shown to administrators.
    #[serde(default)]
    device: String,
}

/// `POST /api/enrol {code, device}`: the app's first contact. No sign-in: the code is the
/// administrator's word for it.
async fn enrol(
    State(v): State<Voice>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Json(b): Json<EnrolBody>,
) -> Response {
    let ip = peer.ip();
    let https = says_https(&headers, ip, tls.is_some());
    // (The credential comes back in the answer: never over plain HTTP on the network.)
    if !safe_for_handsets(&v, &headers, ip, tls.is_some()) {
        return needs_https(&v);
    }
    let set = v.hub.settings();
    // Counted by the client's address (behind the Site Manager's tunnel every app has the
    // tunnel's), as logins are.
    let from = idn_web::client_ip(&headers, ip, |p| v.hub.host.trusted_proxy(p));
    let tried =
        v.hub
            .enrols
            .lock_ok()
            .attempt(from, set.enrol_per_minute, set.enrol_all_per_minute);
    let Some(tried) = tried else {
        return super::err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many tries; wait a minute",
        );
    };
    // (Its record's write and the host's addresses: off the runtime.)
    off_runtime(v, headers, move |v, headers| {
        match v.hub.handset_enrol(&b.code, &b.device) {
            Ok((h, cred)) => {
                v.hub.enrols.lock_ok().succeeded(tried);
                v.hub.host.audit(
                    &format!("handset {}", h.name),
                    "voice.handset.enrol",
                    json!({"handset": h.id, "name": h.name, "device": h.device, "address": from.to_string()}),
                );
                credential_answer(v, headers, https, None, &h, &cred)
            }
            // (Its own code: a sign-in over plain HTTP is a 403 too, and another matter.)
            Err(e) if matches!(e.code, Code::CodeWrong | Code::Internal) => refusal_response(e),
            Err(e) => super::err(StatusCode::FORBIDDEN, e),
        }
    })
    .await
    .unwrap_or_else(failed)
}

async fn list(State(v): State<Voice>) -> Response {
    answer_of(v, move |v| {
        Json(json!(v.hub.handset_list())).into_response()
    })
    .await
}

#[derive(Deserialize)]
struct AddBody {
    name: String,
    /// `code` (default): an enrolment code and its QR to give the handset; `credential`:
    /// its credential at once (a program provisioning its own app).
    #[serde(default)]
    issue: Option<String>,
    #[serde(default)]
    url: Option<String>,
    /// When it expires (Unix ms, a time ahead); left out: never.
    #[serde(default)]
    expires_ms: Option<i64>,
    /// `revoke` (default) or `delete`: what its expiry does.
    #[serde(default)]
    at_expiry: Option<String>,
}

/// `POST /api/handsets {name, issue, url, expires_ms, at_expiry}`: a new handset with its
/// code or credential.
async fn add(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Json(b): Json<AddBody>,
) -> Response {
    answer_of(v, move |v| {
        let credential = match b.issue.as_deref().unwrap_or("code") {
            "code" => false,
            "credential" => true,
            _ => return bad("issue: code or credential"),
        };
        let at_expiry = match at_expiry_of(b.at_expiry.as_deref()) {
            Ok(a) => a.unwrap_or_default(),
            Err(e) => return bad(e),
        };
        // (Before the handset is made.)
        let url = match wanted_url(b.url) {
            Ok(u) => u,
            Err(e) => return bad(e),
        };
        let https = says_https(&headers, peer.ip(), tls.is_some());
        if credential && !safe_for_handsets(v, &headers, peer.ip(), tls.is_some()) {
            return needs_https(v);
        }
        let h = match v.hub.handset_add_expiring(&b.name, b.expires_ms, at_expiry) {
            Ok(h) => h,
            Err(e) => return refusal_response(e),
        };
        v.hub.host.audit(
            &who.name,
            "voice.handset.add",
            json!({
                "handset": h.id, "name": h.name,
                "issue": if credential { "credential" } else { "code" },
                "expires_ms": h.expires_ms, "at_expiry": h.at_expiry,
            }),
        );
        if credential {
            match v.hub.handset_issue(&h.id) {
                Ok((h, cred)) => credential_answer(v, &headers, https, url, &h, &cred),
                Err(e) => refusal_response(e),
            }
        } else {
            let hours = v.hub.settings().code_hours as u64;
            match v.hub.handset_code(&h.id, Duration::from_secs(hours * 3600)) {
                Ok((h, code)) => code_answer(v, &headers, https, url, &h, &code),
                Err(e) => refusal_response(e),
            }
        }
    })
    .await
}

/// `POST /api/handsets/{handset}/code {url}`: a new enrolment code (enrolling with it
/// replaces the handset's credential).
async fn new_code(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Path(key): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let https = says_https(&headers, peer.ip(), tls.is_some());
    answer_of(v, move |v| {
        // (A body is optional: `{"url"}`. Read before the old code stops working.)
        let body: CodeBody = match body_of(&body) {
            Ok(b) => b,
            Err(e) => return e,
        };
        let url = match wanted_url(body.url) {
            Ok(u) => u,
            Err(e) => return bad(e),
        };
        let hours = v.hub.settings().code_hours as u64;
        match v.hub.handset_code(&key, Duration::from_secs(hours * 3600)) {
            Ok((h, code)) => {
                v.hub.host.audit(
                    &who.name,
                    "voice.handset.code",
                    json!({"handset": h.id, "name": h.name}),
                );
                code_answer(v, &headers, https, url, &h, &code)
            }
            Err(e) => refusal_response(e),
        }
    })
    .await
}

/// `POST /api/handsets/{handset}/credential`: a new credential at once; the old one stops
/// working and its sessions end.
async fn new_credential(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Path(key): Path<String>,
) -> Response {
    let https = says_https(&headers, peer.ip(), tls.is_some());
    if !safe_for_handsets(&v, &headers, peer.ip(), tls.is_some()) {
        return needs_https(&v);
    }
    answer_of(v, move |v| match v.hub.handset_issue(&key) {
        Ok((h, cred)) => {
            v.hub.host.audit(
                &who.name,
                "voice.handset.credential",
                json!({"handset": h.id, "name": h.name}),
            );
            credential_answer(v, &headers, https, None, &h, &cred)
        }
        Err(e) => refusal_response(e),
    })
    .await
}

#[derive(Deserialize)]
struct UpdateBody {
    /// A new name; left out keeps it.
    #[serde(default)]
    name: Option<String>,
    /// When it expires (Unix ms, a time ahead): a number sets it, `null` clears it, left
    /// out keeps it.
    #[serde(default, deserialize_with = "super::given")]
    expires_ms: Option<Value>,
    /// `revoke` or `delete`: what its expiry does; left out keeps it.
    #[serde(default)]
    at_expiry: Option<String>,
}

/// `PUT /api/handsets/{handset} {name, expires_ms, at_expiry}`: each one given changed.
async fn update(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Path(key): Path<String>,
    Json(b): Json<UpdateBody>,
) -> Response {
    answer_of(v, move |v| {
        let expires = match &b.expires_ms {
            None => None,
            Some(Value::Null) => Some(None),
            Some(t) => match t.as_i64() {
                Some(t) => Some(Some(t)),
                None => return bad("expires_ms: a time (Unix ms) or null"),
            },
        };
        let at_expiry = match at_expiry_of(b.at_expiry.as_deref()) {
            Ok(a) => a,
            Err(e) => return bad(e),
        };
        if b.name.is_none() && expires.is_none() && at_expiry.is_none() {
            return bad("nothing to change: name, expires_ms or at_expiry");
        }
        let Some(before) = v.hub.handset_find(&key) else {
            return not_found("no such handset");
        };
        // (An expiry that can't be taken refused before the name changes.)
        if let Some(Some(t)) = expires
            && t <= crate::hub::now_ms()
        {
            return bad("expires_ms: a time ahead (Unix ms)");
        }
        let mut h = before.clone();
        if let Some(name) = &b.name {
            match v.hub.handset_rename(&h.id, name) {
                Ok(n) => {
                    v.hub.host.audit(
                        &who.name,
                        "voice.handset.rename",
                        json!({"handset": n.id, "from": before.name, "to": n.name}),
                    );
                    h = n;
                }
                Err(e) => return refusal_response(e),
            }
        }
        if expires.is_some() || at_expiry.is_some() {
            match v.hub.handset_expiry(&h.id, expires, at_expiry) {
                Ok(n) => {
                    v.hub.host.audit(
                        &who.name,
                        "voice.handset.expiry",
                        json!({
                            "handset": n.id, "name": n.name,
                            "expires_ms": n.expires_ms, "at_expiry": n.at_expiry,
                        }),
                    );
                    h = n;
                }
                Err(e) => return refusal_response(e),
            }
        }
        Json(h.public(crate::hub::now_ms())).into_response()
    })
    .await
}

/// `POST /api/handsets/{handset}/revoke`. 404 for no such handset; 500 when it isn't kept,
/// and the handset still signs in.
async fn revoke(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Path(key): Path<String>,
) -> Response {
    answer_of(v, move |v| match v.hub.handset_revoke(&key) {
        Ok(h) => {
            v.hub.host.audit(
                &who.name,
                "voice.handset.revoke",
                json!({"handset": h.id, "name": h.name}),
            );
            Json(h.public(crate::hub::now_ms())).into_response()
        }
        Err(e) => still_there(v, &who.name, "voice.handset.revoke_failed", &key, e),
    })
    .await
}

/// `POST /api/handsets/{handset}/reinstate`: a revoked handset active again with the
/// credential it had ([`crate::hub::Hub::handset_reinstate`]).
async fn reinstate(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Path(key): Path<String>,
) -> Response {
    answer_of(v, move |v| match v.hub.handset_reinstate(&key) {
        Ok(h) => {
            v.hub.host.audit(
                &who.name,
                "voice.handset.reinstate",
                json!({"handset": h.id, "name": h.name}),
            );
            Json(h.public(crate::hub::now_ms())).into_response()
        }
        Err(e) => refusal_response(e),
    })
    .await
}

#[derive(Deserialize)]
struct TalkBody {
    channel: u32,
    on: bool,
}

/// Its talk in one channel switched on or off ([`crate::hub::Hub::handset_talk`]).
async fn talk(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Path(key): Path<String>,
    Json(b): Json<TalkBody>,
) -> Response {
    answer_of(v, move |v| {
        match v.hub.handset_talk(&key, b.channel, b.on) {
            Ok(h) => {
                v.hub.host.audit(
                    &who.name,
                    "voice.handset.talk",
                    json!({"handset": h.id, "name": h.name, "channel": b.channel, "on": b.on}),
                );
                Json(h.public(crate::hub::now_ms())).into_response()
            }
            Err(e) => refusal_response(e),
        }
    })
    .await
}

/// `DELETE /api/handsets/{handset}`: answered as [`revoke`].
async fn remove(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Path(key): Path<String>,
) -> Response {
    answer_of(v, move |v| match v.hub.handset_remove(&key) {
        Ok(h) => {
            v.hub.host.audit(
                &who.name,
                "voice.handset.remove",
                json!({"handset": h.id, "name": h.name}),
            );
            Json(json!({})).into_response()
        }
        Err(e) => still_there(v, &who.name, "voice.handset.remove_failed", &key, e),
    })
    .await
}

#[derive(Deserialize)]
struct DriverBody {
    /// The handset's id or name.
    handset: String,
    /// The driver, or `null` (off shift).
    driver: Option<DriverGiven>,
}

/// A driver as given. (A field that isn't one of a driver's is refused by its name:
/// `dispatch`, a person's, was passed over.)
#[derive(Deserialize)]
struct DriverGiven {
    #[serde(flatten)]
    who: Driver,
    #[serde(flatten)]
    _other: NoOther,
}

/// `POST /api/driver {handset, driver}`: the site's program puts a driver on a handset,
/// or takes them off (`driver: null`). The body idn-voice.md §V.13.4 gives.
async fn driver(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Json(b): Json<DriverBody>,
) -> Response {
    answer_of(v, move |v| {
        if v.hub.handset_find(&b.handset).is_none() {
            return not_found(format!("no handset {}", b.handset.trim()));
        }
        match v
            .hub
            .assign_driver(&b.handset, b.driver.map(|d| d.who), &who.name)
        {
            Ok(r) => Json(r).into_response(),
            Err(e) => refusal_response(e),
        }
    })
    .await
}

async fn sos_list(State(v): State<Voice>) -> Response {
    answer_of(v, move |v| Json(json!(v.hub.sos_list())).into_response()).await
}

/// (A field it doesn't know is refused, by its name: a mistyped `by` left unread
/// acknowledged the alert in the caller's own name.)
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct AckBody {
    /// Who acknowledged, where the caller is a program acting for a person (an
    /// application's dispatcher); the caller's own name when it isn't given (§V.13.7).
    by: Option<String>,
}

/// `POST /api/sos/{id}/ack [{"by"}]`: an alert acknowledged. The body may be left out;
/// 400 for a field it doesn't know, nothing acknowledged.
async fn sos_ack(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Path(id): Path<u64>,
    body: axum::body::Bytes,
) -> Response {
    answer_of(v, move |v| {
        let body: AckBody = match body_of(&body) {
            Ok(b) => b,
            Err(e) => return e,
        };
        let by = body
            .by
            .filter(|b| crate::model::valid_name(b))
            .unwrap_or_else(|| who.name.clone());
        match v.hub.sos_ack(id, &by, None) {
            Ok(()) => Json(json!({})).into_response(),
            Err(e) => not_found(e),
        }
    })
    .await
}
