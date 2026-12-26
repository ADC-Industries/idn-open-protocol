//! The machines' API (idn-site-manager.md §SM.11): enrolment tokens, machines, commands, the inbox, the
//! site broker's WebSocket and users.

use super::*;

#[derive(Deserialize)]
pub(super) struct MintBody {
    name: Option<String>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
    /// Hours the token is valid (24 by default, at most a year).
    hours: Option<f64>,
    /// The machine joins as waiting, to be admitted by an administrator.
    #[serde(default)]
    waiting: bool,
}

/// `POST /api/tokens {name?, tags?, hours?, waiting?}` (admins):
/// [`crate::site_api::site_admin::token_mint`].
pub(super) async fn mint(State(app): State<App>, c: Caller, Json(b): Json<MintBody>) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = c.need(&app, link_needs("POST", "tokens")) {
        return e;
    }
    let ask = crate::site_api::site_admin::MintAsk {
        name: b.name,
        tags: b.tags,
        hours: b.hours,
        waiting: b.waiting,
    };
    match crate::site_api::site_admin::token_mint(&app.sm, ask, &c.name).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `POST /api/token {aud: {engine, machine?}, scope, ttl_s?}` (§SM.11, §SM.3.5): an
/// engine token (`app:voice` for a phone's Voice sign-in, a desk's, …) for the site user
/// whose access token for this API ([`crate::tokens::SITE_API`]) is the Bearer, as the LAN
/// API's `POST /api/v1/token` gives one: the scopes their role (at most their token's)
/// allows ([`crate::tokens::allowed`]). Not for the API key, a named key, or a name that is
/// no site user (a host program's own: its host issues its tokens): 403. Never a token for
/// this API itself (`app:site-manager`: a token can't renew itself; 403), and never one
/// living past the token presented (its `exp` capped at that one's). Audited (`token`),
/// refusals of a site user too.
pub(super) async fn engine_token(
    State(app): State<App>,
    c: Caller,
    h: HeaderMap,
    parts: axum::http::request::Parts,
    body: axum::body::Bytes,
) -> Response {
    // (The users' checks read the users file: off the runtime's workers.)
    let peer = remote(&h, &parts);
    let r = tokio::task::spawn_blocking(move || engine_token_for(&app, c, &h, &peer, &body)).await;
    r.unwrap_or_else(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "the token wasn't made"))
}

fn engine_token_for(app: &App, c: Caller, h: &HeaderMap, peer: &str, body: &[u8]) -> Response {
    let not_a_person = || {
        err(
            StatusCode::FORBIDDEN,
            "an access token of a site user needed (not the API key or a named key)",
        )
    };
    if api_key_given(app, h) {
        return not_a_person();
    }
    let Caller {
        role, name: sub, ..
    } = c;
    if sub.starts_with("key:") {
        return not_a_person();
    }
    match app.sm.site_users().try_role(&sub) {
        Ok(Some(_)) => {}
        Ok(None) => return not_a_person(),
        Err(e) => {
            return idn_web::axum::refused(
                StatusCode::SERVICE_UNAVAILABLE,
                idn_common::code::Code::Busy,
                format!("the users: {e}"),
            );
        }
    }
    let ask: serde_json::Value = match crate::requests::json_body(body) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let client = super::client_of(h);
    // The token presented: the new one ends no later (seconds left, one kept back for
    // the second the new one may be issued in).
    let left = web::bearer(h)
        .and_then(|t| app.sm.site_api_token(t))
        .map(|c| c.exp.saturating_sub(idn_common::epoch::secs() + 1))
        .unwrap_or(0);
    let who = crate::site_api::TokenCaller {
        sub: &sub,
        role,
        token_left: Some(left),
    };
    let name = app.sm.log_name();
    let answer = crate::site_api::engine_token(
        app.sm.authority(),
        app.sm.site_store(),
        &who,
        &ask,
        name.as_deref(),
    );
    app.sm.site_users().audit_store().write(
        &sub,
        peer,
        &client,
        "token",
        &ask,
        answer.as_ref().err().map(|e| e.message()),
    );
    match answer {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/tokens` (admins): [`crate::site_api::site_admin::tokens_list`].
pub(super) async fn tokens(State(app): State<App>, h: HeaderMap) -> Response {
    // Tokens are admin's (Was any signed-in user, a viewer too.)
    if let Err(e) = require(&app, &h, link_needs("GET", "tokens")) {
        return e;
    }
    match crate::site_api::site_admin::tokens_list(&app.sm) {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/waiting` (admins): everything that waits for a person's answer, as the LAN
/// API's `GET /api/v1/waiting` ([`crate::waiting`]).
pub(super) async fn waiting(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "waiting")) {
        return e;
    }
    let r = crate::site_api::messages::off_workers(&app.sm, |sm| {
        Ok(crate::waiting::with_tokens(sm.authority(), &sm.waiting()?))
    })
    .await;
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `POST /api/tokens/{id}/admit` (admins): [`crate::site_api::site_admin::token_decide`].
pub(super) async fn admit(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    decide(app, h, id, true).await
}

/// `POST /api/tokens/{id}/refuse` (admins): [`crate::site_api::site_admin::token_decide`].
pub(super) async fn refuse(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    decide(app, h, id, false).await
}

async fn decide(app: App, h: HeaderMap, id: String, admit: bool) -> Response {
    // Changes the site: the role for it (the API key has every role).
    let c = match require(
        &app,
        &h,
        link_needs("POST", if admit { "token_admit" } else { "token_refuse" }),
    ) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match crate::site_api::site_admin::token_decide(&app.sm, &id, admit, &c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

/// `DELETE /api/tokens/{id}` (admins): [`crate::site_api::site_admin::token_withdraw`].
pub(super) async fn withdraw(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    let c = match require(&app, &h, link_needs("DELETE", "tokens")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match crate::site_api::site_admin::token_withdraw(&app.sm, &id, &c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/machines`: every machine, however it is connected (idn-site-manager.md §SM.7),
/// the one list ([`crate::site_api::machines`]) `GET /api/v1/machines` gives: the site
/// authority's devices with their Nodes' reports, joined with the link's records and
/// values, each with its `compat` (sidecar §SC.3.5), its health values and its part of the
/// roll-up (a rollout's problems too).
pub(super) async fn machines(State(app): State<App>, h: HeaderMap) -> Response {
    if !authorised(&app, &h) {
        return refused(&h);
    }
    let sm = app.sm.clone();
    // (The store and the broker's retained values read off the runtime's threads.)
    let list = tokio::task::spawn_blocking(move || {
        crate::site_api::machines(
            sm.authority(),
            &sm.link_sides(),
            &sm.lan_tags(),
            &sm.updates().job(),
        )
    })
    .await;
    match list {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(std::io::Error::other(e.to_string())),
    }
}

pub(super) async fn revoke(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    let c = match require(&app, &h, link_needs("POST", "revoke")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // The one rule (crate::site_api::revoke): listed for good too (so a restore and the
    // revocations the application applies keep it revoked), and a machine recovered after
    // a restore, which the site CA's own list doesn't hold, is revoked as well (sidecar
    // §SC.5). A revoke done is audited where it is done; one refused here.
    let by = c.name;
    // (Its commits off the runtime's workers.)
    let (sm, f2, b2) = (app.sm.clone(), fp.clone(), by.clone());
    let revoked = tokio::task::spawn_blocking(move || crate::site_api::revoke(&sm, &f2, &b2))
        .await
        .unwrap_or_else(|e| Err(crate::site_api::ApiError::Internal(e.to_string().into())));
    match revoked {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            app.sm.audit_result(
                &by,
                &fp,
                "revoke",
                serde_json::json!({ "fingerprint": fp }),
                Some(e.message()),
            );
            api_err(&e)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct CommandBody {
    #[serde(rename = "type")]
    kind: String,
    /// A string is sent as its UTF-8 bytes; anything else as JSON.
    #[serde(default)]
    payload: serde_json::Value,
    timeout_s: Option<f64>,
}

pub(super) async fn command(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    Json(b): Json<CommandBody>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = c.need(&app, link_needs("POST", "command")) {
        return e;
    }
    match crate::site_api::messages::command_send(
        &app.sm,
        &fp,
        &b.kind,
        b.payload,
        b.timeout_s,
        &c.name,
    )
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct DownBody {
    /// The topic as the machine's own broker will carry it (idn-site-manager.md §SM.6.4), no `idn/` prefix.
    topic: String,
    /// A string is sent as its UTF-8 bytes; anything else as JSON.
    #[serde(default)]
    payload: serde_json::Value,
    /// The payload's bytes in base64, instead of `payload`.
    payload_b64: Option<String>,
    #[serde(default)]
    retain: bool,
    qos: Option<u8>,
}

/// `POST /api/machines/{fp}/to`: published on the machine's own MQTT broker (idn-site-manager.md §SM.6.4),
/// what `idn/<machine>/to/<topic>` does on the site's broker. It waits in the machine's
/// queue while the machine is away and is delivered in order when its link is back
/// ([`crate::site_api::messages::down_send`]).
pub(super) async fn send_to(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    Json(b): Json<DownBody>,
) -> Response {
    // Writes to the plant: an operator's role, as a command is.
    if let Err(e) = c.need(&app, link_needs("POST", "to_machine")) {
        return e;
    }
    let d = crate::site_api::messages::DownMessage {
        topic: b.topic,
        payload: b.payload,
        payload_b64: b.payload_b64,
        retain: b.retain,
        qos: b.qos,
    };
    match crate::site_api::messages::down_send(&app.sm, &fp, d, &c.name).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/machines/{fp}/to` (operators): what waits to go down to the machine, oldest
/// first, the first 1000: `[{id, type, time_ms, tries}]`.
pub(super) async fn down_list(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "to_machine")) {
        return e;
    }
    match crate::site_api::messages::down_list(&app.sm, fp).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `DELETE /api/machines/{fp}/to/{id}` (admins, as cancelling a held command is): one item
/// waiting to go down dropped (one the machine won't take, before its tries run out).
/// 204, or 404 when it isn't waiting. Audited.
pub(super) async fn down_drop(
    State(app): State<App>,
    h: HeaderMap,
    Path((fp, id)): Path<(String, String)>,
) -> Response {
    let c = match require(&app, &h, link_needs("DELETE", "to_machine")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match crate::site_api::messages::down_drop(&app.sm, &fp, &id, &c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct InboxQuery {
    #[serde(default)]
    after: u64,
    limit: Option<usize>,
}

/// `GET /api/inbox?after=&limit=` (operators): [`crate::site_api::messages::inbox_list`].
pub(super) async fn inbox(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<InboxQuery>,
) -> Response {
    // The plant's data: operators (Was any signed-in user, a viewer too.)
    if let Err(e) = require(&app, &h, link_needs("GET", "inbox")) {
        return e;
    }
    match crate::site_api::messages::inbox_list(&app.sm, q.after, q.limit).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `POST /api/inbox/{seq}/done` (admins): [`crate::site_api::messages::inbox_done`].
pub(super) async fn inbox_done(
    State(app): State<App>,
    h: HeaderMap,
    Path(seq): Path<u64>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    let c = match require(&app, &h, link_needs("POST", "inbox_done")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match crate::site_api::messages::inbox_done(&app.sm, seq, &c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

/// An answer to a machine's request (§SM.11): `payload` (JSON, sent as its text; a
/// string is sent as it is), or `payload_b64` (bytes); `status` a link status, 0 (OK)
/// unless given.
#[derive(Deserialize)]
pub(super) struct RequestAnswer {
    #[serde(default)]
    status: u8,
    #[serde(default)]
    payload: Option<serde_json::Value>,
    #[serde(default)]
    payload_b64: Option<String>,
}

/// `POST /api/requests/{id}/answer` (operators): 204, or 404 when the request isn't
/// waiting (answered already, timed out or unknown). Audited.
pub(super) async fn request_answer(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<String>,
    Json(b): Json<RequestAnswer>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "request_answer")) {
        return e;
    }
    let r = crate::site_api::messages::answer_payload(b.payload_b64, b.payload).and_then(|p| {
        crate::site_api::messages::request_answer(&app.sm, &id, b.status, p, &c.name)
    });
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

/// MQTT over a WebSocket (subprotocol `mqtt`), through the same tunnel as the link.
pub(super) async fn mqtt_ws(
    State(app): State<App>,
    headers: HeaderMap,
    parts: axum::http::request::Parts,
    ws: WebSocketUpgrade,
) -> Response {
    let from = remote(&headers, &parts);
    let broker = app.sm.broker().clone();
    // (Before anything is upgraded, as for a machine's link.)
    if !broker.has_room(&from) {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many connections logging in",
        );
    }
    ws.protocols(["mqtt"])
        .max_message_size(17 << 20)
        .on_upgrade(move |socket| async move {
            broker
                .serve(idn_link::transport::axum_bytes(socket), from)
                .await;
        })
}
