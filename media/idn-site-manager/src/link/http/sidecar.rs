//! The sidecar's API (spec/extensions/idn-site-manager-sidecar.md): the event stream, item
//! refusals, snapshots, the application's revocations, health and the event journal.

use super::*;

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
        return err(
            StatusCode::CONFLICT,
            "the event stream is the sidecar's (IDN_SIDECAR): this Site Manager hands its \
             inbox to MQTT",
        );
    }
    if app.sm.stopping() {
        return err(StatusCode::SERVICE_UNAVAILABLE, "the Site Manager is stopping");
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
                idn_open_protocol::log::log(&format!("site manager: event stream: {e}"));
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

async fn stream_socket(
    app: App,
    socket: WebSocket,
    q: StreamQuery,
    mut replaced: tokio::sync::oneshot::Receiver<()>,
) -> std::io::Result<()> {
    use futures::{SinkExt, StreamExt};
    let sm = app.sm.clone();
    let (mut tx, mut rx) = socket.split();
    let mut stored = sm.events();
    let mut journal = sm.journal_watch();
    let window = q.window.unwrap_or(64).clamp(1, 1000);
    let (id, last) = blocking(&sm, |sm| Ok((sm.stream_id()?, sm.journal_last()?))).await?;
    // The application's cursor, if it belongs to this stream and isn't ahead of the
    // journal (a volume put back without a new stream id: the numbers went back, and the
    // events given them anew would be skipped). Otherwise from the start, and the hello
    // says so (`events_reset`); repeats are told apart by `id`.
    let mut events_after = match (q.stream.as_deref(), q.events_after) {
        (Some(s), Some(n)) if s == id && n <= last => n,
        _ => 0,
    };
    let events_reset = q.events_after.is_some_and(|n| n != events_after);
    if events_reset {
        idn_open_protocol::log::log(&format!(
            "site manager: event stream: the application's cursor ({} of stream {}) isn't \
             this journal's (stream {id}, newest {last}): sent from the start",
            q.events_after.unwrap_or(0),
            q.stream.as_deref().unwrap_or("none"),
        ));
    }
    let hello = serde_json::json!({
        "msg": "hello",
        "stream": id,
        "events_after": events_after,
        "events_reset": events_reset,
        "window": window,
        "version": env!("CARGO_PKG_VERSION"),
        // The machine versions it works with (§SC.3.5).
        "compat": sm.compat_range(),
        "revocations_applied": sm.revocations_applied(),
    });
    send(&mut tx, &hello).await?;
    // Items sent and not yet acknowledged; every one still waiting is sent again after a
    // reconnect, in order, so the cursor for items is the inbox itself.
    let mut in_flight = std::collections::BTreeSet::<u64>::new();
    let mut cursor = 0u64;
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    loop {
        // What is due: the journal's new events, then items up to the window.
        let evs = blocking(&sm, move |sm| sm.journal_after(events_after, 256)).await?;
        let more_events = evs.len() == 256;
        for e in evs {
            events_after = e.get("n").and_then(|n| n.as_u64()).unwrap_or(events_after);
            send(&mut tx, &e).await?;
        }
        let room = window.saturating_sub(in_flight.len());
        let mut more_items = false;
        if room > 0 {
            let after = cursor;
            let batch = blocking(&sm, move |sm| {
                let items = sm.inbox(after, room)?;
                Ok(items
                    .into_iter()
                    .map(|(seq, fp, at, it)| (seq, sm.stream_item(seq, &fp, at, &it)))
                    .collect::<Vec<_>>())
            })
            .await?;
            more_items = batch.len() == room;
            for (seq, item) in batch {
                cursor = seq;
                in_flight.insert(seq);
                send(&mut tx, &item).await?;
            }
        }
        if more_events || (more_items && in_flight.len() < window) {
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
            _ = stored.recv() => {}
            _ = journal.changed() => {}
            _ = ping.tick() => {
                tx.send(Message::Ping(Vec::new().into()))
                    .await
                    .map_err(std::io::Error::other)?;
                // Items acknowledged another way (`POST /api/inbox/{seq}/done`) leave the
                // window.
                let seqs: Vec<u64> = in_flight.iter().copied().collect();
                for s in blocking(&sm, move |sm| sm.inbox_gone(&seqs)).await? {
                    in_flight.remove(&s);
                }
            }
            msg = rx.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let answer = match serde_json::from_str::<FromApp>(&t) {
                        Ok(FromApp::Ack { seqs }) => {
                            let s2 = seqs.clone();
                            match blocking(&sm, move |sm| sm.stream_ack(&s2)).await {
                                Ok(()) => {
                                    for s in &seqs {
                                        in_flight.remove(s);
                                    }
                                    serde_json::json!({ "msg": "acked", "seqs": seqs })
                                }
                                Err(e) => serde_json::json!({ "msg": "error", "seqs": seqs,
                                    "error": e.to_string() }),
                            }
                        }
                        Ok(FromApp::Reject { seq, code, reason }) => {
                            let r = blocking(&sm, move |sm| {
                                sm.reject_item(seq, code.as_deref(), &reason, "api")
                            })
                            .await;
                            match r {
                                Ok(n) => {
                                    in_flight.remove(&seq);
                                    serde_json::json!({ "msg": "rejected", "seq": seq,
                                        "dead_letter": n })
                                }
                                Err(e) => serde_json::json!({ "msg": "error", "seq": seq,
                                    "error": e.to_string() }),
                            }
                        }
                        Err(e) => serde_json::json!({ "msg": "error",
                            "error": format!("not understood: {e}") }),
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

/// Runs a database step off the runtime's threads.
async fn blocking<T: Send + 'static>(
    sm: &crate::link::server::SiteManager,
    f: impl FnOnce(&crate::link::server::SiteManager) -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    let sm = sm.clone();
    tokio::task::spawn_blocking(move || f(&sm))
        .await
        .map_err(std::io::Error::other)?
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
    h: HeaderMap,
    Path(seq): Path<u64>,
    Json(b): Json<RejectBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let by = who(&app, &h);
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
}

/// `POST /api/snapshot {"path"}`: a consistent copy of the state folder.
pub(super) async fn snapshot(
    State(app): State<App>,
    h: HeaderMap,
    Json(b): Json<SnapshotBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let by = who(&app, &h);
    let path = std::path::PathBuf::from(&b.path);
    match blocking(&app.sm, move |sm| sm.snapshot(&path)).await {
        Ok(v) => {
            app.sm.audit(&by, "", "site.snapshot", serde_json::json!({ "path": v["path"] }));
            Json(v).into_response()
        }
        // (Only a path not allowed is PermissionDenied: a write the system refused is an
        // error of its own, a 500 with what it said.)
        Err(e) => match e.kind() {
            std::io::ErrorKind::InvalidInput => err(StatusCode::BAD_REQUEST, e),
            std::io::ErrorKind::PermissionDenied => err(StatusCode::FORBIDDEN, e),
            std::io::ErrorKind::AlreadyExists => err(StatusCode::CONFLICT, e),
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
    h: HeaderMap,
    Json(b): Json<RevocationsBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    if b.fingerprints.len() > 100_000 {
        return err(StatusCode::BAD_REQUEST, "100 000 fingerprints at most in one call");
    }
    let by = who(&app, &h);
    match blocking(&app.sm, move |sm| sm.apply_revocations(&b.fingerprints, &by)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => err(StatusCode::BAD_REQUEST, e),
        Err(e) => fail(e),
    }
}

/// `GET /api/revocations`: every fingerprint revoked here.
pub(super) async fn revocations(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Viewer) {
        return e;
    }
    match blocking(&app.sm, |sm| sm.revocations()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}

/// `GET /api/health`: for the application's own health check.
pub(super) async fn health(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Viewer) {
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

/// `GET /api/events?after=N`: the journal over plain HTTP (the stream sends the same).
/// `after` beyond the journal's newest (its numbers went back with a restore): from the
/// start, `events_reset` true.
pub(super) async fn events(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Response {
    let role = match require(&app, &h, Role::Viewer) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let n = q.limit.unwrap_or(100).clamp(1, 1000);
    let r = blocking(&app.sm, move |sm| {
        let reset = q.after > sm.journal_last()?;
        let after = if reset { 0 } else { q.after };
        let mut events = sm.journal_after(after, n)?;
        // A viewer: the requests' payloads left out (an operator's to read, §SM.3.2).
        if role < Role::Operator {
            events.iter_mut().for_each(without_payload);
        }
        Ok(serde_json::json!({ "stream": sm.stream_id()?, "events_reset": reset,
            "events": events }))
    })
    .await;
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}
