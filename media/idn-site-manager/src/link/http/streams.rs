//! A machine's service over the link for the application (idn-link.md §L.9.3): `GET
//! /api/machines/{fp}/streams/{service}` as a WebSocket, binary messages carrying the
//! bytes both ways; `?class=realtime|normal|bulk` its place on the link (normal by
//! default). A text message `{"class": ...}` changes the class of the application's bytes
//! after it (the machine's side keeps its own).

use super::*;
use idn_common::code::Code;

/// Opens the machine's service first (an answer with the reason when it can't be), then
/// upgrades; an Operator's (it reaches into the machine, as a command does).
pub(super) async fn machine_stream(
    State(app): State<App>,
    h: HeaderMap,
    Path((fp, service)): Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let need = link_needs("GET", "streams");
    let c = match require(&app, &h, need) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let class = match q.get("class") {
        None => idn_link::stream::Class::Normal,
        Some(c) => match idn_link::stream::class_from(c) {
            Some(c) => c,
            None => return err(StatusCode::BAD_REQUEST, idn_link::stream::CLASS_REFUSED),
        },
    };
    let user = c.name;
    let opened = app.sm.open_stream_by(&fp, &service, &user, c.role, class);
    let mut st = match opened.await {
        Ok(s) => s,
        Err(e) => return stream_refused(&e),
    };
    let holder = Holder::of(&app, &h, need);
    let sm = app.sm.clone();
    // (Dropped with their right to it: both ends closed. It was asked at the opening only:
    // somebody removed or made a viewer kept their way into the machine for as long as the
    // stream carried something.)
    ws.on_upgrade(move |socket| async move {
        tokio::select! {
            _ = idn_link::stream::splice_ws(&mut st, socket, &service) => {}
            why = holder.until_ended(&sm) => sm.stream_cut(&fp, &service, &user, &why.text),
        }
    })
}

/// The headers a forwarded display request takes from the caller's (the Site Manager's
/// own `Authorization` and cookies stay here).
/// (`X-IDN-Display: 1` too: the display takes a change only with it, as on its own port.)
const DISPLAY_HEADERS: &[&str] = &["content-type", "accept", "x-idn-client", "x-idn-display"];

/// A machine's display API through the Site Manager (idn-link.md §L.9.5): `ANY
/// /api/machines/{fp}/display/{path}` goes to the machine's `display.api` over its link
/// as `/{path}`, with the display's own token from `X-IDN-Display-Token` as its bearer
/// token (the machine checks it, as on its network port). An Operator's: it reaches into
/// the machine. A change (not GET) is audited here as well as there.
pub(super) async fn machine_display(
    State(app): State<App>,
    method: axum::http::Method,
    c: Caller,
    h: HeaderMap,
    Path((fp, path)): Path<(String, String)>,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Response {
    if let Err(e) = c.need(&app, Role::Operator) {
        return e;
    }
    // A WebSocket can't cross this way (one request, one answer).
    if h.contains_key(axum::http::header::UPGRADE) {
        return idn_web::axum::refused(
            StatusCode::NOT_IMPLEMENTED,
            Code::Unsupported,
            "a WebSocket can't be forwarded by the Site Manager",
        );
    }
    let mut headers: Vec<(String, String)> = DISPLAY_HEADERS
        .iter()
        .filter_map(|k| Some((k.to_string(), h.get(*k)?.to_str().ok()?.to_owned())))
        .collect();
    if let Some(t) = h.get("x-idn-display-token").and_then(|v| v.to_str().ok()) {
        headers.push(("authorization".into(), format!("Bearer {t}")));
    }
    let head = idn_link::http::RequestHead {
        method: method.as_str().to_owned(),
        path: format!("/{path}"),
        query: uri.query().unwrap_or("").to_owned(),
        headers,
        peer: request_from().0,
    };
    let user = c.name;
    let mut st = match app
        .sm
        .open_stream_by(
            &fp,
            "display.api",
            &user,
            c.role,
            idn_link::stream::Class::Normal,
        )
        .await
    {
        Ok(s) => s,
        Err(e) => return stream_refused(&e),
    };
    let got = idn_link::http::ask(&mut st, &head, &body).await;
    if method != axum::http::Method::GET {
        app.sm.audit(
            &user,
            &fp,
            "machine.display",
            serde_json::json!({
                "method": head.method,
                "path": head.path,
                "status": got.as_ref().ok().map(|(r, _)| r.status),
                "error": got.as_ref().err().map(|e| e.to_string()),
            }),
        );
    }
    match got {
        Ok((r, body)) => {
            // (A final status only: a machine can't make this an upgrade or anything odd.)
            let status = StatusCode::from_u16(r.status)
                .ok()
                .filter(|s| (200..600).contains(&s.as_u16()))
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let mut resp = (status, body).into_response();
            let hm = resp.headers_mut();
            hm.insert(
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                axum::http::HeaderValue::from_static("nosniff"),
            );
            if let Ok(v) = axum::http::HeaderValue::from_str(&r.ctype)
                && !r.ctype.is_empty()
            {
                hm.insert(axum::http::header::CONTENT_TYPE, v);
            }
            for (k, v) in &r.headers {
                // Only the machine's own headers a caller can use; never one setting
                // cookies or the connection's for the Site Manager's address.
                let k = k.to_ascii_lowercase();
                if (k.starts_with("x-idn-") || k == "cache-control" || k == "etag")
                    && let (Ok(n), Ok(v)) = (
                        axum::http::HeaderName::from_bytes(k.as_bytes()),
                        axum::http::HeaderValue::from_str(v),
                    )
                {
                    hm.append(n, v);
                }
            }
            resp
        }
        Err(e) => stream_refused(&e),
    }
}

/// The answer for a stream that couldn't be opened or answered.
fn stream_refused(e: &std::io::Error) -> Response {
    let (status, code) = idn_link::stream::http_refusal(e);
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    idn_web::axum::refused(status, code, e)
}
