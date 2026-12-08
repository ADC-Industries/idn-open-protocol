//! The axum servers' shared answers (Voice, the IDN Node's local API, the Site Manager's
//! link API): the one error format of every IDN program's HTTP API,
//! `{"ok": false, "error": why}` (as [`super::Response::json_err`] has it), and the layer
//! that puts the framework's own refusals in it.

use ::axum::Json;
use ::axum::http::{StatusCode, header};
use ::axum::response::{IntoResponse, Response};

/// The largest body of the framework's own refusal read to put it in the error format.
const REFUSAL_MOST: usize = 64 * 1024;

/// An error answer: `{"ok": false, "error": why}` as JSON with `status`.
pub fn err(status: StatusCode, why: impl ToString) -> Response {
    (
        status,
        Json(serde_json::json!({"ok": false, "error": why.to_string()})),
    )
        .into_response()
}

/// A failure of the server's own: 500 with its reason.
pub fn fail(e: impl ToString) -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, e)
}

/// The framework's own refusals (a body that isn't the JSON asked for, a bad path or
/// query, a method not allowed, a body too large) in the one error format: an axum
/// `map_response` layer for every IDN router. Answers that already have a body type other
/// than plain text are left alone; other headers (`Allow`) are kept.
pub async fn json_errors(r: Response) -> Response {
    let status = r.status();
    if !(status.is_client_error() || status.is_server_error()) {
        return r;
    }
    let plain = r
        .headers()
        .get(header::CONTENT_TYPE)
        .is_none_or(|v| v.as_bytes().starts_with(b"text/plain"));
    // A compressed body can't be read as text: left as it is.
    if !plain || r.headers().contains_key(header::CONTENT_ENCODING) {
        return r;
    }
    let (parts, body) = r.into_parts();
    let text = ::axum::body::to_bytes(body, REFUSAL_MOST)
        .await
        .unwrap_or_default();
    let mut why = String::from_utf8_lossy(&text).trim().to_owned();
    if why.is_empty() {
        why = status.canonical_reason().unwrap_or("refused").to_owned();
    }
    let mut out = err(status, why);
    // The headers that describe the old body don't describe the new one.
    let about_body = [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::TRANSFER_ENCODING,
        header::ETAG,
    ];
    for (k, v) in &parts.headers {
        if !about_body.contains(k) {
            out.headers_mut().append(k.clone(), v.clone());
        }
    }
    out
}
