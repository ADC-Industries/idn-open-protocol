//! A machine's service over the link for the application (idn-link.md §L.9.3): `GET
//! /api/machines/{fp}/streams/{service}` as a WebSocket, binary messages carrying the
//! bytes both ways; `?class=realtime|normal|bulk` its place on the link (normal by
//! default).

use super::*;

/// Opens the machine's service first (an answer with the reason when it can't be), then
/// upgrades; an Operator's (it reaches into the machine, as a command does).
pub(super) async fn machine_stream(
    State(app): State<App>,
    h: HeaderMap,
    Path((fp, service)): Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let class = match q.get("class") {
        None => idn_link::stream::Class::Normal,
        Some(c) => match idn_link::stream::class_in(&serde_json::json!({ "class": c })) {
            Some(c) => c,
            None => return err(StatusCode::BAD_REQUEST, "class: realtime, normal or bulk"),
        },
    };
    let user = who(&app, &h);
    let mut st = match app.sm.open_stream_by(&fp, &service, &user, class).await {
        Ok(s) => s,
        Err(e) => {
            let code = match e.kind() {
                std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
                std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
                std::io::ErrorKind::NotConnected => StatusCode::SERVICE_UNAVAILABLE,
                std::io::ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
                std::io::ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
                _ => StatusCode::BAD_GATEWAY,
            };
            return err(code, e);
        }
    };
    ws.on_upgrade(move |socket| async move {
        let mut io = idn_link::transport::axum_bytes(socket);
        let _ = idn_link::stream::splice(&mut st, &mut io).await;
    })
}
