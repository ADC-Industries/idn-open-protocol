//! Handsets over HTTP (§V.13): enrolment with a code (the app), the administrators' and
//! the site program's handset list, codes and credentials, the driver assignment, and
//! SOS alerts. Every change is audited; credentials and codes are never logged.

use super::{
    OverTls, as_admin, asked_here, bad, body_of, failed, needs_https, not_here, off_runtime,
    safe_for_handsets, says_https,
};
use crate::Voice;
use crate::model::{AtExpiry, Driver};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use idn_common::sync::LockOk as _;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::time::Duration;

pub(super) fn routes(r: Router<Voice>) -> Router<Voice> {
    r.route("/api/enrol", post(enrol))
        .route("/api/handsets", get(list).post(add))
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

fn not_found(why: impl ToString) -> Response {
    super::err(StatusCode::NOT_FOUND, why)
}

/// A hub's refusal: 404 where the handset isn't there, else 400.
fn refused(why: String) -> Response {
    if why.starts_with("no handset") || why == "no such handset" {
        not_found(why)
    } else {
        bad(why)
    }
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
    v.cfg.cert_sha256.as_ref().map(|f| f.replace(':', ""))
}

#[derive(Deserialize, Default)]
struct CodeBody {
    /// The address to put in the QR code (`https://192.168.1.5:29203/voice`); else the
    /// first configured one, else the one this request came by.
    #[serde(default)]
    url: Option<String>,
}

/// A request's `url` (an address of this server to put in the answer), if it can be one.
fn wanted_url(want: Option<String>) -> Option<String> {
    want.map(|u| u.trim().trim_end_matches('/').to_owned())
        .filter(|u| {
            (u.starts_with("https://") || u.starts_with("http://"))
                && u.len() <= 300
                && !u.chars().any(|c| c.is_whitespace() || c == '?' || c == '#')
        })
}

/// A new enrolment code's answer: the code, its link and QR code.
fn code_answer(
    v: &Voice,
    headers: &HeaderMap,
    https: bool,
    want: Option<String>,
    h: &crate::model::Handset,
    code: &str,
) -> Response {
    let known = v.urls();
    let base = wanted_url(want)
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

/// `want`: a request's `url` (§10), first in `urls` (and so first for the link) when it
/// can be an address; else the one the request came by, then the configured ones.
fn credential_answer(
    v: &Voice,
    headers: &HeaderMap,
    https: bool,
    want: Option<String>,
    h: &crate::model::Handset,
    credential: &str,
) -> Response {
    let urls = urls(
        v,
        wanted_url(want).or_else(|| reached_as(v, headers, https)),
    );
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
        "cert_sha256": v.cfg.cert_sha256,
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
            Err(e) => super::err(StatusCode::FORBIDDEN, e),
        }
    })
    .await
    .unwrap_or_else(failed)
}

async fn list(State(v): State<Voice>, headers: HeaderMap) -> Response {
    as_admin(v, headers, move |v, _, _| {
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
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Json(b): Json<AddBody>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, headers, who| {
        let credential = match b.issue.as_deref().unwrap_or("code") {
            "code" => false,
            "credential" => true,
            _ => return bad("issue: code or credential"),
        };
        let at_expiry = match at_expiry_of(b.at_expiry.as_deref()) {
            Ok(a) => a.unwrap_or_default(),
            Err(e) => return bad(e),
        };
        let https = says_https(headers, peer.ip(), tls.is_some());
        if credential && !safe_for_handsets(v, headers, peer.ip(), tls.is_some()) {
            return needs_https(v);
        }
        let h = match v.hub.handset_add_expiring(&b.name, b.expires_ms, at_expiry) {
            Ok(h) => h,
            Err(e) => return bad(e),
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
                Ok((h, cred)) => credential_answer(v, headers, https, b.url, &h, &cred),
                Err(e) => bad(e),
            }
        } else {
            let hours = v.hub.settings().code_hours as u64;
            match v.hub.handset_code(&h.id, Duration::from_secs(hours * 3600)) {
                Ok((h, code)) => code_answer(v, headers, https, b.url, &h, &code),
                Err(e) => bad(e),
            }
        }
    })
    .await
}

/// `POST /api/handsets/{handset}/code {url}`: a new enrolment code (enrolling with it
/// replaces the handset's credential).
async fn new_code(
    State(v): State<Voice>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Path(key): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let https = says_https(&headers, peer.ip(), tls.is_some());
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, headers, who| {
        let hours = v.hub.settings().code_hours as u64;
        match v.hub.handset_code(&key, Duration::from_secs(hours * 3600)) {
            Ok((h, code)) => {
                v.hub.host.audit(
                    &who.name,
                    "voice.handset.code",
                    json!({"handset": h.id, "name": h.name}),
                );
                // (A body is optional: `{"url"}`.)
                let url = serde_json::from_slice::<CodeBody>(&body)
                    .unwrap_or_default()
                    .url;
                code_answer(v, headers, https, url, &h, &code)
            }
            Err(e) => refused(e),
        }
    })
    .await
}

/// `POST /api/handsets/{handset}/credential`: a new credential at once; the old one stops
/// working and its sessions end.
async fn new_credential(
    State(v): State<Voice>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Path(key): Path<String>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let https = says_https(&headers, peer.ip(), tls.is_some());
    if !safe_for_handsets(&v, &headers, peer.ip(), tls.is_some()) {
        return needs_https(&v);
    }
    as_admin(v, headers, move |v, headers, who| {
        match v.hub.handset_issue(&key) {
            Ok((h, cred)) => {
                v.hub.host.audit(
                    &who.name,
                    "voice.handset.credential",
                    json!({"handset": h.id, "name": h.name}),
                );
                credential_answer(v, headers, https, None, &h, &cred)
            }
            Err(e) => refused(e),
        }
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
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(b): Json<UpdateBody>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, _, who| {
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
                Err(e) => return refused(e),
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
                Err(e) => return refused(e),
            }
        }
        Json(h.public(crate::hub::now_ms())).into_response()
    })
    .await
}

async fn revoke(State(v): State<Voice>, headers: HeaderMap, Path(key): Path<String>) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, _, who| {
        match v.hub.handset_revoke(&key) {
            Ok(h) => {
                v.hub.host.audit(
                    &who.name,
                    "voice.handset.revoke",
                    json!({"handset": h.id, "name": h.name}),
                );
                Json(h.public(crate::hub::now_ms())).into_response()
            }
            Err(e) => not_found(e),
        }
    })
    .await
}

/// `POST /api/handsets/{handset}/reinstate`: a revoked handset active again with the
/// credential it had ([`crate::hub::Hub::handset_reinstate`]).
async fn reinstate(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, _, who| {
        match v.hub.handset_reinstate(&key) {
            Ok(h) => {
                v.hub.host.audit(
                    &who.name,
                    "voice.handset.reinstate",
                    json!({"handset": h.id, "name": h.name}),
                );
                Json(h.public(crate::hub::now_ms())).into_response()
            }
            Err(e) => refused(e),
        }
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
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(b): Json<TalkBody>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, _, who| {
        match v.hub.handset_talk(&key, b.channel, b.on) {
            Ok(h) => {
                v.hub.host.audit(
                    &who.name,
                    "voice.handset.talk",
                    json!({"handset": h.id, "name": h.name, "channel": b.channel, "on": b.on}),
                );
                Json(h.public(crate::hub::now_ms())).into_response()
            }
            Err(e) if e.starts_with("no handset") || e == "no such channel" => not_found(e),
            Err(e) => bad(e),
        }
    })
    .await
}

async fn remove(State(v): State<Voice>, headers: HeaderMap, Path(key): Path<String>) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, _, who| {
        match v.hub.handset_remove(&key) {
            Ok(h) => {
                v.hub.host.audit(
                    &who.name,
                    "voice.handset.remove",
                    json!({"handset": h.id, "name": h.name}),
                );
                Json(json!({})).into_response()
            }
            Err(e) => not_found(e),
        }
    })
    .await
}

#[derive(Deserialize)]
struct DriverBody {
    /// The handset's id or name.
    handset: String,
    /// The driver, or `null` (off shift).
    driver: Option<Driver>,
}

/// `POST /api/driver {handset, driver}`: the site's program puts a driver on a handset,
/// or takes them off (`driver: null`). The body idn-voice.md §V.13.4 gives.
async fn driver(State(v): State<Voice>, headers: HeaderMap, Json(b): Json<DriverBody>) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, _, who| {
        if v.hub.handset_find(&b.handset).is_none() {
            return not_found(format!("no handset {}", b.handset.trim()));
        }
        match v.hub.assign_driver(&b.handset, b.driver, &who.name) {
            Ok(r) => Json(r).into_response(),
            Err(e) => bad(e),
        }
    })
    .await
}

async fn sos_list(State(v): State<Voice>, headers: HeaderMap) -> Response {
    as_admin(v, headers, move |v, _, _| {
        Json(json!(v.hub.sos_list())).into_response()
    })
    .await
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
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: axum::body::Bytes,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    as_admin(v, headers, move |v, _, who| {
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
