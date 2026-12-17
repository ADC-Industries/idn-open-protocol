//! The local API's bridge from a WebSocket to a stream over the link (§L.9.3).

use crate::link::client::LinkClient;
use crate::link::streams::*;
use idn_link::stream;
use std::io;

/// The local API's `GET /streams/{service}` (idn-link.md §L.9.3): the service opened in
/// `class`, then the WebSocket's binary messages carry the bytes both ways; a text message
/// `{"class": "realtime"|"normal"|"bulk"}` sends the program's bytes after it in that class
/// (the site's side keeps its own, [`stream::splice_ws`]), answered with a text message.
pub async fn websocket(
    node: LinkClient,
    service: String,
    class: stream::Class,
    ws: axum::extract::WebSocketUpgrade,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let mut st = match node.open_stream(&service, class).await {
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
        let r = stream::splice_ws(&mut st, socket, &service).await;
        ended(&service, r);
    })
}
