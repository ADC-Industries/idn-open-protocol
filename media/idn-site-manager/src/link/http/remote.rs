//! Remote support (idn-site-manager.md §SM.10): users, the audit log, screens and chat.

use super::*;
use idn_common::sync::LockOk as _;

/// How long a screen viewer's ticket opens the viewer's WebSocket.
const TICKET_LIFE: Duration = Duration::from_secs(60);

/// The largest message a screen viewer's WebSocket takes: a batch of input events, one
/// clipboard of [`MAX_REMOTE_TEXT`](idn_open_protocol::trust::MAX_REMOTE_TEXT) at most
/// among them.
const SCREEN_WS_MAX: usize = idn_open_protocol::trust::MAX_REMOTE_PAYLOAD;

/// The screen viewer's one-time tickets (idn-site-manager.md §SM.10.3): `POST /api/machines/{fp}/screen` makes
/// one for its session; the viewer's WebSocket (`/api/screen/{session}/ws?ticket=…`)
/// takes it, once, within [`TICKET_LIFE`]. A browser's WebSocket can't send the API key,
/// and the viewer is a page for the application to embed, so the ticket stands in for it.
#[derive(Default)]
pub(super) struct ScreenTickets(std::sync::Mutex<std::collections::HashMap<String, Ticket>>);

/// A ticket's screen session, whether its viewer may control, and when it was made.
struct Ticket {
    session: String,
    control: bool,
    at: std::time::Instant,
}

impl ScreenTickets {
    /// A new ticket for `session` (`control`: its viewer may send input).
    fn issue(&self, session: &str, control: bool) -> String {
        let t = idn_open_protocol::random::token_hex(16);
        let mut m = self.0.lock_ok();
        m.retain(|_, k| k.at.elapsed() < TICKET_LIFE);
        m.insert(
            t.clone(),
            Ticket {
                session: session.to_owned(),
                control,
                at: std::time::Instant::now(),
            },
        );
        t
    }

    /// Takes `ticket` for `session`, once: whether its viewer may control; `None` when
    /// there is no such ticket, it was used, it is older than [`TICKET_LIFE`], or it is
    /// another session's.
    fn take(&self, ticket: &str, session: &str) -> Option<bool> {
        let mut m = self.0.lock_ok();
        m.retain(|_, k| k.at.elapsed() < TICKET_LIFE);
        let k = m.remove(ticket)?;
        (k.session == session).then_some(k.control)
    }
}

pub(super) async fn users(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    match app.sm.users() {
        Ok(v) => Json(
            v.into_iter()
                .map(|(name, role)| serde_json::json!({ "name": name, "role": role.as_str() }))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct UserSetBody {
    username: String,
    password: String,
    #[serde(default)]
    role: String,
}

pub(super) async fn user_set(
    State(app): State<App>,
    h: HeaderMap,
    Json(b): Json<UserSetBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    // No role: the user's own kept (a password reset doesn't demote), a new user a viewer.
    let role = match b.role.trim() {
        "" => None,
        r => match Role::parse(r) {
            Some(r) => Some(r),
            None => return err(StatusCode::BAD_REQUEST, "role is viewer, operator or admin"),
        },
    };
    // Audited as the LAN API's `user` command is, a failure too.
    let r = app.sm.set_user(&b.username, &b.password, role);
    app.sm.audit_result(
        &who(&app, &h),
        "",
        "user",
        serde_json::json!({ "action": "set", "name": b.username, "role": b.role,
            "password_changed": !b.password.is_empty() }),
        r.as_ref().err().map(ToString::to_string).as_deref(),
    );
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(e) => fail(e),
    }
}

pub(super) async fn user_remove(
    State(app): State<App>,
    h: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let r = app.sm.remove_user(&name);
    let error = match &r {
        Ok(true) => None,
        Ok(false) => Some("no such user".to_owned()),
        Err(e) => Some(e.to_string()),
    };
    app.sm.audit_result(
        &who(&app, &h),
        "",
        "user",
        serde_json::json!({ "action": "remove", "name": name }),
        error.as_deref(),
    );
    match r {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "no such user"),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct AuditQuery {
    #[serde(default)]
    after: u64,
    n: Option<usize>,
}

pub(super) async fn audit(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<AuditQuery>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Viewer) {
        return e;
    }
    match app.sm.audit_log(q.after, q.n.unwrap_or(200).min(1000)) {
        Ok(v) => Json(
            v.into_iter()
                .map(|(seq, mut rec)| {
                    if let Some(o) = rec.as_object_mut() {
                        o.insert("seq".into(), seq.into());
                    }
                    rec
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => fail(e),
    }
}

pub(super) async fn screens(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Viewer) {
        return e;
    }
    Json(app.sm.screens()).into_response()
}

pub(super) async fn screen_start(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
    Json(mut body): Json<serde_json::Value>,
) -> Response {
    // Controlling needs operator; watching needs viewer.
    let wants_control = body
        .get("control")
        .and_then(|c| c.as_bool())
        .unwrap_or(false);
    let need = if wants_control {
        Role::Operator
    } else {
        Role::Viewer
    };
    if let Err(e) = require(&app, &h, need) {
        return e;
    }
    if !body.is_object() {
        body = serde_json::json!({});
    }
    let user = who(&app, &h);
    match app.sm.start_screen(&fp, body, &user).await {
        Ok((session, w, hgt)) => {
            // The viewer's page with a one-time ticket for its WebSocket.
            let ticket = app.tickets.issue(&session, wants_control);
            let url = format!(
                "/screen?session={session}&ticket={ticket}{}",
                if wants_control { "&control=1" } else { "" }
            );
            Json(serde_json::json!({
                "session": session, "width": w, "height": hgt, "ticket": ticket, "url": url,
            }))
            .into_response()
        }
        // Refused at the machine: 403 with its reason (it was a 500).
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => refused_at_machine(&e),
        Err(e) => fail(e),
    }
}

/// A session the machine refused (the person there said no, nobody was there to ask,
/// its remote support is off): 403, `{"ok": false, "refused": true, "error", "reason"}`.
fn refused_at_machine(e: &std::io::Error) -> Response {
    let why = e.to_string();
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "ok": false, "refused": true, "error": why, "reason": why })),
    )
        .into_response()
}

pub(super) async fn screen_stop(
    State(app): State<App>,
    h: HeaderMap,
    Path(session): Path<String>,
) -> Response {
    let role = match require(&app, &h, Role::Viewer) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let user = who(&app, &h);
    if !app.sm.has_screen(&session) {
        return err(StatusCode::NOT_FOUND, "no such screen session");
    }
    match app
        .sm
        .stop_screen_as(&session, &user, role >= Role::Operator)
        .await
    {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            err(StatusCode::FORBIDDEN, e.to_string())
        }
        _ => StatusCode::NO_CONTENT.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct ChatBody {
    text: String,
}

pub(super) async fn chat_send(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
    Json(b): Json<ChatBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    // (Refused before it goes anywhere: a trust message over its cap would close the
    // machine's connection, §SM.10.7.)
    if let Err(m) = idn_open_protocol::trust::check_remote_text("the chat message", &b.text) {
        return err(StatusCode::PAYLOAD_TOO_LARGE, m);
    }
    let from = who(&app, &h);
    match app.sm.send_chat(&fp, &from, &b.text).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::PAYLOAD_TOO_LARGE, e.to_string())
        }
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct TicketQuery {
    #[serde(default)]
    ticket: String,
}

/// A browser watching a screen session, with the one-time ticket `screen_start` gave
/// ([`ScreenTickets`]). The pictures go down as binary; input comes up as JSON (when the
/// session and the ticket allow control).
pub(super) async fn screen_ws(
    State(app): State<App>,
    Path(session): Path<String>,
    Query(q): Query<TicketQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(ticket_control) = app.tickets.take(&q.ticket, &session) else {
        return err(
            StatusCode::UNAUTHORIZED,
            "no such ticket, or used, or older than a minute",
        );
    };
    let Some((rx, keyframe, control, _fp)) = app.sm.screen_watch(&session) else {
        return err(StatusCode::NOT_FOUND, "no such session");
    };
    let may_control = control && ticket_control;
    // A viewer sends input events, a clipboard at most among them (§SM.10.4): nothing
    // bigger is taken.
    ws.max_message_size(SCREEN_WS_MAX)
        .max_frame_size(SCREEN_WS_MAX)
        .on_upgrade(move |socket| screen_socket(app, session, socket, rx, keyframe, may_control))
}

pub(super) async fn screen_socket(
    app: App,
    session: String,
    socket: WebSocket,
    mut rx: tokio::sync::broadcast::Receiver<std::sync::Arc<Vec<u8>>>,
    keyframe: Option<std::sync::Arc<Vec<u8>>>,
    may_control: bool,
) {
    use futures::{SinkExt, StreamExt};
    let sm = app.sm.clone();
    // Count this viewer so the session ends when the last one leaves (idn-site-manager.md §SM.10.3).
    sm.viewer_joined(&session);
    let (mut tx, mut inbound) = socket.split();
    // The latest keyframe first, so decoding can start before the next one.
    if let Some(k) = keyframe
        && tx.send(Message::Binary(k.to_vec().into())).await.is_err()
    {
        sm.viewer_left(&session).await;
        return;
    }
    let send = &mut tx;
    loop {
        tokio::select! {
            frame = rx.recv() => match frame {
                Ok(rec) => {
                    if send.send(Message::Binary(rec.to_vec().into())).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            },
            msg = inbound.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    if !may_control {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else {
                        continue;
                    };
                    // The viewer's page sends `{events:[…]}`; a bare list is taken too.
                    let events = match v.get("events") {
                        Some(e) => e.clone(),
                        None => v,
                    };
                    // A clipboard answered, or why input was refused (a clipboard over
                    // the cap): told to the viewer.
                    let reply = match sm.send_input(&session, events).await {
                        Ok(ans) if ans.get("clipboard").is_some() => Some(ans),
                        Ok(_) => None,
                        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                            Some(serde_json::json!({ "error": e.to_string() }))
                        }
                        Err(_) => None,
                    };
                    if let Some(r) = reply
                        && send.send(Message::Text(r.to_string().into())).await.is_err()
                    {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(_)) => break,
                _ => {}
            },
        }
    }
    sm.viewer_left(&session).await;
}

pub(super) async fn screen_page() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        SCREEN,
    )
        .into_response()
}

pub(super) const SCREEN: &str = include_str!("../ui/screen.html");
