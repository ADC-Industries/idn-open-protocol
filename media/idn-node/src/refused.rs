//! How the Node's doors say no: every refusal with its code
//! ([`idn_common::code::Code`]) beside its text, over HTTP as `{"ok": false, "error",
//! "code"}`.

pub(crate) use idn_common::code::{Code, Refusal, code_of};
use idn_web::Response;

/// A refusal of the panel's API, with `status`.
pub(crate) fn http(status: &'static str, why: impl Into<Refusal>) -> Response {
    Response::new(status, "application/json", why.into().json().to_string())
}

/// A refusal of the local API (axum), with `status`.
pub(crate) fn axum(
    status: axum::http::StatusCode,
    why: impl Into<Refusal>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    (status, axum::Json(why.into().json())).into_response()
}

/// The refusal in an answer over the link, as its payload ([`Refusal::wire`]).
pub(crate) fn link_payload(why: impl Into<Refusal>) -> Vec<u8> {
    why.into().wire()
}

/// The code of a request to another machine that got no answer: `timeout`, or
/// `machine_offline` for one that can't be reached; an error with a code of its own keeps
/// it.
pub(crate) fn of_peer(e: &std::io::Error) -> Code {
    match code_of(e) {
        Code::OutsideFailed | Code::Internal => Code::MachineOffline,
        c => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_carries_its_code_on_every_door() {
        let why = || Code::NotFound.why("no such file");
        let r = http("404 Not Found", why());
        assert_eq!(r.status, "404 Not Found");
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"ok": false, "error": "no such file", "code": "not_found"})
        );
        let r = axum(axum::http::StatusCode::NOT_FOUND, why());
        assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND);
        let v: serde_json::Value = serde_json::from_slice(&link_payload(why())).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"error": "no such file", "code": "not_found"})
        );
    }

    #[test]
    fn a_machine_that_cant_be_reached_is_offline() {
        use std::io::{Error, ErrorKind};
        let of = |k: ErrorKind| of_peer(&Error::new(k, "why"));
        assert_eq!(of(ErrorKind::TimedOut), Code::Timeout);
        assert_eq!(of(ErrorKind::ConnectionRefused), Code::MachineOffline);
        assert_eq!(of(ErrorKind::NotConnected), Code::MachineOffline);
        assert_eq!(
            of_peer(&Code::MachineRefused.io("no")),
            Code::MachineRefused
        );
    }
}
