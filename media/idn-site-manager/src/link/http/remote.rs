//! Remote support (idn-site-manager.md §SM.10): users, the audit log, screens and chat.

use super::*;
use idn_common::code::{Refusal, code_of};
use idn_common::sync::LockOk as _;

/// How long a screen session's ticket opens its WebSocket.
const TICKET_LIFE: Duration = Duration::from_secs(60);

/// The largest message a screen session's WebSocket takes: a batch of input events, one
/// clipboard of [`MAX_REMOTE_TEXT`](idn_open_protocol::trust::MAX_REMOTE_TEXT) at most
/// among them.
const SCREEN_WS_MAX: usize = idn_open_protocol::trust::MAX_REMOTE_PAYLOAD;

/// A screen session's one-time tickets (idn-site-manager.md §SM.10.3):
/// `POST /api/machines/{fp}/screen` makes one for its session; the session's WebSocket
/// (`/api/screen/{session}/ws?ticket=…`) takes it, once, within [`TICKET_LIFE`]. A
/// browser's WebSocket can't send the API key, and the application may hand the address
/// to a browser of its own, so the ticket stands in for the key.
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

/// `GET /api/users` (admins): [`crate::site_api::users`].
pub(super) async fn users(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "users")) {
        return e;
    }
    match crate::site_api::users(app.sm.site_users()) {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UserSetBody {
    name: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    role: String,
}

/// `POST /api/users {name, password?, role?}` (admins): [`crate::site_api::user_set`],
/// audited as the LAN API's `user` command is, a failure too.
pub(super) async fn user_set(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<UserSetBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "user")) {
        return e;
    }
    let r = crate::site_api::role_of(Some(&b.role))
        .and_then(|role| crate::site_api::user_set(&app.sm, &b.name, Some(&b.password), role));
    app.sm.audit_result(
        &c.name,
        "",
        "user",
        serde_json::json!({ "action": "set", "name": b.name, "role": b.role,
            "password_changed": !b.password.is_empty() }),
        r.as_ref().err().map(ToString::to_string).as_deref(),
    );
    match r {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

/// `DELETE /api/users/{name}` (admins): [`crate::site_api::user_remove`], audited.
pub(super) async fn user_remove(
    State(app): State<App>,
    h: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let c = match require(&app, &h, link_needs("DELETE", "user")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let r = crate::site_api::user_remove(&app.sm, &name);
    app.sm.audit_result(
        &c.name,
        "",
        "user",
        serde_json::json!({ "action": "remove", "name": name }),
        r.as_ref().err().map(ToString::to_string).as_deref(),
    );
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct AuditQuery {
    #[serde(default)]
    after: u64,
    n: Option<usize>,
}

/// `GET /api/audit?after=&n=` (any role): [`crate::site_api::audit`].
pub(super) async fn audit(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<AuditQuery>,
) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "audit")) {
        return e;
    }
    let sm = app.sm.clone();
    // (The store read off the runtime's workers.)
    let read =
        tokio::task::spawn_blocking(move || crate::site_api::audit(sm.site_users(), q.after, q.n));
    match read.await {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(std::io::Error::other(e.to_string())),
    }
}

/// `GET /api/machines/{fp}/monitors` (viewers): `{"monitors": [{index, id, name, width,
/// height, primary}]}` ([`crate::site_api::support::monitors`]).
pub(super) async fn machine_monitors(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "monitors")) {
        return e;
    }
    match crate::site_api::support::monitors(&app.sm, &fp).await {
        Ok(m) => Json(serde_json::json!({ "monitors": m })).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/screens` (viewers): [`crate::site_api::support::screens`].
pub(super) async fn screens(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "screens")) {
        return e;
    }
    Json(crate::site_api::support::screens(&app.sm)).into_response()
}

/// `POST /api/machines/{fp}/screen {control?, notify?, …}` (viewers; to control:
/// operators): [`crate::site_api::support::screen_start`], answered with the session's
/// WebSocket address and its one-time ticket; refused at the machine:
/// [`refused_at_machine`].
pub(super) async fn screen_start(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    // Controlling needs operator; watching needs viewer.
    let wants_control = crate::site_api::support::screen_control(&body);
    let need = if wants_control {
        Role::Operator
    } else {
        Role::Viewer
    };
    if let Err(e) = c.need(&app, need) {
        return e;
    }
    let user = c.name;
    match crate::site_api::support::screen_start(&app.sm, &fp, body, &user).await {
        Ok(s) => {
            let session = s.session;
            // The session's WebSocket with a one-time ticket.
            let ticket = app.tickets.issue(&session, wants_control);
            let ws = screen_ws_path(&session, &ticket);
            Json(serde_json::json!({
                "session": session, "width": s.width, "height": s.height, "ticket": ticket,
                "ws": ws,
            }))
            .into_response()
        }
        // Refused at the machine: 403 with its reason (it was a 500). (The operation's
        // only Forbidden.)
        Err(e @ crate::site_api::ApiError::Forbidden(_)) => refused_at_machine(&e.into()),
        Err(e) => api_err(&e),
    }
}

/// The path of `session`'s WebSocket with its one-time `ticket` (`ws` in the start's
/// answer). Both are hex, nothing to escape.
fn screen_ws_path(session: &str, ticket: &str) -> String {
    format!("/api/screen/{session}/ws?ticket={ticket}")
}

/// A session the machine refused (the person there said no, nobody was there to ask,
/// its remote support is off): 403, `{"ok": false, "refused": true, "error", "reason",
/// "code"}`.
fn refused_at_machine(e: &Refusal) -> Response {
    let (why, code) = (&e.text, e.code);
    (
        StatusCode::FORBIDDEN,
        Json(
            serde_json::json!({ "ok": false, "refused": true, "error": why, "reason": why,
            "code": code }),
        ),
    )
        .into_response()
}

/// `POST /api/screen/{session}/stop` (viewers; another's session: operators):
/// [`crate::site_api::support::screen_stop`].
pub(super) async fn screen_stop(
    State(app): State<App>,
    h: HeaderMap,
    Path(session): Path<String>,
) -> Response {
    let (role, user) = match require(&app, &h, link_needs("POST", "screen_stop")) {
        Ok(c) => (c.role, c.name),
        Err(e) => return e,
    };
    match crate::site_api::support::screen_stop(&app.sm, &session, &user, role >= Role::Operator)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct ChatBody {
    text: String,
}

/// `POST /api/machines/{fp}/chat {text}` (operators):
/// [`crate::site_api::support::chat_send`].
pub(super) async fn chat_send(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    Json(b): Json<ChatBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "chat")) {
        return e;
    }
    match crate::site_api::support::chat_send(&app.sm, &fp, &c.name, &b.text).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct TicketQuery {
    #[serde(default)]
    ticket: String,
}

/// A viewer watching a screen session, with the one-time ticket `screen_start` gave
/// ([`ScreenTickets`]). The pictures go down as binary; input comes up as JSON (when the
/// session and the ticket allow control). The messages are idn-site-manager.md §SM.10.8.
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
    // (The latest keyframe kept isn't sent: a viewer starts at the next one.)
    let Some((rx, _, control, _fp)) = app.sm.screen_watch(&session) else {
        return err(StatusCode::NOT_FOUND, "no such session");
    };
    let may_control = control && ticket_control;
    // A viewer sends input events, a clipboard at most among them (§SM.10.4): nothing
    // bigger is taken.
    ws.max_message_size(SCREEN_WS_MAX)
        .max_frame_size(SCREEN_WS_MAX)
        .on_upgrade(move |socket| screen_socket(app, session, socket, rx, may_control))
}

/// Which of a session's pictures go to a viewer: each leans on the ones before it back to
/// a keyframe, so none until a keyframe when the viewer joins and again after it fell
/// behind and lost some; then all of them. A record's first byte is its keyframe flag.
struct FromKeyframe {
    waiting: bool,
}

impl FromKeyframe {
    /// A viewer joining waits for the next keyframe on the live stream: given the latest
    /// one kept, it missed the pictures between that and its joining and smeared for up
    /// to 2 s.
    fn joining() -> Self {
        FromKeyframe { waiting: true }
    }

    /// Pictures were lost: none until the next keyframe.
    fn lost(&mut self) {
        self.waiting = true;
    }

    /// Whether `rec` goes to the viewer.
    fn pass(&mut self, rec: &[u8]) -> bool {
        if self.waiting && rec.first() == Some(&0) {
            return false;
        }
        self.waiting = false;
        true
    }
}

pub(super) async fn screen_socket(
    app: App,
    session: String,
    socket: WebSocket,
    mut rx: tokio::sync::broadcast::Receiver<std::sync::Arc<Vec<u8>>>,
    may_control: bool,
) {
    use futures::{SinkExt, StreamExt};
    let sm = app.sm.clone();
    // Count this viewer so the session ends when the last one leaves (idn-site-manager.md §SM.10.3).
    sm.viewer_joined(&session);
    let (mut tx, mut inbound) = socket.split();
    let send = &mut tx;
    let mut gate = FromKeyframe::joining();
    loop {
        tokio::select! {
            frame = rx.recv() => match frame {
                Ok(rec) => {
                    if !gate.pass(&rec) {
                        continue;
                    }
                    if send.send(picture(rec)).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => gate.lost(),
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
                    // `{"events": […]}`; a bare list is taken too.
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
                            Some(serde_json::json!({ "error": e.to_string(),
                                "code": code_of(&e) }))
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

/// A picture record every viewer shares, as a message: its bytes handed over as they are
/// (each viewer copied each picture).
fn picture(rec: std::sync::Arc<Vec<u8>>) -> Message {
    struct Shared(std::sync::Arc<Vec<u8>>);
    impl AsRef<[u8]> for Shared {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }
    Message::Binary(axum::body::Bytes::from_owner(Shared(rec)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture goes to each viewer's socket as the bytes all share, not a copy each (bug
    /// run 2026-12).
    #[test]
    fn a_picture_is_handed_over_without_a_copy() {
        let rec = std::sync::Arc::new(vec![1u8, 0, 0, 0, 0, 0, 0, 0, 0, 7]);
        let Message::Binary(b) = picture(rec.clone()) else {
            panic!("a binary message");
        };
        assert_eq!(&b[..], &rec[..]);
        assert_eq!(b.as_ptr(), rec.as_ptr());
    }

    /// A viewer that joins is sent nothing until the next keyframe on the live stream,
    /// then every picture; after it lost some, again from the next keyframe (
    /// a joining viewer smeared until the keyframe after).
    #[test]
    fn a_joining_viewer_starts_at_the_next_keyframe() {
        let delta = [0u8, 0, 0, 0, 0, 0, 0, 0, 0, 7];
        let key = [1u8, 0, 0, 0, 0, 0, 0, 0, 0, 7];
        let mut gate = FromKeyframe::joining();
        assert!(!gate.pass(&delta), "a delta before any keyframe");
        assert!(!gate.pass(&delta));
        assert!(gate.pass(&key), "the next keyframe");
        assert!(gate.pass(&delta), "the deltas after it");
        gate.lost();
        assert!(!gate.pass(&delta), "a delta after pictures were lost");
        assert!(gate.pass(&key));
        assert!(gate.pass(&delta));
    }

    /// The start's answer names the session's WebSocket with its ticket, the address a
    /// viewer opens.
    #[test]
    fn the_start_names_the_sessions_websocket() {
        assert_eq!(
            screen_ws_path("ab12", "cd34"),
            "/api/screen/ab12/ws?ticket=cd34"
        );
        let tickets = ScreenTickets::default();
        let t = tickets.issue("ab12", true);
        let ws = screen_ws_path("ab12", &t);
        let given = ws.split_once("?ticket=").map(|(_, t)| t).unwrap();
        assert_eq!(tickets.take(given, "ab12"), Some(true));
        assert_eq!(tickets.take(given, "ab12"), None, "once only");
    }
}
