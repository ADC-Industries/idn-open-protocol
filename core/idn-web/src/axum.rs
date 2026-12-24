//! The axum servers' shared answers (Voice, the IDN Node's local API, the Site Manager's
//! link API): the one error format of every IDN program's HTTP API,
//! `{"ok": false, "error": why, "code": code}` (as [`super::Response::json_err`] has it),
//! and the layer that puts the framework's own refusals in it.

use ::axum::Json;
use ::axum::http::{StatusCode, header};
use ::axum::response::{IntoResponse, Response};
use idn_common::code::Code;

/// The largest body of the framework's own refusal read to put it in the error format.
const REFUSAL_MOST: usize = 64 * 1024;

/// An error answer: `{"ok": false, "error": why, "code": code}` as JSON with `status`, its
/// code the one the status says ([`Code::of_answer`]): [`refused`] where another one is right.
pub fn err(status: StatusCode, why: impl ToString) -> Response {
    let why = why.to_string();
    refused(status, Code::of_answer(status.as_u16(), &why), why)
}

/// An error answer with its own `code`: `{"ok": false, "error": why, "code": code}` as JSON
/// with `status`.
pub fn refused(status: StatusCode, code: Code, why: impl ToString) -> Response {
    (
        status,
        Json(serde_json::json!({
            "ok": false,
            "error": why.to_string(),
            "code": code.as_str(),
        })),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal's body: its text and its code, the status's own unless given.
    #[test]
    fn a_refusal_has_its_code() {
        let body = |r: Response| -> serde_json::Value {
            let b = std::pin::pin!(::axum::body::to_bytes(r.into_body(), REFUSAL_MOST));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            match b.poll(&mut cx) {
                std::task::Poll::Ready(b) => serde_json::from_slice(&b.unwrap()).unwrap(),
                std::task::Poll::Pending => panic!("a whole body waits for nothing"),
            }
        };
        assert_eq!(
            body(err(StatusCode::NOT_FOUND, "no such page")),
            serde_json::json!({"ok": false, "error": "no such page", "code": "not_found"})
        );
        let r = refused(
            StatusCode::BAD_REQUEST,
            Code::CodeUsed,
            "token already used",
        );
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body(r),
            serde_json::json!({"ok": false, "error": "token already used", "code": "code_used"})
        );
        assert_eq!(body(fail("a disk"))["code"], "internal");
    }
}
