//! The HTTP side: the WebSocket, logins, the administrators' API (channels, settings,
//! recordings, the timeline's markers) and the programs' (a dispatch system's, §V.10:
//! presence, a message into a channel, a link that signs a user into the embedded
//! console).

use crate::hub::{Who, unkept};
use crate::model::{
    Access, Allowed, Channel, Kind, Latency, Settings, SwitchesGiven, channel_name_error,
    iem_source_error, valid_name,
};
use crate::pushes::DataAcks;
use crate::{User, Voice};
use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Extension, Json, Router};
use idn_common::code::{Code, Refusal, code_of};
use idn_common::sync::LockOk as _;
use idn_web::{PasswordChecks, SameSite, Sessions, cookie, set_cookie};
use serde::de::{DeserializeOwned, Error as _, IgnoredAny};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod handsets;
mod markers;
pub(crate) mod people;
mod recordings;
mod transcripts;

/// A console link (§V.10) works once, within this long.
const LINK_FOR: Duration = Duration::from_secs(300);
const COOKIE: &str = idn_web::guard::VOICE.session();

/// Voice's own logins (its page's sign-in) and console links.
pub struct Logins {
    /// Each login: its user's name, the user and their password stamp when it signed in
    /// ([`crate::Host::password_stamp`]); [`idn_web::login_life`] from signing in, not
    /// kept going by use (a login taken stayed one for ever while used).
    sessions: Sessions<(User, Option<u64>)>,
    links: Mutex<HashMap<String, (String, Instant)>>,
    /// Wrong passwords by address in the last minute (the Site Managers' own count: the
    /// check and the count in one step).
    pub(crate) fails: idn_web::Logins,
    /// Passwords checked at once, sign-ins' and channels' (Argon2: each a few tens of MB
    /// and a core for a while): Voice's own, so a flood of them here doesn't hold up the
    /// Site Manager's or the Node's logins.
    pub(crate) checks: PasswordChecks,
}

impl Default for Logins {
    fn default() -> Self {
        Logins {
            sessions: Sessions::with_payload(idn_web::login_life()),
            links: Mutex::default(),
            fails: Default::default(),
            checks: PasswordChecks::default(),
        }
    }
}

/// A login's or a console link's token.
fn token() -> String {
    idn_open_protocol::random::token_hex(24)
}

impl Logins {
    /// A login of `u`, whose password stamp is `stamp` now.
    pub(crate) fn create(&self, u: User, stamp: Option<u64>) -> String {
        let name = u.name.clone();
        self.sessions.create_with(&name, (u, stamp))
    }

    /// The login's user, while it lasts, and its password stamp from signing in.
    fn user(&self, t: &str) -> Option<(User, Option<u64>)> {
        self.sessions.get(Some(t)).map(|(_, p)| p)
    }

    pub(crate) fn remove(&self, t: &str) {
        self.sessions.end(Some(t));
    }
}

/// A handset's credential given as `Authorization: Bearer idnv1.…` (§V.13).
pub(crate) fn handset_bearer(headers: &HeaderMap) -> Option<&str> {
    idn_web::bearer(headers).filter(|t| t.starts_with(crate::hub::CREDENTIAL_PREFIX))
}

/// Whether a handset's secrets (its credential, an enrolment, a provisioned credential)
/// may cross this request (§V.13.2): over this server's own TLS; from a proxy the Site
/// Manager trusts (its tunnel) that says the client came by HTTPS; or anywhere when the
/// site allows plain HTTP (`plain_handsets`, off by default).
pub(crate) fn safe_for_handsets(v: &Voice, headers: &HeaderMap, peer: IpAddr, tls: bool) -> bool {
    came_by_https(v, headers, peer, tls) || v.hub.settings().plain_handsets
}

/// Whether the request came by HTTPS: this server's own TLS, or a proxy the host trusts
/// (its tunnel) saying so (the shared rule, `web::came_by_https`;
/// some answers believed `X-Forwarded-Proto` from anyone).
pub(crate) fn came_by_https(v: &Voice, headers: &HeaderMap, peer: IpAddr, tls: bool) -> bool {
    let host = &v.hub.host;
    idn_web::Headers::came_by_https(headers, peer, tls, |p| host.trusted_proxy(p))
}

/// Whether the request says it came by HTTPS, from anyone: only for what a "yes" can
/// only make stricter or more correct — an address's scheme in a link or QR code, a
/// cookie's `Secure` — never to let a secret cross ([`safe_for_handsets`]). Behind a
/// tunnel that isn't a trusted proxy (a Docker setup) the links said
/// `http` and cookies lost `Secure`.
pub(crate) fn says_https(headers: &HeaderMap, peer: IpAddr, tls: bool) -> bool {
    idn_web::Headers::came_by_https(headers, peer, tls, |_| true)
}

pub(crate) fn needs_https(v: &Voice) -> Response {
    err(StatusCode::FORBIDDEN, people::https_only(v))
}

/// The site user a request is signed in as: Voice's own login, else the Site Manager's.
/// Never from a handset's or a person's credential (neither is a site user, nor ever an
/// administrator).
fn user_of(v: &Voice, headers: &HeaderMap) -> Option<User> {
    let person = idn_web::bearer(headers).is_some_and(|t| t.starts_with(crate::hub::PERSON_PREFIX));
    if handset_bearer(headers).is_some() || person {
        return None;
    }
    let own = cookie(headers, COOKIE).and_then(|t| {
        let (u, stamp) = v.logins.user(t)?;
        // (The login is kept: it is good again once the site is there.)
        if !v.hub.host.vouches() {
            return None;
        }
        // As the site has them now: a user removed is signed out, one whose roles changed
        // has the new ones (they were kept from signing in), and
        // one whose password changed since is signed out too (wide run 2026-12-03).
        let now = v
            .hub
            .host
            .users()
            .into_iter()
            .find(|n| n.name == u.name)
            .filter(|n| v.hub.host.password_stamp(&n.name) == stamp);
        if now.is_none() {
            v.logins.remove(t);
        }
        now
    });
    own.or_else(|| v.hub.host.session_user(headers))
}

/// A change asked for by the page itself or a program: the page's own header (another
/// site's page can't send it without asking first, and isn't allowed to), or a bearer
/// token. Voice's cookie is enough for nothing that changes something.
fn asked_here(h: &HeaderMap) -> bool {
    h.contains_key("x-idn-voice") || h.contains_key(header::AUTHORIZATION)
}

fn not_here() -> Response {
    denied("send the X-IDN-Voice header (the page does)")
}

/// Why a credential that is none of this site's is refused (the WebSocket's and the
/// link's word).
pub(crate) const NOT_OURS: &str = "not a credential of this site";
/// Why a handset's credential is refused: here, by the link and by the hub alike.
pub(crate) const NOT_ENROLLED: &str = "not an enrolled handset (revoked, or enrolled again)";

/// What a credential turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Credential {
    /// A handset's (`idnv1.…`, §V.13.3).
    Handset,
    /// A person's the site's program signed in (`idnp1.…`).
    Person,
    /// A Site Manager site token for Voice (an app's, `app:voice`).
    SiteToken,
    /// The site program's (the Site Manager's API key) or a person's, as the host takes a
    /// Bearer.
    Bearer,
}

impl Credential {
    /// Whether it crosses HTTPS only (a handset's credential, a person's, a site token:
    /// secrets that can be replayed, §V.13.2).
    pub(crate) fn needs_https(self) -> bool {
        self != Credential::Bearer
    }
}

/// Who `credential` is, one rule for the WebSocket's Bearer and the link's `auth` (§V.13.3,
/// §V.14): a handset's session; a site token's site user, checked again while the session
/// lasts; else the site program or a person, as the host takes the Bearer. `Err`: why it
/// is refused; `not_signed_in` only when it is known to be nobody's.
pub(crate) fn identify(v: &Voice, credential: &str) -> Result<(Credential, Who), Refusal> {
    let nobody = |why: &str| Code::NotSignedIn.why(why);
    if credential.starts_with(crate::hub::PERSON_PREFIX) {
        return v
            .hub
            .person_by_credential(credential)
            .map(|p| (Credential::Person, v.hub.person_who(&p)))
            .ok_or_else(|| nobody(people::NOT_A_PERSON));
    }
    if credential.starts_with(crate::hub::CREDENTIAL_PREFIX) {
        return v
            .hub
            .handset_by_credential(credential)
            .map(|h| (Credential::Handset, v.hub.handset_who(&h)))
            .ok_or_else(|| nobody(NOT_ENROLLED));
    }
    // (The Site Manager's API key has a site token's form too: a Bearer, below.)
    if crate::is_site_token(credential)
        && let Some(u) = v.hub.host.site_token(credential)
    {
        let who = Who {
            site_token: Some(crate::hub::SiteToken(credential.to_owned())),
            ..who_of(&u)
        };
        return Ok((Credential::SiteToken, who));
    }
    let bearer = HeaderValue::from_str(&format!("Bearer {credential}"))
        .ok()
        .filter(|_| !credential.is_empty())
        .ok_or_else(|| nobody(NOT_OURS))?;
    let mut h = HeaderMap::new();
    h.insert(header::AUTHORIZATION, bearer);
    let host = &v.hub.host;
    let u = host
        .session_user(&h)
        .ok_or_else(|| host.unanswered(&h).unwrap_or_else(|| nobody(NOT_OURS)))?;
    Ok((Credential::Bearer, signed_in(v, &u, &h)))
}

/// `f` off the runtime that carries everyone's sound: for what asks the store or the host
/// (its users, its files), each maybe a round trip on Postgres. It runs to its end, whatever
/// becomes of the request. `None`: it panicked.
async fn off_runtime<T: Send + 'static>(
    v: Voice,
    headers: HeaderMap,
    f: impl FnOnce(&Voice, &HeaderMap) -> T + Send + 'static,
) -> Option<T> {
    tokio::task::spawn_blocking(move || f(&v, &headers))
        .await
        .ok()
}

/// A signed-in browser's user ([`user_of`]) as [`signed_in`] makes it, asked off the
/// runtime, as a Bearer's is.
async fn signed_in_off_runtime(v: &Voice, headers: &HeaderMap) -> Option<Who> {
    off_runtime(v.clone(), headers.clone(), |v, h| {
        user_of(v, h).map(|u| signed_in(v, &u, h))
    })
    .await
    .flatten()
}

/// A person or the site program signed in, as `headers` say: the program by its
/// credential is not followed as a site account (`api`), its key is asked about again
/// instead; a person's password stamp now, so the session ends when the password changes,
/// and the login it came with, so it ends with that ([`login_of`]).
pub(crate) fn signed_in(v: &Voice, u: &User, headers: &HeaderMap) -> Who {
    let api = v.hub.host.is_program(headers);
    Who {
        api,
        program_key: idn_web::bearer(headers)
            .filter(|_| api)
            .map(|k| crate::hub::SiteToken(k.to_owned())),
        password_stamp: v.hub.host.password_stamp(&u.name),
        login: (!api).then(|| login_of(v, headers)),
        ..who_of(u)
    }
}

/// The login `headers` signed in with, to be asked about again: Voice's own while its
/// cookie names a live one (as [`user_of`] takes it first), else the host's.
fn login_of(v: &Voice, headers: &HeaderMap) -> crate::hub::StillIn {
    let own = cookie(headers, COOKIE).filter(|t| v.logins.user(t).is_some());
    crate::hub::StillIn(match own {
        Some(t) => {
            let (logins, t) = (v.logins.clone(), t.to_owned());
            Arc::new(move || logins.user(&t).is_some())
        }
        None => {
            let (host, headers) = (v.hub.host.clone(), headers.clone());
            Arc::new(move || host.still_signed_in(&headers))
        }
    })
}

pub(crate) fn who_of(u: &User) -> Who {
    Who {
        name: u.name.clone(),
        user: true,
        admin: u.admin,
        roles: u.roles.clone(),
        feed: None,
        ..Default::default()
    }
}

// The one error format and the refusals layer: idn-open-protocol's, shared by every
// axum server.
pub use idn_web::axum::json_errors;
pub(crate) use idn_web::axum::{err, refused};

fn denied(why: &str) -> Response {
    err(StatusCode::FORBIDDEN, why)
}

fn bad(why: impl ToString) -> Response {
    err(StatusCode::BAD_REQUEST, why)
}

/// A body that may be empty (all its fields left out): its fields, or why not. (Whatever
/// its `Content-Type` says.)
#[allow(clippy::result_large_err)] // (a response to hand back as it is)
fn body_of<T: DeserializeOwned + Default>(b: &Bytes) -> Result<T, Response> {
    if b.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(b).map_err(|e| bad(format!("the body: {e}")))
}

/// Why whom the request signs in can't be told now ([`crate::Host::unanswered`]), as the
/// answer: never "sign in", which has a program throw its key away. `None`: nobody.
fn unanswered(v: &Voice, h: &HeaderMap) -> Option<Response> {
    // (Voice's own to know.)
    let own = |t: &str| {
        t.starts_with(crate::hub::CREDENTIAL_PREFIX) || t.starts_with(crate::hub::PERSON_PREFIX)
    };
    if idn_web::bearer(h).is_some_and(own) {
        return None;
    }
    let r = v.hub.host.unanswered(h)?;
    Some(refused(StatusCode::SERVICE_UNAVAILABLE, r.code, &r.text))
}

#[allow(clippy::result_large_err)] // (a response to hand back as it is)
fn admin_now(v: &Voice, h: &HeaderMap) -> Result<User, Response> {
    match user_of(v, h) {
        Some(u) if u.admin => Ok(u),
        Some(_) => Err(denied("administrators only")),
        None => Err(unanswered(v, h).unwrap_or_else(|| err(StatusCode::UNAUTHORIZED, "sign in"))),
    }
}

/// The answer to a request whose work panicked.
fn failed() -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, "the request failed")
}

/// The answer `f` makes, off the runtime ([`off_runtime`]): for a route whose work is the
/// store's or the hub's.
async fn answer_of(v: Voice, f: impl FnOnce(&Voice) -> Response + Send + 'static) -> Response {
    off_runtime(v, HeaderMap::new(), move |v, _| f(v))
        .await
        .unwrap_or_else(failed)
}

/// The answer to what the hub refused, its status by the code: 404 for no such thing, 400
/// for a request that can't be, 403 for what the caller may not do or a wrong code, 409 for
/// not now; any other is a failure here (500), whose code goes with it.
fn refusal_response(e: Refusal) -> Response {
    let status = match e.code {
        Code::NotFound => StatusCode::NOT_FOUND,
        Code::BadRequest => StatusCode::BAD_REQUEST,
        Code::NotAllowed | Code::TurnedOff | Code::CodeWrong => StatusCode::FORBIDDEN,
        Code::Conflict => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    refused(status, e.code, e)
}

/// What everyone may ask, each route with a rule of its own for who they are; the only
/// ones, with [`handsets::enrol_route`], that an administrator isn't asked for. A route is
/// put here on purpose: any other goes into [`admin_routes`].
fn open_routes() -> Router<Voice> {
    Router::new()
        .route("/ws", get(ws))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/me", get(me))
        .route("/api/link/{token}", get(link_open))
}

/// The administrators' and the site's program's: behind [`admins_only`], which gives the
/// handlers their [`Admin`].
fn admin_routes() -> Router<Voice> {
    let r = Router::new();
    let r = handsets::routes(r);
    let r = people::routes(r);
    r.route("/api/channels", get(channels_list).post(channel_put))
        .route("/api/channels/{id}", delete(channel_remove))
        .route("/api/settings", get(settings_get).post(settings_put))
        .route("/api/switches/{key}", put(switches_put))
        .route("/api/recordings", get(recordings::list))
        .route("/api/recordings/listened", get(recordings::listened_list))
        .route("/api/recordings/export", post(recordings::export))
        .route("/api/recordings/search", get(transcripts::search))
        .route("/api/recordings/transcripts", post(transcripts::bulk))
        .route("/api/recordings/transcripts/jobs", get(transcripts::jobs))
        .route(
            "/api/recordings/transcripts/jobs/{job}",
            delete(transcripts::cancel_job),
        )
        .route(
            "/api/recordings/{id}/transcript",
            get(transcripts::get_one)
                .post(transcripts::make)
                .delete(transcripts::remove),
        )
        .route("/api/recordings/{id}", delete(recordings::remove))
        .route("/api/recordings/{id}/sound", get(recordings::sound))
        .route("/api/recordings/{id}/analyse", post(recordings::analyse))
        .route(
            "/api/recordings/{id}/protect",
            post(recordings::protect).delete(recordings::unprotect),
        )
        .route(
            "/api/recordings/{id}/listened",
            post(recordings::listened_add),
        )
        .route("/api/markers", get(markers::list).post(markers::add))
        .route("/api/markers/{id}", delete(markers::remove))
        .route("/api/presence", get(presence))
        .route("/api/messages", post(post_message))
        .route("/api/links", post(link_make))
        .route("/api/status", get(status))
}

/// Every route behind its checks, in this order: a change asked for by a page of another
/// site ([`at_the_door`]) or without the page's own header ([`asked_by_us`]; not the
/// enrolment, whose code is the permission), then who asks ([`admins_only`]), and only then
/// the body, read whole ([`whole_body`]). The checks are the groups', not the handlers', so
/// a new route has them.
pub fn router(v: Voice) -> Router {
    use axum::middleware::{from_fn, from_fn_with_state, map_response};
    let admin = admin_routes()
        .route_layer(from_fn(whole_body))
        .route_layer(from_fn_with_state(v.clone(), admins_only));
    open_routes()
        .route_layer(from_fn(whole_body))
        .merge(admin)
        .route_layer(from_fn(asked_by_us))
        .merge(handsets::enrol_route())
        .layer(from_fn_with_state(v.clone(), at_the_door))
        .layer(map_response(json_errors))
        .with_state(v)
}

/// Why a page of an origin that isn't the site's own nor listed is refused.
const OTHER_SITE: &str = "a page of another site";

/// Whether a request comes from the site's own pages, one of the listed origins'
/// ([`crate::VoiceConfig::origins`]), or no page at all (no `Origin`: an app, a program).
fn from_here(v: &Voice, headers: &HeaderMap) -> bool {
    idn_web::same_origin(headers)
        || headers
            .get(header::ORIGIN)
            .and_then(|o| o.to_str().ok())
            .is_some_and(|o| v.hub.origin_listed(o))
}

/// A request's body not whole by then: refused (408).
const BODY_WITHIN: Duration = Duration::from_secs(30);
/// The longest body taken, bytes (what the handlers' own reading takes).
const BODY_MOST: usize = 2 << 20;

/// Every request first: a change asked for by a page of another site is refused.
async fn at_the_door(State(v): State<Voice>, req: Request, next: Next) -> Response {
    if !req.method().is_safe() && !from_here(&v, req.headers()) {
        return denied(OTHER_SITE);
    }
    next.run(req).await
}

/// A change is asked for by the page itself or a program ([`asked_here`]), or refused.
async fn asked_by_us(req: Request, next: Next) -> Response {
    if !req.method().is_safe() && !asked_here(req.headers()) {
        return not_here();
    }
    next.run(req).await
}

/// Who an administrators' route is asked by: an administrator, or the site's program.
/// [`admins_only`] puts it in the request; a handler that takes it on a route outside
/// [`admin_routes`] answers 500, and does nothing.
#[derive(Clone)]
struct Admin(User);

/// A request signed in as an administrator (or the site's program) goes on with its
/// [`Admin`]; anyone else is refused. Asked off the runtime.
async fn admins_only(State(v): State<Voice>, mut req: Request, next: Next) -> Response {
    let headers = req.headers().clone();
    let who = off_runtime(v, headers, admin_now)
        .await
        .unwrap_or_else(|| Err(failed()));
    match who {
        Ok(u) => {
            req.extensions_mut().insert(Admin(u));
            next.run(req).await
        }
        Err(refused) => refused,
    }
}

/// The request goes on with its body read whole, within [`BODY_WITHIN`].
async fn whole_body(req: Request, next: Next) -> Response {
    match whole(req, BODY_WITHIN).await {
        Ok(req) => next.run(req).await,
        Err(refused) => *refused,
    }
}

/// `req` with its body read, within `time`; `Err`: the answer to one that is too slow or
/// too long. (A body sent a byte at a time held its connection for as long as it liked.)
async fn whole(req: Request, time: Duration) -> Result<Request, Box<Response>> {
    let (parts, body) = req.into_parts();
    let read = axum::body::to_bytes(body, BODY_MOST);
    let mut refused = match tokio::time::timeout(time, read).await {
        Ok(Ok(b)) => return Ok(Request::from_parts(parts, b.into())),
        Ok(Err(_)) => err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the body: too long, or not sent whole",
        ),
        Err(_) => err(StatusCode::REQUEST_TIMEOUT, "the body took too long"),
    };
    // (What is left of it isn't waited for.)
    refused
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    Err(Box::new(refused))
}

#[derive(Deserialize)]
struct WsQuery {
    guest: Option<String>,
    feed: Option<String>,
    /// A handset's resume token (a `hello`'s), §V.13.6.
    resume: Option<String>,
    /// ... and its last `seq` from each talker: `TALKER:SEQ,…`.
    have: Option<String>,
    /// `first`: signed in by the first message (`auth`), not the upgrade.
    auth: Option<String>,
    /// `1`: the client acknowledges app data pushes, ...
    data_ack: Option<String>,
    /// ... and the stream of them it had (`data_from` of its last `hello`).
    data_from: Option<String>,
}

async fn ws(
    State(v): State<Voice>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Query(q): Query<WsQuery>,
    up: WebSocketUpgrade,
) -> Response {
    let peer_ip = peer.ip();
    if let Some(a) = q.auth.as_deref() {
        return people::auth_first(v, &headers, peer_ip, tls.is_some(), a, up);
    }
    let bearer = idn_web::bearer(&headers);
    // Who a Bearer is, asked off the runtime that carries everyone's sound (the store, the
    // host's users: a round trip on Postgres), as the link asks it.
    let identified = match bearer {
        Some(t) if q.feed.is_none() => {
            let (v, t) = (v.clone(), t.to_owned());
            Some(
                tokio::task::spawn_blocking(move || identify(&v, &t))
                    .await
                    .unwrap_or_else(|_| Err(Code::Internal.why("the sign-in failed here"))),
            )
        }
        _ => None,
    };
    let who = if let Some(t) = q.feed.as_deref() {
        match v.feeds.channel_of(t) {
            Some((c, name, program)) => Who {
                name,
                user: false,
                admin: false,
                roles: vec![],
                feed: Some(c),
                program,
                ..Default::default()
            },
            None => return denied("not a feed of this server"),
        }
    } else if let Some(Ok((_, who))) =
        identified.filter(|r| r.as_ref().is_ok_and(|(kind, _)| kind.needs_https()))
    {
        // A handset (§V.13), a person the site's program signed in, or a Site Manager
        // site token for Voice (an app's, `app:voice`), who it is as the link takes it: an app, not a page (a browser
        // can't set this header on a WebSocket), so no Origin to check; never over plain
        // HTTP on the network (a secret in the clear, replayable).
        if !safe_for_handsets(&v, &headers, peer_ip, tls.is_some()) {
            return needs_https(&v);
        }
        who
    } else if bearer.is_some_and(|t| t.starts_with(crate::hub::CREDENTIAL_PREFIX)) {
        return err(StatusCode::UNAUTHORIZED, NOT_ENROLLED);
    } else if bearer.is_some_and(|t| t.starts_with(crate::hub::PERSON_PREFIX)) {
        return err(StatusCode::UNAUTHORIZED, people::NOT_A_PERSON);
    } else if let Some(who) = signed_in_off_runtime(&v, &headers).await {
        // A signed-in browser's socket only from this server's own page (another site's
        // page would otherwise talk and listen as the user).
        if !from_here(&v, &headers) {
            return denied(OTHER_SITE);
        }
        who
    } else if let Some(g) = q.guest.as_deref().map(str::trim).filter(|g| valid_name(g)) {
        // A guest's too: any page a visitor of the site's network opened could otherwise
        // listen and talk in its guest channels.
        if crate::GUESTS_FROM_OTHER_ORIGINS_REFUSED && !from_here(&v, &headers) {
            return denied(OTHER_SITE);
        }
        // Counted by the client's own address (behind the Site Manager's tunnel every
        // client is the tunnel's), against the site's guest limits.
        let host = v.hub.host.clone();
        let from = idn_web::client_ip(&headers, peer_ip, |p| host.trusted_proxy(p));
        Who {
            name: format!("{g} (guest)"),
            user: false,
            admin: false,
            roles: vec![],
            feed: None,
            guest_from: Some(from),
            ..Default::default()
        }
    } else {
        return unanswered(&v, &headers)
            .unwrap_or_else(|| err(StatusCode::UNAUTHORIZED, "sign in or give a name"));
    };
    // Channel passwords are counted by the client's own address: behind the Site
    // Manager's tunnel every client is the tunnel's, and one wrong password then held
    // everyone's joins back.
    let mut who = who;
    let host = v.hub.host.clone();
    who.client = Some(idn_web::client_ip(&headers, peer_ip, |p| {
        host.trusted_proxy(p)
    }));
    let resume = q.resume.filter(|_| who.handset.is_some());
    let have = q.have.filter(|_| resume.is_some());
    let acks = DataAcks::of(q.data_ack.and_then(|v| v.parse().ok()), q.data_from);
    // (To the server 64 KiB, as the link's frames; from it up to 4 MiB, `MAX_FROM_SERVER`,
    // held to in session.rs.)
    up.max_message_size(crate::link::MAX_FRAME)
        .on_upgrade(move |socket| crate::ws::session(v, socket, who, peer_ip, resume, have, acks))
}

#[derive(Deserialize)]
struct LoginBody {
    user: String,
    password: String,
}

async fn login(
    State(v): State<Voice>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    Json(b): Json<LoginBody>,
) -> Response {
    // The client's own address (behind the Site Manager's tunnel every client is the
    // tunnel's: one wrong password then locked everyone out).
    let host = v.hub.host.clone();
    let ip = idn_web::client_ip(&headers, peer.ip(), |p| host.trusted_proxy(p));
    // (Nothing to check it with: said at once, no try counted.)
    let closed = |r: Refusal| refused(StatusCode::SERVICE_UNAVAILABLE, r.code, &r.text);
    if let Some(r) = host.sign_in_closed() {
        return closed(r);
    }
    // Counted here per address, and by the host's own limits (per name too).
    let (name, pw) = (b.user.clone(), b.password.clone());
    let checked = v
        .logins
        .fails
        .check_in_turn_async(ip, None, &v.logins.checks, move || {
            host.login(&name, &pw, ip)
        })
        .await;
    let u = match checked {
        Ok(u) => u,
        Err(crate::LoginRefused::TooMany) => {
            return err(
                StatusCode::TOO_MANY_REQUESTS,
                "too many tries; wait a minute",
            );
        }
        Err(crate::LoginRefused::Busy) => {
            // (The site went away as it was asked.)
            if let Some(r) = v.hub.host.sign_in_closed() {
                return closed(r);
            }
            let mut r = refused(
                StatusCode::SERVICE_UNAVAILABLE,
                Code::Busy,
                idn_web::limits::LOGIN_BUSY,
            );
            r.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return r;
        }
        // (Counted as it was tried.)
        Err(crate::LoginRefused::Wrong) => return denied("wrong name or password"),
    };
    let t = v
        .logins
        .create(u.clone(), v.hub.host.password_stamp(&u.name));
    v.hub
        .host
        .audit(&u.name, "voice.login", json!({"address": ip.to_string()}));
    // Secure over HTTPS: else the browser sent it over plain HTTP to the same host too
    // (any port). Over plain HTTP (a plant's network) it stays as it was.
    let https = says_https(&headers, peer.ip(), tls.is_some());
    (
        [(
            header::SET_COOKIE,
            set_cookie(COOKIE, &t)
                .max_age(idn_web::login_life())
                .secure(https)
                .to_string(),
        )],
        Json(json!({"name": u.name, "admin": u.admin})),
    )
        .into_response()
}

async fn logout(State(v): State<Voice>, headers: HeaderMap) -> Response {
    if let Some(t) = cookie(&headers, COOKIE) {
        v.logins.remove(t);
    }
    (
        [(
            header::SET_COOKIE,
            set_cookie(COOKIE, "").max_age(Duration::ZERO).to_string(),
        )],
        Json(json!({})),
    )
        .into_response()
}

async fn me(
    State(v): State<Voice>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
) -> Response {
    if let Some(t) = handset_bearer(&headers) {
        if !safe_for_handsets(&v, &headers, peer.ip(), tls.is_some()) {
            return needs_https(&v);
        }
        // (Off the runtime: the lookup may wait for the hub's records.)
        let t = t.to_owned();
        let answer = off_runtime(v, headers, move |v, _| {
            match v.hub.handset_by_credential(&t) {
                Some(h) => {
                    let who = v.hub.handset_who(&h);
                    Json(json!({
                        "name": who.name, "admin": false, "dispatch": v.hub.dispatch(&who),
                        "handset": {"id": h.id, "name": h.name, "driver": h.driver},
                        "cert_sha256": v.cert_sha256(),
                    }))
                    .into_response()
                }
                None => err(StatusCode::UNAUTHORIZED, NOT_ENROLLED),
            }
        });
        return answer.await.unwrap_or_else(failed);
    }
    if let Some(t) = idn_web::bearer(&headers).filter(|t| t.starts_with(crate::hub::PERSON_PREFIX))
    {
        if !safe_for_handsets(&v, &headers, peer.ip(), tls.is_some()) {
            return needs_https(&v);
        }
        let t = t.to_owned();
        let answer = off_runtime(v, headers, move |v, _| {
            match v.hub.person_by_credential(&t) {
                Some(p) => {
                    let who = v.hub.person_who(&p);
                    Json(json!({
                        "name": who.name, "admin": false, "dispatch": v.hub.dispatch(&who),
                        "person": {"id": p.assigned.id, "name": p.assigned.name},
                        "expires_ms": p.expires_ms,
                    }))
                    .into_response()
                }
                None => err(StatusCode::UNAUTHORIZED, people::NOT_A_PERSON),
            }
        });
        return answer.await.unwrap_or_else(failed);
    }
    off_runtime(v, headers, |v, headers| match user_of(v, headers) {
        Some(u) => {
            Json(json!({"name": u.name, "admin": u.admin, "dispatch": v.hub.dispatch(&who_of(&u))}))
                .into_response()
        }
        None => Json(json!({"name": null})).into_response(),
    })
    .await
    .unwrap_or_else(failed)
}

// ---- channels (administrators)

async fn channels_list(State(v): State<Voice>) -> Response {
    answer_of(v, move |v| {
        let list: Vec<Value> = v
            .hub
            .channels()
            .iter()
            .map(|c| {
                let mut x = c.public();
                x["feed"] = json!(v.feeds.state(c.id));
                x
            })
            .collect();
        Json(json!(list)).into_response()
    })
    .await
}

/// A channel as posted. A field left out of a change keeps what the channel has (those that
/// belong to another `kind` or `access` than it had: a new channel's), so a program that
/// knows some of them changes only those. (Most went back to their defaults, without a word:
/// recording came on by itself.)
#[derive(Deserialize)]
struct ChannelBody {
    #[serde(default)]
    id: u32,
    name: String,
    description: Option<String>,
    /// `iem` or `walkie`.
    kind: String,
    source: Option<String>,
    half_duplex: Option<bool>,
    limit_s: Option<u32>,
    /// `guest`, `open`, `password`, `auth`.
    access: String,
    /// For `password`: a new password (empty: keep the one set).
    #[serde(default)]
    password: String,
    /// The list as sent (read in [`channel_put`], where an entry's fields are checked);
    /// `null`: nobody listed.
    #[serde(default, deserialize_with = "given")]
    allow: Option<Value>,
    record: Option<bool>,
    /// Walkie: an IDN source that talks into it while it has sound; `null` or empty: none.
    #[serde(default, deserialize_with = "given")]
    talk_source: Option<Value>,
    /// The channel as an IDN source.
    as_source: Option<bool>,
    /// Its own store-and-forward window (s) and jitter advice (ms): a number sets it,
    /// `null` takes it off (the site's then), left out keeps it (the web client's
    /// channel form doesn't send them).
    #[serde(default, deserialize_with = "given")]
    store_forward_s: Option<Value>,
    #[serde(default, deserialize_with = "given")]
    jitter_start_ms: Option<Value>,
    #[serde(default, deserialize_with = "given")]
    jitter_max_ms: Option<Value>,
    /// Its own latency mode (§V.8): `standard`, `low` or `datagram` sets it, `null` takes
    /// it off (the site's then), left out keeps it.
    #[serde(default, deserialize_with = "given")]
    latency: Option<Value>,
    /// A talkback channel (full-duplex Walkie only): members talk, don't hear each
    /// other. Left out: kept as it was (off for a new channel).
    talkback: Option<bool>,
    /// A dispatch line (§V.4; Walkie of `auth` access only, half duplex by itself): each
    /// driver in it talks with dispatch alone. Left out: kept as it was (off for a new
    /// channel).
    dispatch_line: Option<bool>,
    /// Voice and text messages in it, each on or off. Left out: kept as they were (on for
    /// a new channel), so a program that posts the whole channel again without knowing
    /// them switches nothing on.
    voice: Option<bool>,
    messaging: Option<bool>,
}

/// The fields of a body no other one took: refused, the first of them named.
/// (`deny_unknown_fields` doesn't go with flattened ones.)
#[derive(Default)]
struct NoOther;

impl<'de> Deserialize<'de> for NoOther {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<NoOther, D::Error> {
        let left = BTreeMap::<String, IgnoredAny>::deserialize(d)?;
        match left.keys().next() {
            None => Ok(NoOther),
            Some(name) => Err(D::Error::custom(format!("unknown field `{name}`"))),
        }
    }
}

/// A field that was given, `null` included (`Some(Value::Null)`); left out: `None` (by
/// `default`). Plain `Option<Value>` reads a `null` as left out.
fn given<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// A channel override as given (see `ChannelBody`): `Ok(new value)`.
fn override_of(
    given: &Option<Value>,
    before: Option<u32>,
    name: &str,
) -> Result<Option<u32>, String> {
    match given {
        None => Ok(before),
        Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("{name}: a whole number or null")),
    }
}

async fn channel_put(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Json(b): Json<ChannelBody>,
) -> Response {
    answer_of(v, move |v| {
        let name = b.name.trim().to_owned();
        if let Some(why) = channel_name_error(&name) {
            return bad(why);
        }
        // A new password hashed first (it takes a while), then the channels read and the
        // channel written as one edit: two at once lost one.
        let new_hash = if b.access == "password" && !b.password.is_empty() {
            match idn_web::hash_password(&b.password) {
                Ok(h) => Some(h),
                Err(e) => return bad(e),
            }
        } else {
            None
        };
        let _edit = v.hub.edits.lock_ok();
        let existing = v.hub.channels();
        if existing
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&name) && c.id != b.id)
        {
            return bad("there is a channel of that name");
        }
        if b.id == 0 {
            let most = v.hub.settings().max_channels;
            if existing.len() >= most as usize {
                return bad(format!("{most} channels at most (the site's max_channels)"));
            }
        }
        let old = existing.iter().find(|c| c.id == b.id && b.id != 0);
        if b.id != 0 && old.is_none() {
            return bad("no such channel");
        }
        let dispatch_line = b
            .dispatch_line
            .unwrap_or_else(|| old.is_some_and(|c| c.dispatch_line));
        let kind = match b.kind.as_str() {
            "iem" => {
                let source = b.source.clone().or_else(|| match old.map(|c| &c.kind) {
                    Some(Kind::Iem { source }) => Some(source.clone()),
                    _ => None,
                });
                let source = source.unwrap_or_default();
                // (`SOURCE|ch=N`: its channels N and N+1.)
                if let Some(why) = iem_source_error(&source) {
                    return bad(why);
                }
                Kind::Iem {
                    source: source.trim().to_owned(),
                }
            }
            "walkie" => {
                let (was_half, was_limit) = match old.map(|c| (&c.kind, c.dispatch_line)) {
                    // (Half duplex as a dispatch line only: not its own.)
                    Some((
                        Kind::Walkie {
                            half_duplex,
                            limit_s,
                        },
                        line,
                    )) => (*half_duplex && !line, *limit_s),
                    _ => (false, 60),
                };
                Kind::Walkie {
                    // (A dispatch line is always: in each driver's conversation.)
                    half_duplex: b.half_duplex.unwrap_or(was_half) || dispatch_line,
                    limit_s: b.limit_s.unwrap_or(was_limit).min(3600),
                }
            }
            _ => return bad("kind: iem or walkie"),
        };
        let access = match b.access.as_str() {
            "guest" => Access::Guest,
            "open" => Access::Open,
            "password" => {
                let keep = old.and_then(|c| match &c.access {
                    Access::Password { hash } => Some(hash.clone()),
                    _ => None,
                });
                let hash = match new_hash.or(keep) {
                    Some(h) => h,
                    None => return bad("a password channel needs a password"),
                };
                Access::Password { hash }
            }
            "auth" => match (b.allow, old.map(|c| &c.access)) {
                (None, Some(Access::Auth { allow })) => Access::Auth {
                    allow: allow.clone(),
                },
                (given, _) => {
                    let given = given.filter(|g| !g.is_null()).unwrap_or_else(|| json!([]));
                    let allow: Vec<Allowed> = match serde_json::from_value(given.clone()) {
                        Ok(a) => a,
                        Err(e) => return bad(format!("allow: {e}")),
                    };
                    if let Some(why) = allowed_error("allow", &given, &allow) {
                        return bad(why);
                    }
                    Access::Auth { allow }
                }
            },
            _ => return bad("access: guest, open, password or auth"),
        };
        let iem = matches!(kind, Kind::Iem { .. });
        let talkback = b
            .talkback
            .unwrap_or_else(|| old.is_some_and(|c| c.talkback));
        let latency = match &b.latency {
            None => old.and_then(|c| c.latency),
            Some(Value::Null) => None,
            Some(v) => match v
                .as_str()
                .and_then(|n| serde_json::from_value::<Latency>(json!(n)).ok())
            {
                Some(l) => Some(l),
                None => return bad("latency: standard, low, datagram or null"),
            },
        };
        let talk_source = match &b.talk_source {
            None => old.and_then(|c| c.talk_source.clone()),
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(_) => return bad("talk_source: a source's name or null"),
        };
        // What it was while it was of this kind: another kind starts as a new channel does.
        let same =
            old.filter(|c| matches!(c.kind, Kind::Iem { .. }) == iem && c.talkback == talkback);
        let description = b
            .description
            .or_else(|| old.map(|c| c.description.clone()))
            .unwrap_or_default();
        let mut c = Channel {
            id: b.id,
            name,
            description: description.chars().take(500).collect(),
            kind,
            access,
            // (A talkback channel is not recorded unless asked: it is the desk's to hear.)
            record: b
                .record
                .unwrap_or_else(|| same.map_or(!iem && !talkback, |c| c.record)),
            talk_source: talk_source.filter(|s| !s.is_empty() && !iem),
            // A talkback channel is heard through its IDN source: always one.
            as_source: talkback
                || b.as_source
                    .unwrap_or_else(|| same.is_some_and(|c| c.as_source)),
            store_forward_s: None,
            jitter_start_ms: None,
            jitter_max_ms: None,
            latency,
            talkback,
            dispatch_line,
            voice: b.voice.unwrap_or_else(|| old.is_none_or(|c| c.voice)),
            messaging: b
                .messaging
                .unwrap_or_else(|| old.is_none_or(|c| c.messaging)),
        };
        let o = |g: &Option<Value>, f: fn(&Channel) -> Option<u32>, n: &str| {
            override_of(g, old.and_then(f), n)
        };
        match (
            o(&b.store_forward_s, |c| c.store_forward_s, "store_forward_s"),
            o(&b.jitter_start_ms, |c| c.jitter_start_ms, "jitter_start_ms"),
            o(&b.jitter_max_ms, |c| c.jitter_max_ms, "jitter_max_ms"),
        ) {
            (Ok(a), Ok(b2), Ok(c2)) => {
                c.store_forward_s = a;
                c.jitter_start_ms = b2;
                c.jitter_max_ms = c2;
            }
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return bad(e),
        }
        if let Err(e) = c.check_overrides() {
            return bad(e);
        }
        match v.hub.put_channel(c) {
            Ok(c) => {
                v.hub.host.audit(
                    &who.name,
                    if b.id == 0 {
                        "voice.channel.add"
                    } else {
                        "voice.channel.change"
                    },
                    c.public(),
                );
                v.sync_feeds();
                Json(c.public()).into_response()
            }
            Err(e) => refusal_response(unkept(e)),
        }
    })
    .await
}

async fn channel_remove(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Path(id): Path<u32>,
) -> Response {
    answer_of(v, move |v| match v.hub.remove_channel(id) {
        Ok(true) => {
            v.hub
                .host
                .audit(&who.name, "voice.channel.remove", json!({"id": id}));
            v.sync_feeds();
            Json(json!({})).into_response()
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "no such channel"),
        Err(e) => refusal_response(unkept(e)),
    })
    .await
}

/// Why a list of users and roles (`what`: the site's `dispatch`, a channel's `allow`)
/// isn't taken (`given` as sent, `read` as understood): an entry with a field there is
/// none of, or one naming no user and no role. (Either was stored as an entry that gave
/// nobody the permission, without a word.)
fn allowed_error(what: &str, given: &Value, read: &[Allowed]) -> Option<String> {
    let unknown = given
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .flat_map(|e| e.keys())
        .find(|k| !["user", "role", "talk"].contains(&k.as_str()));
    if let Some(k) = unknown {
        return Some(format!(
            "{what}: no field {k:?} in an entry (user, role, talk)"
        ));
    }
    let blank = |n: &Option<String>| n.as_deref().is_none_or(|n| n.trim().is_empty());
    read.iter()
        .any(|a| blank(&a.user) && blank(&a.role))
        .then(|| format!("{what}: each entry names a user or a role"))
}

async fn settings_get(State(v): State<Voice>) -> Response {
    answer_of(v, move |v| {
        let users: Vec<Value> = v
            .hub
            .host
            .users()
            .into_iter()
            .map(|u| json!({"name": u.name, "roles": u.roles, "admin": u.admin}))
            .collect();
        // (`quic`: where Voice over IDN's link is offered, §V.14; `null` where it isn't.)
        Json(json!({
            "settings": v.hub.settings().public(), "users": users,
            "quic": v.hub.link_offer(),
            // Why the site's own can't be read, while these are the defaults in their place.
            "settings_error": v.hub.settings_error(),
        }))
        .into_response()
    })
    .await
}

/// The site's settings changed: the fields given, the others kept (each range checked).
async fn settings_put(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Json(body): Json<Value>,
) -> Response {
    answer_of(v, move |v| {
        let Some(given) = body.as_object() else {
            return bad("the settings: an object");
        };
        // Read, changed and written as one edit: two at once lost one.
        let _edit = v.hub.edits.lock_ok();
        // The site's own couldn't be read: tried once more, and never replaced by defaults
        // nobody chose for what is removed when.
        v.hub.read_settings_again();
        if let Some(e) = v.hub.settings_error()
            && ["keep_days", "listened_keep_days"]
                .iter()
                .any(|k| !given.contains_key(*k))
        {
            return err(
                StatusCode::CONFLICT,
                format!(
                    "the site's settings can't be read ({e}): a save now replaces them all, so \
                 give keep_days and listened_keep_days with it"
                ),
            );
        }
        let kept = v.hub.settings();
        let mut now = kept.public();
        for (k, x) in given {
            // (A misspelt setting was taken without a word, and nothing changed.)
            if now.get(k).is_none() {
                return bad(format!("no setting {k:?}"));
            }
            now[k] = x.clone();
        }
        let mut s: Settings = match serde_json::from_value(now) {
            Ok(s) => s,
            Err(e) => return bad(e),
        };
        s.start_options = kept.start_options;
        // (The list given only: one stored before stays as it is.)
        if let Some(list) = given.get("dispatch")
            && let Some(why) = allowed_error("dispatch", list, &s.dispatch)
        {
            return bad(why);
        }
        if let Err(e) = s.check() {
            return bad(e);
        }
        match v.hub.put_settings(s.clone()) {
            Ok(()) => {
                v.hub.host.audit(&who.name, "voice.settings", s.public());
                // (More transcript jobs at once may be allowed now: those waiting are handed
                // over without waiting for one to end.)
                // (And the channels' programs run while voice is on: those stopped say goodbye
                // first, so not waited for here.)
                let v2 = v.clone();
                tokio::task::spawn_blocking(move || {
                    v2.hub.transcripts.pump();
                    v2.sync_feeds();
                });
                Json(s.public()).into_response()
            }
            Err(e) if code_of(&e) == Code::Conflict => refusal_response(e.into()),
            Err(e) => refusal_response(unkept(e)),
        }
    })
    .await
}

// ---- programs (§V.10)

async fn presence(State(v): State<Voice>) -> Response {
    answer_of(v, move |v| Json(v.hub.status()).into_response()).await
}

async fn status(State(v): State<Voice>) -> Response {
    presence(State(v)).await
}

#[derive(Deserialize)]
struct PostBody {
    /// The channel's name or number.
    channel: Value,
    text: String,
    from: Option<String>,
}

async fn post_message(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Json(b): Json<PostBody>,
) -> Response {
    answer_of(v, move |v| {
        let chans = v.hub.channels();
        let c = match &b.channel {
            Value::Number(n) => chans.iter().find(|c| Some(c.id as u64) == n.as_u64()),
            Value::String(s) => chans.iter().find(|c| c.name.eq_ignore_ascii_case(s)),
            _ => None,
        };
        let Some(c) = c else {
            return bad("no such channel");
        };
        let from = b
            .from
            .filter(|f| valid_name(f))
            .unwrap_or_else(|| who.name.clone());
        match v.hub.post(c.id, &from, &b.text) {
            Ok(m) => Json(json!(m)).into_response(),
            Err(e) if e.code == Code::TurnedOff => refused(StatusCode::FORBIDDEN, e.code, e),
            Err(e) => bad(e),
        }
    })
    .await
}

/// `PUT /api/switches/{key}` `{voice, messaging}`: one person's own switches (`key`: a site
/// user's name, `driver:ID`, `handset:ID`, `person:ID`), each `true`, `false`, `null` (their
/// roles') or left out (kept); followed at once. The answer: as they are now, so `{}` reads
/// them.
async fn switches_put(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Path(key): Path<String>,
    Json(given): Json<SwitchesGiven>,
) -> Response {
    let (hub, k) = (v.hub.clone(), key.clone());
    let done = tokio::task::spawn_blocking(move || hub.set_switches(&k, given, &who.name))
        .await
        .unwrap_or_else(|_| Err(Code::Internal.why("the switches couldn't be kept")));
    match done {
        Ok(s) => {
            Json(json!({"key": key, "voice": s.voice, "messaging": s.messaging})).into_response()
        }
        Err(e) => refusal_response(e),
    }
}

#[derive(Deserialize)]
struct LinkBody {
    user: String,
}

/// A link that signs `user` into the web client once (a dispatch system's embedded console).
async fn link_make(
    State(v): State<Voice>,
    Extension(Admin(who)): Extension<Admin>,
    Json(b): Json<LinkBody>,
) -> Response {
    answer_of(v, move |v| {
        if !v.hub.host.users().iter().any(|u| u.name == b.user) {
            return bad("no such user");
        }
        let t = token();
        {
            let mut l = v.logins.links.lock_ok();
            l.retain(|_, (_, at)| at.elapsed() < LINK_FOR);
            l.insert(t.clone(), (b.user.clone(), Instant::now()));
        }
        v.hub
            .host
            .audit(&who.name, "voice.link", json!({"user": b.user}));
        let path = format!("{}/api/link/{t}", v.cfg.base);
        Json(json!({"path": path, "expires_s": LINK_FOR.as_secs()})).into_response()
    })
    .await
}

/// A request that came over this server's own TLS (the IDN Site Manager's port).
#[derive(Clone, Copy)]
pub(crate) struct OverTls;

async fn link_open(
    State(v): State<Voice>,
    Path(t): Path<String>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    tls: Option<axum::Extension<OverTls>>,
    headers: HeaderMap,
) -> Response {
    let Some((name, at)) = v.logins.links.lock_ok().remove(&t) else {
        return denied("this link was used or has expired");
    };
    if at.elapsed() >= LINK_FOR {
        return denied("this link has expired");
    }
    let Some(u) = v.hub.host.users().into_iter().find(|u| u.name == name) else {
        return denied("no such user");
    };
    let stamp = v.hub.host.password_stamp(&u.name);
    let tok = v.logins.create(u, stamp);
    // Over HTTPS (this server's own, or a tunnel's): usable inside another site's page
    // (SameSite=None, which needs Secure). Over plain HTTP (a Site Manager on a plant's
    // network) browsers drop a Secure cookie, so it is the page's own (Strict: set by
    // following the link from elsewhere, then sent by the page's own requests; the page
    // itself needs none).
    let https = says_https(&headers, peer.ip(), tls.is_some());
    let same_site = if https {
        SameSite::None
    } else {
        SameSite::Strict
    };
    let cookie = [(
        header::SET_COOKIE,
        set_cookie(COOKIE, &tok)
            .max_age(idn_web::login_life())
            .same_site(same_site)
            .to_string(),
    )];
    (cookie, Json(json!({"ok": true, "user": name}))).into_response()
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use futures_util::StreamExt as _;

    /// A body sent whole goes on as it came; one that isn't in time, or is too long, is
    /// refused and its connection closed.
    #[tokio::test]
    async fn a_body_has_its_time() {
        let post = |b: axum::body::Body| Request::post("/api/login").body(b).unwrap();
        let time = Duration::from_millis(100);
        let r = whole(post("{}".into()), time).await.unwrap();
        assert_eq!(r.uri().path(), "/api/login");
        let b = axum::body::to_bytes(r.into_body(), 100).await.unwrap();
        assert_eq!(&b[..], b"{}");
        // A byte, then nothing.
        let first = futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from("{"))]);
        let slow = axum::body::Body::from_stream(first.chain(futures_util::stream::pending()));
        let r = whole(post(slow), time).await.unwrap_err();
        assert_eq!(r.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(r.headers()[header::CONNECTION], "close");
        let long = whole(post(vec![b' '; BODY_MOST + 1].into()), time).await;
        assert_eq!(long.unwrap_err().status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}

#[cfg(test)]
mod route_tests;

#[cfg(test)]
mod error_format_tests {
    use super::*;

    /// The framework's plain-text refusals become the one JSON error format; JSON
    /// answers, successes and other headers are left as they are (a lab check).
    #[test]
    fn framework_refusals_are_json() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let plain = (StatusCode::UNPROCESSABLE_ENTITY, "Failed to deserialize").into_response();
            let r = json_errors(plain).await;
            assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(r.headers()[header::CONTENT_TYPE], "application/json");
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
            let v: Value = serde_json::from_slice(&b).unwrap();
            assert_eq!(
                v,
                json!({"ok": false, "error": "Failed to deserialize", "code": "bad_request"})
            );
            // An empty 405 keeps its Allow and gets the status's reason.
            let mut empty = StatusCode::METHOD_NOT_ALLOWED.into_response();
            empty
                .headers_mut()
                .insert(header::ALLOW, "GET".parse().unwrap());
            let r = json_errors(empty).await;
            assert_eq!(r.headers()[header::ALLOW], "GET");
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&b).unwrap()["error"],
                "Method Not Allowed"
            );
            // Our own JSON error and a success: untouched.
            let r = json_errors(err(StatusCode::UNAUTHORIZED, "sign in")).await;
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&b).unwrap()["error"],
                "sign in"
            );
            let ok = json_errors("hello".into_response()).await;
            assert_eq!(ok.status(), StatusCode::OK);
        });
    }
}
