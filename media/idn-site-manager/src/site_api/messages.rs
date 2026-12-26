//! The machines' messages through the Site Manager (idn-site-manager.md §SM.6, §SM.11):
//! the inbox, machines' requests, dead letters, held commands, commands and what waits to
//! go down to a machine. Each operation is written once here: a
//! handler checks its caller's role, reads its request, calls one of these with the name
//! the caller is audited under, and writes the answer or [`ApiError`]. Their store work
//! runs off the runtime's workers ([`off_workers`]); their audit lines are written where
//! the handler ran, so they keep the request's address and client.

use super::ApiError;
use crate::link::server::{Machine, SiteManager, WaitingDown};
use idn_common::code::Refusal;
use std::io;
use std::time::Duration;

/// A blocking step of an operation (a store commit or read, a wait on a machine) run off
/// the runtime's workers; a task that didn't finish is an I/O error with its reason.
pub(crate) async fn off_workers_io<T: Send + 'static>(
    sm: &SiteManager,
    f: impl FnOnce(&SiteManager) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let sm = sm.clone();
    tokio::task::spawn_blocking(move || f(&sm))
        .await
        .unwrap_or_else(|e| Err(idn_common::err::other(e)))
}

/// [`off_workers_io`] with its error as the API answers it ([`ApiError::from`]: by the
/// I/O error's kind).
pub(crate) async fn off_workers<T: Send + 'static>(
    sm: &SiteManager,
    f: impl FnOnce(&SiteManager) -> io::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    off_workers_io(sm, f).await.map_err(ApiError::from)
}

/// A payload as a request body gives it: a string as its UTF-8 bytes, nothing (null) as
/// none, anything else as its JSON.
pub(crate) fn payload_bytes(v: serde_json::Value) -> Vec<u8> {
    match v {
        serde_json::Value::String(s) => s.into_bytes(),
        serde_json::Value::Null => Vec::new(),
        v => serde_json::to_vec(&v).unwrap_or_default(),
    }
}

// --- The inbox and machines' requests ----------------------------------------------------

/// The most inbox items one read gives when the caller doesn't say (`limit`).
pub const INBOX_DEFAULT: usize = 100;

/// The most inbox items one read gives.
pub const INBOX_MOST: usize = 1000;

/// `GET /api/inbox?after=&limit=` (operators): the stored items after `after`, oldest
/// first, at most `limit` ([`INBOX_DEFAULT`] when not given, [`INBOX_MOST`] at most), each
/// as the event stream gives it ([`SiteManager::stream_item`]) without its `msg`: one item
/// has one form however it is read. (Here it had another: the machine's fingerprint as
/// `machine`, `op` a number, and a binary payload as text its bytes couldn't be got back
/// from.) Nothing after the last number there can be, or none asked for: none.
pub(crate) async fn inbox_list(
    sm: &SiteManager,
    after: u64,
    limit: Option<usize>,
) -> Result<Vec<serde_json::Value>, ApiError> {
    let limit = limit.unwrap_or(INBOX_DEFAULT).min(INBOX_MOST);
    if limit == 0 || after == u64::MAX {
        return Ok(Vec::new());
    }
    off_workers(sm, move |sm| {
        let items = sm.inbox(after, limit)?;
        Ok(items
            .into_iter()
            .map(|(seq, fp, at, it)| {
                let mut v = sm.stream_item(seq, &fp, at, &it);
                if let Some(o) = v.as_object_mut() {
                    o.remove("msg");
                }
                v
            })
            .collect())
    })
    .await
}

/// `POST /api/inbox/{seq}/done` (admins): an inbox item taken, by `by`; audited
/// `inbox.done`.
pub(crate) async fn inbox_done(sm: &SiteManager, seq: u64, by: &str) -> Result<(), ApiError> {
    off_workers(sm, move |sm| sm.inbox_done(seq)).await?;
    sm.audit(by, "", "inbox.done", serde_json::json!({ "seq": seq }));
    Ok(())
}

/// An answer's bytes as a request gives them: `payload_b64` (bytes, 400 when it isn't
/// base64) before `payload` (JSON, sent as its text; a string as it is); neither: none.
pub(crate) fn answer_payload(
    payload_b64: Option<String>,
    payload: Option<serde_json::Value>,
) -> Result<Vec<u8>, ApiError> {
    Ok(match (payload_b64, payload) {
        (Some(t), _) => match idn_common::text::unbase64(t.trim().as_bytes()) {
            Some(v) => v,
            None => return Err(ApiError::BadRequest("payload_b64 isn't base64".into())),
        },
        (None, Some(serde_json::Value::String(t))) => t.into_bytes(),
        (None, Some(v)) => v.to_string().into_bytes(),
        (None, None) => Vec::new(),
    })
}

/// `POST /api/requests/{id}/answer` (operators): machine request `id` answered with
/// `status` and `payload` ([`answer_payload`]), by `by`; audited `request.answer`. Not
/// waiting (answered already, timed out or unknown): 404.
pub(crate) fn request_answer(
    sm: &SiteManager,
    id: &str,
    status: u8,
    payload: Vec<u8>,
    by: &str,
) -> Result<(), ApiError> {
    let bytes = payload.len();
    if !sm.answer_request(id, status, payload) {
        return Err(ApiError::NotFound("no such request waiting".into()));
    }
    sm.audit(
        by,
        "",
        "request.answer",
        serde_json::json!({ "request": id, "status": status, "bytes": bytes }),
    );
    Ok(())
}

// --- Dead letters (§SM.6.5) ----------------------------------------------------------------

/// `GET /api/dead-letters?all=` (any role): the dead letters, the resolved ones too with
/// `all`.
pub(crate) async fn dead_letters(
    sm: &SiteManager,
    all: bool,
) -> Result<Vec<serde_json::Value>, ApiError> {
    off_workers(sm, move |sm| sm.dead_letters(all)).await
}

/// `GET /api/dead-letters/{n}` (any role): one dead letter; `full` (an operator and up)
/// with the item it holds, else without it (an operator's to read, §SM.3.2). None so
/// numbered: 404.
pub(crate) async fn dead_letter(
    sm: &SiteManager,
    n: u64,
    full: bool,
) -> Result<serde_json::Value, ApiError> {
    let Some(mut v) = off_workers(sm, move |sm| sm.dead_letter(n)).await? else {
        return Err(no_dead_letter());
    };
    if !full {
        crate::link::http::hidden_for_viewer(&mut v);
    }
    Ok(v)
}

/// `POST /api/dead-letters {id, code?, reason}` (operators): an application refusing an
/// item (as `idn/<machine>/nack/<id>` over MQTT), by `by`: `{"dead_letter": n}`.
pub(crate) async fn dead_refuse(
    sm: &SiteManager,
    id: String,
    code: Option<String>,
    reason: String,
    by: String,
) -> Result<serde_json::Value, ApiError> {
    let body = serde_json::json!({ "code": code, "reason": reason });
    let n = off_workers(sm, move |sm| sm.refuse(&id, &body, &by)).await?;
    Ok(serde_json::json!({ "dead_letter": n }))
}

/// `POST /api/dead-letters/{n}/retry` (operators): sent where it goes again (down to its
/// machine, a sidecar's back into the inbox, else the broker), by `by`. None: 404.
pub(crate) async fn dead_retry(sm: &SiteManager, n: u64, by: String) -> Result<(), ApiError> {
    if off_workers(sm, move |sm| sm.retry_dead(n, &by)).await? {
        Ok(())
    } else {
        Err(no_dead_letter())
    }
}

/// `POST /api/dead-letters/{n}/resolve {note}` (operators): marked resolved by `by`.
/// None: 404.
pub(crate) async fn dead_resolve(
    sm: &SiteManager,
    n: u64,
    by: String,
    note: String,
) -> Result<(), ApiError> {
    if off_workers(sm, move |sm| sm.resolve_dead(n, &by, &note)).await? {
        Ok(())
    } else {
        Err(no_dead_letter())
    }
}

/// No dead letter so numbered: 404.
fn no_dead_letter() -> ApiError {
    ApiError::NotFound("no such dead letter".into())
}

// --- Held commands (§SM.6.3) and commands ---------------------------------------------------

/// `GET /api/commands` (any role): the commands held now.
pub(crate) async fn commands_held(sm: &SiteManager) -> Result<Vec<serde_json::Value>, ApiError> {
    off_workers(sm, |sm| Ok(sm.held_commands())).await
}

/// `DELETE /api/commands/{id}` (admins): a held command cancelled by `by` (audited where
/// it is done). None so held: 404.
pub(crate) async fn command_cancel(
    sm: &SiteManager,
    id: String,
    by: String,
) -> Result<(), ApiError> {
    if off_workers(sm, move |sm| sm.cancel_command(&id, &by)).await? {
        Ok(())
    } else {
        Err(ApiError::NotFound("no such held command".into()))
    }
}

/// A command's type as an application may send one: its form (400), and none of the
/// Site Manager's own (`idn.`, `remote.`: 403).
pub(crate) fn command_kind_ok(kind: &str) -> Result<(), ApiError> {
    if !idn_link::wire::valid_kind(kind) {
        return Err(ApiError::BadRequest(
            "type: lower-case letters, digits, '.', '-', '_'".into(),
        ));
    }
    if idn_link::wire::reserved_kind(kind) {
        return Err(ApiError::Forbidden(
            "types starting idn. or remote. are the Site Manager's own".into(),
        ));
    }
    Ok(())
}

/// The longest a command waits for its answer: `timeout_s` (30 s when not given), 1 to
/// 300 s.
pub(crate) fn command_timeout(timeout_s: Option<f64>) -> Duration {
    Duration::from_secs_f64(timeout_s.unwrap_or(30.0).clamp(1.0, 300.0))
}

/// `POST /api/machines/{fp}/command {type, payload, timeout_s?}` (operators): a request
/// sent to the connected machine's program ([`command_kind_ok`], [`payload_bytes`],
/// [`command_timeout`]), its answer waited for: `{status, ok, payload}`, the payload as
/// text (and its bytes in `payload_b64` when they aren't UTF-8), with
/// the `error` and `code` of one that isn't ok ([`machine_refusal`](crate::machine_ops::machine_refusal)).
/// No such machine: 404; one not on the link now: 503.
/// Audited `machine.command` under `by` whatever its answer.
pub(crate) async fn command_send(
    sm: &SiteManager,
    fp: &str,
    kind: &str,
    payload: serde_json::Value,
    timeout_s: Option<f64>,
    by: &str,
) -> Result<serde_json::Value, ApiError> {
    command_kind_ok(kind)?;
    let payload = payload_bytes(payload);
    let sent = sm
        .command(fp, kind, payload, command_timeout(timeout_s))
        .await
        .map_err(|e| sm.ways().not_reached(fp, e));
    // An operator acting on a machine: recorded whatever its answer (under the name
    // checked before the wait).
    sm.audit(
        by,
        fp,
        "machine.command",
        serde_json::json!({
            "type": kind,
            "status": sent.as_ref().ok().map(|(st, _)| *st),
            "error": sent.as_ref().err().map(|e| e.to_string()),
        }),
    );
    let (st, p) = sent?;
    let mut said = serde_json::json!({
        "status": st,
        "ok": st == idn_link::wire::ST_OK,
        "payload": String::from_utf8_lossy(&p),
    });
    if std::str::from_utf8(&p).is_err() {
        said["payload_b64"] = idn_common::text::base64(&p).into();
    }
    if st != idn_link::wire::ST_OK {
        let no = crate::machine_ops::machine_refusal(&p);
        said["error"] = no.text.into();
        said["code"] = no.code.as_str().into();
    }
    Ok(said)
}

// --- What waits to go down to a machine (§SM.6.4) ------------------------------------------

/// A topic to publish on a machine's own broker, as MQTT takes one: 1 to 65535 bytes, no
/// NUL, no wildcard (400); and a QoS of 0 or 1 (400).
pub(crate) fn down_topic_ok(topic: &str, qos: u8) -> Result<(), ApiError> {
    if topic.is_empty()
        || topic.len() > u16::MAX as usize
        || topic.contains('\0')
        || !rumqttc::v5::mqttbytes::valid_topic(topic)
    {
        return Err(ApiError::BadRequest(
            "topic: a topic to publish on the machine's broker: 1 to 65535 bytes, no \
             wildcard, no NUL"
                .into(),
        ));
    }
    if qos > 1 {
        return Err(ApiError::BadRequest("qos: 0 or 1".into()));
    }
    Ok(())
}

/// What a message for a machine's own broker asks: its topic there (no `idn/` prefix),
/// its payload as the body gives it (`payload_b64`, bytes, before `payload`,
/// [`payload_bytes`]), retained or not, its QoS (1 when not given).
pub(crate) struct DownMessage {
    /// The topic on the machine's broker.
    pub topic: String,
    /// The payload as the request gives it.
    pub payload: serde_json::Value,
    /// The payload's bytes in base64 (400 when it isn't base64).
    pub payload_b64: Option<String>,
    /// Retained on the machine's broker.
    pub retain: bool,
    /// 0 or 1; 1 when not given.
    pub qos: Option<u8>,
}

/// Machine `fp` as something may go down to it: known and not revoked (404), its queue
/// not full (503) — the same checks as MQTT's `to/` topic. A message for its broker and a
/// file offered to it both ask this first.
pub(crate) fn down_open(sm: &SiteManager, fp: &str) -> Result<Machine, ApiError> {
    match sm.down_open(fp) {
        Ok(m) => Ok(m),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(ApiError::NotFound("no such machine".into()))
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            Err(ApiError::Unavailable(Refusal::from(&e).into()))
        }
        Err(e) => Err(e.into()),
    }
}

/// `POST /api/machines/{fp}/to` (operators): published on the machine's own broker
/// (what `idn/<machine>/to/<topic>` does on the site's), waiting in its queue while it is
/// away: `{"id"}`. A machine unknown or revoked: 404; its queue full: 503; the topic or
/// QoS wrong: 400. Audited `machine.publish` under `by`, queued or not.
pub(crate) async fn down_send(
    sm: &SiteManager,
    fp: &str,
    d: DownMessage,
    by: &str,
) -> Result<serde_json::Value, ApiError> {
    let m = down_open(sm, fp)?;
    let qos = d.qos.unwrap_or(1);
    down_topic_ok(&d.topic, qos)?;
    let payload = match d.payload_b64 {
        Some(b64) => answer_payload(Some(b64), None)?,
        None => payload_bytes(d.payload),
    };
    let msg = idn_mqtt::Msg::new(&d.topic, payload, qos, d.retain);
    let it = idn_link::wire::Item::new(
        idn_link::wire::OP_MESSAGE,
        crate::link::server::KIND_MQTT,
        idn_mqtt::bridge_encode(&msg),
    );
    let (f2, it2) = (fp.to_owned(), it.clone());
    let sent = off_workers_io(sm, move |sm| sm.send_down(&f2, &it2)).await;
    // Writing to the plant: recorded whether or not it was queued, as a command is.
    sm.audit(
        by,
        fp,
        "machine.publish",
        serde_json::json!({ "machine": m.topic, "topic": d.topic, "retain": d.retain,
            "id": it.id_hex(), "error": sent.as_ref().err().map(|e| e.to_string()) }),
    );
    sent?;
    Ok(serde_json::json!({ "id": it.id_hex() }))
}

/// `GET /api/machines/{fp}/to` (operators): what waits to go down to the machine, oldest
/// first, the first 1000.
pub(crate) async fn down_list(sm: &SiteManager, fp: String) -> Result<Vec<WaitingDown>, ApiError> {
    off_workers(sm, move |sm| sm.down_waiting(&fp, 1000)).await
}

/// `DELETE /api/machines/{fp}/to/{id}` (admins): one item waiting to go down dropped, by
/// `by`; audited `machine.drop_down`. Not waiting: 404.
pub(crate) async fn down_drop(
    sm: &SiteManager,
    fp: &str,
    id: &str,
    by: &str,
) -> Result<(), ApiError> {
    let (f2, id2) = (fp.to_owned(), id.to_owned());
    if !off_workers(sm, move |sm| sm.drop_down(&f2, &id2)).await? {
        return Err(ApiError::NotFound(
            "no such item waiting for this machine".into(),
        ));
    }
    sm.audit(by, fp, "machine.drop_down", serde_json::json!({ "id": id }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A payload as a body gives it: a string's bytes, nothing for null, else its JSON.
    #[test]
    fn a_payload_as_given() {
        assert_eq!(payload_bytes(serde_json::json!("on")), b"on".to_vec());
        assert!(payload_bytes(serde_json::Value::Null).is_empty());
        assert_eq!(
            payload_bytes(serde_json::json!({"a": 1})),
            br#"{"a":1}"#.to_vec()
        );
        assert_eq!(payload_bytes(serde_json::json!(5)), b"5".to_vec());
    }

    /// An answer's bytes: base64 first (400 when it isn't), then JSON's text, a string as
    /// it is; neither: none.
    #[test]
    fn an_answers_payload() {
        let b64 = idn_common::text::base64(b"\x00\x01ok");
        assert_eq!(
            answer_payload(Some(format!(" {b64} ")), Some(serde_json::json!("x"))).unwrap(),
            b"\x00\x01ok".to_vec()
        );
        let bad = answer_payload(Some("not base64!".into()), None).unwrap_err();
        assert_eq!(
            (bad.status(), bad.message()),
            (400, "payload_b64 isn't base64")
        );
        assert_eq!(
            answer_payload(None, Some(serde_json::json!("plain"))).unwrap(),
            b"plain".to_vec()
        );
        assert_eq!(
            answer_payload(None, Some(serde_json::json!({"ok": true}))).unwrap(),
            br#"{"ok":true}"#.to_vec()
        );
        assert!(answer_payload(None, None).unwrap().is_empty());
    }

    /// A command's type: its form 400, the Site Manager's own 403; its wait 1 to 300 s,
    /// 30 s when not given.
    #[test]
    fn a_commands_type_and_wait() {
        assert!(command_kind_ok("plant.recipe").is_ok());
        assert_eq!(command_kind_ok("Bad Type").unwrap_err().status(), 400);
        assert_eq!(
            command_kind_ok("idn.update.offer").unwrap_err().status(),
            403
        );
        assert_eq!(command_kind_ok("remote.screen").unwrap_err().status(), 403);
        assert_eq!(command_timeout(None), Duration::from_secs(30));
        assert_eq!(command_timeout(Some(0.0)), Duration::from_secs(1));
        assert_eq!(command_timeout(Some(1e9)), Duration::from_secs(300));
    }

    /// A topic for a machine's broker: 1 to 65535 bytes, no NUL, no wildcard; QoS 0 or 1.
    #[test]
    fn a_topic_for_a_machines_broker() {
        assert!(down_topic_ok("plant/line1/start", 1).is_ok());
        assert!(down_topic_ok("plant/line1/start", 0).is_ok());
        for bad in ["", "plant/+/start", "plant/#", "a\0b"] {
            assert_eq!(down_topic_ok(bad, 1).unwrap_err().status(), 400, "{bad:?}");
        }
        assert_eq!(
            down_topic_ok(&"a".repeat(65_536), 1).unwrap_err().status(),
            400
        );
        let e = down_topic_ok("plant/x", 2).unwrap_err();
        assert_eq!((e.status(), e.message()), (400, "qos: 0 or 1"));
    }
}
