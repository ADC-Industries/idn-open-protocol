//! What waits for a person's answer: one list of the machines that asked to join on the
//! LAN, those that asked with a waiting enrolment token over the link, and the programs
//! that asked for a key through a machine. The places each kind has of its own stay.

use crate::SiteError;
use crate::link::server::TokenRecord;
use crate::machine_ops::LinkSide;
use idn_authority::Authority;
use serde_json::{Value, json};

/// Everything that waits, the longest waiting first. Each has `kind`, `id`, `name`,
/// `fingerprint` and `asked_at` (Unix seconds), and what its kind knows besides:
/// - `lan`: `device` (what it says it is), `code` (shown on both sides), `address`,
///   `by_code`; `approve` and `deny` answer it by its `id`, a number;
/// - `token`: `tags`; its `id` is its enrolment token's, a text: `approve` and `deny`
///   take it too, as `/api/tokens/{id}/admit` and `…/refuse` do;
/// - `program`: `via` (the machine it came through; `fingerprint` is that one's),
///   `code_ok`; the hosting program answers it. Never the PIN typed there.
pub(crate) fn list(a: &Authority, link: Option<&dyn LinkSide>) -> Result<Vec<Value>, SiteError> {
    let asked = link.map_or_else(|| Ok(Vec::new()), LinkSide::waiting)?;
    Ok(with_tokens(a, &asked))
}

/// [`list`] with the undecided requests made with enrolment tokens, `asked`.
pub(crate) fn with_tokens(a: &Authority, asked: &[TokenRecord]) -> Vec<Value> {
    let lan = a.pending().into_iter().map(|p| {
        json!({
            "kind": "lan", "id": p.id, "name": p.name, "fingerprint": p.fingerprint,
            "asked_at": p.asked_at, "device": p.kind, "code": p.code,
            "address": p.address.map(|x| x.to_string()).unwrap_or_default(),
            "by_code": p.by_code,
        })
    });
    let programs = a.key_requests().into_iter().map(|r| {
        json!({
            "kind": "program", "id": r.id, "name": r.client,
            "fingerprint": r.via_fingerprint, "asked_at": r.asked_at, "via": r.via,
            "code_ok": r.code_ok,
        })
    });
    let mut all: Vec<Value> = lan
        .chain(asked.iter().filter_map(of_token))
        .chain(programs)
        .collect();
    all.sort_by_key(|v| v["asked_at"].as_u64());
    all
}

/// The request made with the token `t`; `None`: nobody asked with it.
fn of_token(t: &TokenRecord) -> Option<Value> {
    let asked = t.asked.as_ref()?;
    Some(json!({
        "kind": "token", "id": t.id, "name": asked.name, "fingerprint": t.used_by,
        "asked_at": asked.asked_ms.max(0) / 1000, "tags": t.tags,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request made with a token is listed under the token's id; a token nobody asked
    /// with isn't.
    #[test]
    fn a_token_s_request() {
        let mut v = json!({
            "id": "00aa11bb22cc33dd", "name": null, "tags": {"room": "Booth"},
            "created_ms": 1, "expires_ms": 2, "used_by": "ab", "secret": "", "waiting": true,
        });
        let nobody: TokenRecord = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(of_token(&nobody), None);
        v["asked"] = json!({"name": "press", "asked_ms": 5000, "decision": null});
        let asked: TokenRecord = serde_json::from_value(v).unwrap();
        assert_eq!(
            of_token(&asked).unwrap(),
            json!({"kind": "token", "id": "00aa11bb22cc33dd", "name": "press",
                "fingerprint": "ab", "asked_at": 5, "tags": {"room": "Booth"}})
        );
    }
}
