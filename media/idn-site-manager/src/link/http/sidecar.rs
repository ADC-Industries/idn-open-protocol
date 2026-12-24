//! The sidecar's API (spec/extensions/idn-site-manager-sidecar.md): the event stream, item
//! refusals, snapshots, the application's revocations, health and the event journal.

use super::*;
use crate::link::server::sidecar::blocking;
use idn_common::code::{Code, code_of};
use idn_web::axum::refused as refused_as;

#[derive(Deserialize)]
pub(super) struct StreamQuery {
    /// The last journal event the application has (its `n`), for the stream it names.
    #[serde(default)]
    events_after: Option<u64>,
    /// The stream id the cursor came from: another one (a restore) reads the journal from
    /// its start.
    #[serde(default)]
    stream: Option<String>,
    /// Items in flight (sent, not yet acknowledged) at most: 64 unless set, 1 to 1000.
    #[serde(default)]
    window: Option<usize>,
}

/// How often the stream pings, under a tunnel's idle limit (Cloudflare's is about 100 s).
const PING_EVERY: Duration = Duration::from_secs(30);

/// `GET /api/stream`: the event stream (a WebSocket, the API key as bearer token).
pub(super) async fn stream(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<StreamQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if !api_key_given(&app, &h) {
        return refused(&h);
    }
    if app.sm.sidecar().is_none() {
        return refused_as(
            StatusCode::CONFLICT,
            Code::Unsupported,
            "the event stream is the sidecar's (IDN_SIDECAR): this Site Manager hands its \
             inbox to MQTT",
        );
    }
    if app.sm.stopping() {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "the Site Manager is stopping",
        );
    }
    ws.max_message_size(1 << 20)
        .on_upgrade(move |socket| async move {
            // Taken over only once the upgrade went through: a handshake that failed
            // doesn't end the stream that works.
            let Some(replaced) = app.sm.stream_take_over() else {
                // Stopping meanwhile: told so, then closed.
                let mut socket = socket;
                let _ = socket
                    .send(Message::Text(
                        serde_json::json!({ "msg": "closing",
                            "reason": "the Site Manager is stopping" })
                        .to_string()
                        .into(),
                    ))
                    .await;
                let _ = socket.send(Message::Close(None)).await;
                return;
            };
            let sm = app.sm.clone();
            if let Err(e) = stream_socket(app, socket, q, replaced).await {
                sm.log(&format!("site manager: event stream: {e}"));
            }
            sm.stream_ended();
        })
}

/// What the application sends on the stream.
#[derive(Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
enum FromApp {
    /// Items the application has committed: gone from the inbox.
    Ack { seqs: Vec<u64> },
    /// An item refused: a dead letter.
    Reject {
        seq: u64,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        reason: String,
    },
}

/// The stream over the WebSocket: the shared pump's messages
/// ([`crate::link::server::sidecar::EventPump`]) sent, the application's acknowledgements
/// and refusals taken, a ping now and then (when items acknowledged another way leave the
/// window).
async fn stream_socket(
    app: App,
    socket: WebSocket,
    q: StreamQuery,
    mut replaced: tokio::sync::oneshot::Receiver<()>,
) -> std::io::Result<()> {
    use futures::{SinkExt, StreamExt};
    let (mut tx, mut rx) = socket.split();
    let (hello, mut pump) = app
        .sm
        .event_pump(q.stream.as_deref(), q.events_after, q.window)
        .await?;
    let items = pump.handle();
    send(&mut tx, &hello).await?;
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    loop {
        let (due, more) = pump.due().await?;
        for m in &due {
            send(&mut tx, m).await?;
        }
        if more {
            continue;
        }
        tokio::select! {
            _ = &mut replaced => {
                let _ = send(&mut tx, &serde_json::json!({ "msg": "closing",
                    "reason": "another stream took over, or the Site Manager is stopping" }))
                    .await;
                let _ = tx.close().await;
                return Ok(());
            }
            () = pump.changed() => {}
            _ = ping.tick() => {
                tx.send(Message::Ping(Vec::new().into()))
                    .await
                    .map_err(std::io::Error::other)?;
                items.sweep().await?;
            }
            msg = rx.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let answer = match serde_json::from_str::<FromApp>(&t) {
                        Ok(FromApp::Ack { seqs }) => match items.ack(seqs.clone()).await {
                            Ok(()) => serde_json::json!({ "msg": "acked", "seqs": seqs }),
                            Err(e) => serde_json::json!({ "msg": "error", "seqs": seqs,
                                "error": e.to_string(), "code": code_of(&e).as_str() }),
                        },
                        Ok(FromApp::Reject { seq, code, reason }) => {
                            match items.reject(seq, code, reason, super::LINK_KEY_CALLER).await {
                                Ok(n) => serde_json::json!({ "msg": "rejected", "seq": seq,
                                    "dead_letter": n }),
                                Err(e) => serde_json::json!({ "msg": "error", "seq": seq,
                                    "error": e.to_string(), "code": code_of(&e).as_str() }),
                            }
                        }
                        Err(e) => serde_json::json!({ "msg": "error",
                            "error": format!("not understood: {e}"),
                            "code": Code::BadRequest.as_str() }),
                    };
                    send(&mut tx, &answer).await?;
                }
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Err(e)) => return Err(std::io::Error::other(e)),
                _ => {}
            },
        }
    }
}

/// One stream message (a JSON text frame).
async fn send(
    tx: &mut futures::stream::SplitSink<WebSocket, Message>,
    v: &serde_json::Value,
) -> std::io::Result<()> {
    use futures::SinkExt;
    tx.send(Message::Text(v.to_string().into()))
        .await
        .map_err(std::io::Error::other)
}

#[derive(Deserialize)]
pub(super) struct RejectBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    reason: String,
}

/// `POST /api/inbox/{seq}/reject`: the stream's reject over HTTP.
pub(super) async fn inbox_reject(
    State(app): State<App>,
    c: Caller,
    Path(seq): Path<u64>,
    Json(b): Json<RejectBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "inbox_reject")) {
        return e;
    }
    let by = c.name;
    let r = blocking(&app.sm, move |sm| {
        sm.reject_item(seq, b.code.as_deref(), &b.reason, &by)
    })
    .await;
    match r {
        Ok(n) => Json(serde_json::json!({ "ok": true, "dead_letter": n })).into_response(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct SnapshotBody {
    path: String,
    /// Voice's recordings with it (left out: yes).
    #[serde(default)]
    voice_recordings: Option<bool>,
}

/// `POST /api/snapshot {"path", "voice_recordings"?}`: a consistent copy of the state folder,
/// Voice's recordings with it unless `voice_recordings` is false.
pub(super) async fn snapshot(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<SnapshotBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "snapshot")) {
        return e;
    }
    let by = c.name;
    let path = std::path::PathBuf::from(&b.path);
    let mut with = crate::link::server::sidecar::SnapshotOptions::default();
    if let Some(on) = b.voice_recordings {
        with.voice_recordings = on;
    }
    match blocking(&app.sm, move |sm| sm.snapshot_with(&path, with)).await {
        Ok(v) => {
            app.sm.audit(
                &by,
                "",
                "site.snapshot",
                serde_json::json!({ "path": v["path"] }),
            );
            Json(v).into_response()
        }
        // (Only a path not allowed is PermissionDenied: a write the system refused is an
        // error of its own, a 500 with what it said.)
        Err(e) => match e.kind() {
            std::io::ErrorKind::AlreadyExists => refused_as(StatusCode::CONFLICT, code_of(&e), e),
            _ => fail(e),
        },
    }
}

#[derive(Deserialize)]
pub(super) struct RevocationsBody {
    fingerprints: Vec<String>,
}

/// `POST /api/revocations/apply {"fingerprints": […]}`: idempotent, add-only.
pub(super) async fn revocations_apply(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<RevocationsBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "revocations_apply")) {
        return e;
    }
    if b.fingerprints.len() > 100_000 {
        return refused_as(
            StatusCode::BAD_REQUEST,
            Code::TooLarge,
            "100 000 fingerprints at most in one call",
        );
    }
    let by = c.name;
    match blocking(&app.sm, move |sm| {
        sm.apply_revocations(&b.fingerprints, &by)
    })
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}

/// `GET /api/revocations`: every fingerprint revoked here.
pub(super) async fn revocations(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "revocations")) {
        return e;
    }
    match blocking(&app.sm, |sm| sm.revocations()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}

/// `GET /api/health`: for the application's own health check.
pub(super) async fn health(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "health")) {
        return e;
    }
    match blocking(&app.sm, |sm| Ok(sm.health())).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct EventsQuery {
    #[serde(default)]
    after: u64,
    limit: Option<usize>,
}

/// The parameters `GET /api/events` takes.
const EVENTS_PARAMS: &[&str] = &["after", "limit"];

/// The first parameter of the query string `raw` that isn't one of `known`: a name it
/// doesn't take (`since` for `after`) was ignored, and the whole log came back (lab
/// 2026-12-12).
fn unknown_param<'a>(raw: &'a str, known: &[&str]) -> Option<&'a str> {
    raw.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').map_or(p, |(k, _)| k))
        .find(|k| !known.contains(k))
}

/// `GET /api/events?after=N`: the journal over plain HTTP (the stream sends the same).
/// `after` beyond the journal's newest (its numbers went back with a restore): from the
/// start, `events_reset` true. Another parameter is refused, named.
pub(super) async fn events(
    State(app): State<App>,
    h: HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
    Query(q): Query<EventsQuery>,
) -> Response {
    let role = match require(&app, &h, link_needs("GET", "events")) {
        Ok(c) => c.role,
        Err(e) => return e,
    };
    if let Some(k) = unknown_param(raw.as_deref().unwrap_or(""), EVENTS_PARAMS) {
        return err(
            StatusCode::BAD_REQUEST,
            format!(
                "{k}: not a parameter here; the events after event N are asked with \
                 after=N (and at most limit=L of them)"
            ),
        );
    }
    let n = q.limit.unwrap_or(100).clamp(1, 1000);
    let r = blocking(&app.sm, move |sm| {
        let reset = q.after > sm.journal_last()?;
        let after = if reset { 0 } else { q.after };
        let mut events = sm.journal_after(after, n)?;
        // A viewer: the requests' payloads left out (an operator's to read, §SM.3.2).
        if role < Role::Operator {
            events.iter_mut().for_each(hidden_for_viewer);
        }
        Ok(
            serde_json::json!({ "stream": sm.stream_id()?, "events_reset": reset,
            "events": events }),
        )
    })
    .await;
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/api/events` names a parameter it doesn't take (`since` was
    /// ignored and the whole log came back); its own two pass.
    #[test]
    fn an_unknown_events_parameter_is_named() {
        assert_eq!(unknown_param("", EVENTS_PARAMS), None);
        assert_eq!(unknown_param("after=12&limit=50", EVENTS_PARAMS), None);
        assert_eq!(unknown_param("after=12&", EVENTS_PARAMS), None);
        assert_eq!(unknown_param("since=12", EVENTS_PARAMS), Some("since"));
        assert_eq!(
            unknown_param("after=1&since=12", EVENTS_PARAMS),
            Some("since")
        );
        assert_eq!(unknown_param("verbose", EVENTS_PARAMS), Some("verbose"));
    }
}
