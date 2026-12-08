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
}

pub(super) async fn mint(
    State(app): State<App>,
    h: HeaderMap,
    Json(b): Json<MintBody>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let hours = b.hours.unwrap_or(24.0).clamp(0.01, 24.0 * 366.0);
    match app
        .sm
        .mint_token(b.name, b.tags, Duration::from_secs_f64(hours * 3600.0))
    {
        Ok((text, rec)) => {
            app.sm.audit(
                &who(&app, &h),
                "",
                "token.mint",
                serde_json::json!({ "id": rec.id, "name": rec.name, "tags": rec.tags,
                    "expires_ms": rec.expires_ms }),
            );
            Json(serde_json::json!({
                "token": text,
                "id": rec.id,
                "name": rec.name,
                "tags": rec.tags,
                "expires_ms": rec.expires_ms,
            }))
            .into_response()
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(e) => fail(e),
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
    h: HeaderMap,
    parts: axum::http::request::Parts,
    body: axum::body::Bytes,
) -> Response {
    // (The token's and the users' checks read the users file: off the runtime's workers.)
    let peer = remote(&h, &parts);
    let r = tokio::task::spawn_blocking(move || engine_token_for(&app, &h, &peer, &body)).await;
    r.unwrap_or_else(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "the token wasn't made"))
}

fn engine_token_for(app: &App, h: &HeaderMap, peer: &str, body: &[u8]) -> Response {
    let not_a_person = || {
        err(
            StatusCode::FORBIDDEN,
            "an access token of a site user needed (not the API key or a named key)",
        )
    };
    if api_key_given(app, h) {
        return not_a_person();
    }
    let Some((role, sub)) = caller(&app.sm, &app.key, h) else {
        return refused(h);
    };
    if sub.starts_with("key:") {
        return not_a_person();
    }
    match app.sm.site_users().try_role(&sub) {
        Ok(Some(_)) => {}
        Ok(None) => return not_a_person(),
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, format!("the users: {e}")),
    }
    let ask: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let client = super::client_of(h);
    // The token presented: the new one ends no later (seconds left, one kept back for
    // the second the new one may be issued in).
    let left = web::bearer(h)
        .and_then(|t| app.sm.site_api_token(t))
        .map(|c| c.exp.saturating_sub(idn_common::epoch::secs() + 1))
        .unwrap_or(0);
    let (status, answer) = match crate::tokens::Ask::parse(&ask) {
        Err(e) => (StatusCode::BAD_REQUEST, Err(e)),
        Ok(_) if left == 0 => (
            StatusCode::FORBIDDEN,
            Err("the token presented is at its end: sign in again".to_owned()),
        ),
        Ok(a) if a.engine == crate::tokens::SITE_API => (
            StatusCode::FORBIDDEN,
            Err(format!(
                "no token for {} from a token (it would outlive this one): sign in \
                 (POST /api/v1/token on the Site Manager's API) for a new one",
                crate::tokens::SITE_API
            )),
        ),
        Ok(mut a) => match crate::tokens::refusal(role, &a) {
            Some(why) => (StatusCode::FORBIDDEN, Err(why)),
            None => {
                a.ttl = a.ttl.min(left);
                (
                    StatusCode::BAD_REQUEST,
                    crate::tokens::issue_on(app.sm.authority(), &sub, &a),
                )
            }
        },
    };
    app.sm.site_users().audit_store().write(
        &sub,
        peer,
        &client,
        "token",
        &ask,
        answer.as_ref().err().map(String::as_str),
    );
    match answer {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(status, e),
    }
}

pub(super) async fn tokens(State(app): State<App>, h: HeaderMap) -> Response {
    // Tokens are admin's (Was any signed-in user, a viewer too: deep bug run 2026-11-09.)
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    match app.sm.tokens() {
        // Never the secret.
        Ok(v) => Json(
            v.into_iter()
                .map(|t| {
                    serde_json::json!({
                        "id": t.id, "name": t.name, "tags": t.tags, "created_ms": t.created_ms,
                        "expires_ms": t.expires_ms, "used_by": t.used_by,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => fail(e),
    }
}

pub(super) async fn withdraw(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    match app.sm.revoke_token(&id) {
        Ok(true) => {
            app.sm.audit(
                &who(&app, &h),
                "",
                "token.withdraw",
                serde_json::json!({ "id": id }),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "no such token"),
        Err(e) => fail(e),
    }
}

/// `GET /api/machines`: every machine, however it is connected (idn-site-manager.md §SM.7),
/// the same list as `GET /api/v1/machines`: the site authority's devices with their
/// Nodes' reports, joined with the link's records and values, each with its `compat`
/// (sidecar §SC.3.5), its health values and its part of the roll-up.
pub(super) async fn machines(State(app): State<App>, h: HeaderMap) -> Response {
    if !authorised(&app, &h) {
        return refused(&h);
    }
    let sm = app.sm.clone();
    // (The store and the broker's retained values read off the runtime's threads.)
    let list = tokio::task::spawn_blocking(move || {
        let a = sm.authority();
        let (devices, reports, linked) = (a.devices(), a.node_reports(), sm.link_sides());
        let roll = crate::attention::rollup(
            &devices,
            &reports,
            &linked,
            &crate::attention::own_version(),
            &serde_json::Value::Null,
        );
        crate::status::machine_list(&devices, &reports, &linked, &roll["attention"])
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
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    // Listed for good too (so a restore and the revocations the application applies
    // keep it revoked), and a machine recovered after a restore, which the site CA's own
    // list doesn't hold, is revoked as well (sidecar §SC.5). Audited there.
    let by = who(&app, &h);
    let r = app.sm.revoke_machine(&fp, &by);
    // (A revoke done is audited where it is done; one refused here.)
    let refused = match &r {
        Ok(true) => None,
        Ok(false) => Some("no such machine".to_owned()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(e) = &refused {
        app.sm.audit_result(
            &by,
            &fp,
            "revoke",
            serde_json::json!({ "fingerprint": fp }),
            Some(e),
        );
    }
    match r {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "no such machine"),
        Err(e) => fail(e),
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
    h: HeaderMap,
    Path(fp): Path<String>,
    Json(b): Json<CommandBody>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    if !idn_link::wire::valid_kind(&b.kind) {
        return err(
            StatusCode::BAD_REQUEST,
            "type: lower-case letters, digits, '.', '-', '_'",
        );
    }
    if idn_link::wire::reserved_kind(&b.kind) {
        return err(
            StatusCode::FORBIDDEN,
            "types starting idn. or remote. are the Site Manager's own",
        );
    }
    let payload = match b.payload {
        serde_json::Value::String(s) => s.into_bytes(),
        serde_json::Value::Null => Vec::new(),
        v => serde_json::to_vec(&v).unwrap_or_default(),
    };
    let timeout = Duration::from_secs_f64(b.timeout_s.unwrap_or(30.0).clamp(1.0, 300.0));
    let sent = app.sm.command(&fp, &b.kind, payload, timeout).await;
    // An operator acting on a machine: recorded whatever its answer.
    app.sm.audit(
        &who(&app, &h),
        &fp,
        "machine.command",
        serde_json::json!({
            "type": b.kind,
            "status": sent.as_ref().ok().map(|(st, _)| *st),
            "error": sent.as_ref().err().map(|e| e.to_string()),
        }),
    );
    match sent {
        Ok((st, p)) => Json(serde_json::json!({
            "status": st,
            "ok": st == idn_link::wire::ST_OK,
            "payload": String::from_utf8_lossy(&p),
        }))
        .into_response(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct DownBody {
    /// The topic as the machine's own broker will carry it (idn-site-manager.md §SM.6.4), no `idn/` prefix.
    topic: String,
    /// A string is sent as its UTF-8 bytes; anything else as JSON.
    #[serde(default)]
    payload: serde_json::Value,
    #[serde(default)]
    retain: bool,
    qos: Option<u8>,
}

/// `POST /api/machines/{fp}/to`: published on the machine's own MQTT broker (idn-site-manager.md §SM.6.4),
/// what `idn/<machine>/to/<topic>` does on the site's broker. It waits in the machine's
/// queue while the machine is away and is delivered in order when its link is back.
pub(super) async fn send_to(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
    Json(b): Json<DownBody>,
) -> Response {
    // Writes to the plant: an operator's role, as a command is.
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    // A machine known and not revoked, its queue not full (the same checks as MQTT's
    // `to/` topic).
    let m = match app.sm.down_open(&fp) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return err(StatusCode::NOT_FOUND, "no such machine");
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            return err(StatusCode::SERVICE_UNAVAILABLE, e.to_string());
        }
        Err(e) => return fail(e),
    };
    // MQTT's own limits, which the wire kept for the `to/` topic and a JSON body doesn't:
    // a topic is 1 to 65535 bytes with no NUL and no wildcard.
    if b.topic.is_empty()
        || b.topic.len() > u16::MAX as usize
        || b.topic.contains('\0')
        || !rumqttc::v5::mqttbytes::valid_topic(&b.topic)
    {
        return err(
            StatusCode::BAD_REQUEST,
            "topic: a topic to publish on the machine's broker: 1 to 65535 bytes, no \
             wildcard, no NUL",
        );
    }
    let qos = b.qos.unwrap_or(1);
    if qos > 1 {
        return err(StatusCode::BAD_REQUEST, "qos: 0 or 1");
    }
    let payload = match b.payload {
        serde_json::Value::String(s) => s.into_bytes(),
        serde_json::Value::Null => Vec::new(),
        v => serde_json::to_vec(&v).unwrap_or_default(),
    };
    let msg = idn_mqtt::Msg::new(&b.topic, payload, qos, b.retain);
    let it = idn_link::wire::Item::new(
        idn_link::wire::OP_MESSAGE,
        "idn.mqtt",
        idn_mqtt::bridge_encode(&msg),
    );
    let sent = app.sm.send_down(&fp, &it);
    // Writing to the plant: recorded whether or not it was queued, as a command is.
    app.sm.audit(
        &who(&app, &h),
        &fp,
        "machine.publish",
        serde_json::json!({ "machine": m.topic, "topic": b.topic, "retain": b.retain,
            "id": it.id_hex(), "error": sent.as_ref().err().map(|e| e.to_string()) }),
    );
    match sent {
        Ok(()) => Json(serde_json::json!({ "id": it.id_hex() })).into_response(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct InboxQuery {
    #[serde(default)]
    after: u64,
    limit: Option<usize>,
}

pub(super) async fn inbox(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<InboxQuery>,
) -> Response {
    // The plant's data: operators (Was any signed-in user, a viewer too: deep bug run 2026-11-09.)
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    // Nothing after the last number there can be, and none asked for: none (the inbox's
    // `after + 1` overflowed, and a limit of 0 still gave one).
    let limit = q.limit.unwrap_or(100).min(1000);
    if limit == 0 || q.after == u64::MAX {
        return Json(Vec::<serde_json::Value>::new()).into_response();
    }
    match app.sm.inbox(q.after, limit) {
        Ok(v) => Json(
            v.into_iter()
                .map(|(seq, fp, at, it)| {
                    serde_json::json!({
                        "seq": seq, "machine": fp, "arrived_ms": at, "op": it.op,
                        "id": it.id_hex(), "time_ms": it.time_ms, "type": it.kind,
                        "payload": String::from_utf8_lossy(&it.payload),
                    })
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => fail(e),
    }
}

pub(super) async fn inbox_done(
    State(app): State<App>,
    h: HeaderMap,
    Path(seq): Path<u64>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    match app.sm.inbox_done(seq) {
        Ok(()) => {
            app.sm.audit(
                &who(&app, &h),
                "",
                "inbox.done",
                serde_json::json!({ "seq": seq }),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => fail(e),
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
    h: HeaderMap,
    Path(id): Path<String>,
    Json(b): Json<RequestAnswer>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let payload = match (b.payload_b64, b.payload) {
        (Some(t), _) => match idn_common::text::unbase64(t.trim().as_bytes()) {
            Some(v) => v,
            None => return err(StatusCode::BAD_REQUEST, "payload_b64 isn't base64"),
        },
        (None, Some(serde_json::Value::String(t))) => t.into_bytes(),
        (None, Some(v)) => v.to_string().into_bytes(),
        (None, None) => Vec::new(),
    };
    let bytes = payload.len();
    if !app.sm.answer_request(&id, b.status, payload) {
        return err(StatusCode::NOT_FOUND, "no such request waiting");
    }
    app.sm.audit(
        &who(&app, &h),
        "",
        "request.answer",
        serde_json::json!({ "request": id, "status": b.status, "bytes": bytes }),
    );
    StatusCode::NO_CONTENT.into_response()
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
    ws.protocols(["mqtt"])
        .max_message_size(17 << 20)
        .on_upgrade(move |socket| async move {
            broker
                .serve(idn_link::transport::axum_bytes(socket), from)
                .await;
        })
}
