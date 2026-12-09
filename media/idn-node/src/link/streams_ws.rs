//! The local API's bridge from a WebSocket to a stream over the link (§L.9.3).

use crate::link::client::LinkClient;
use crate::link::streams::*;
use idn_link::stream;
use std::io;

/// The local API's `GET /streams/{service}` (idn-link.md §L.9.3): the service opened, then
/// the WebSocket's binary messages carry the bytes both ways.
pub async fn websocket(
    node: LinkClient,
    service: String,
    ws: axum::extract::WebSocketUpgrade,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let mut st = match node.open_stream(&service, stream::Class::Normal).await {
        Ok(s) => s,
        Err(e) => {
            let code = match e.kind() {
                io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
                io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
                io::ErrorKind::NotConnected => StatusCode::SERVICE_UNAVAILABLE,
                io::ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
                io::ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
                _ => StatusCode::BAD_GATEWAY,
            };
            return crate::link::local_api::err(code, e);
        }
    };
    ws.on_upgrade(move |socket| async move {
        let mut io = idn_link::transport::axum_bytes(socket);
        let r = stream::splice(&mut st, &mut io).await;
        ended(&service, r);
    })
}
