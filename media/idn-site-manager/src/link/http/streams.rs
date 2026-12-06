//! A machine's service over the link for the application (idn-link.md §L.9.3): `GET
//! /api/machines/{fp}/streams/{service}` as a WebSocket, binary messages carrying the
//! bytes both ways.

use super::*;

/// Opens the machine's service first (an answer with the reason when it can't be), then
/// upgrades; an Operator's (it reaches into the machine, as a command does).
pub(super) async fn machine_stream(
    State(app): State<App>,
    h: HeaderMap,
    Path((fp, service)): Path<(String, String)>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let user = who(&app, &h);
    let mut st = match app.sm.open_stream_by(&fp, &service, &user).await {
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
