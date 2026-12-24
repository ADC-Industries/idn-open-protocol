//! The recordings' timeline's markers over HTTP (§V.7): SOS alerts as the store keeps them
//! (raised, and acknowledged), text messages (as long as the retention keeps them), and
//! the notes the site's program puts there. Administrators and the site's program only.

use super::recordings::{LIST_MAX, channel_id, conversation_of, handset_of};
use super::{admin, asked_here, bad, err, not_here};
use crate::Voice;
use crate::store::{Message, Note, SosFrom, SosRecord};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;

/// Markers listed when no `limit` is given, and at most.
pub const MARKERS_DEFAULT: usize = 1000;
pub const MARKERS_MAX: usize = 10 * LIST_MAX;
/// A note's text at most, characters.
const NOTE_MAX: usize = 2000;

/// `GET BASE/api/markers`'s filters, all optional.
#[derive(Deserialize)]
pub(super) struct MarkersQuery {
    /// Markers reaching from this (ms) ...
    since_ms: Option<i64>,
    /// ... until before this.
    until_ms: Option<i64>,
    /// One channel's (its id or name): with those of no channel (SOS alerts, notes for the
    /// whole site).
    channel: Option<String>,
    /// One handset's (its id or name): its SOS alerts and messages only.
    handset: Option<String>,
    /// One conversation of a dispatch line (its driver's key): its messages, and that
    /// driver's SOS alerts, only.
    conversation: Option<String>,
    /// Kinds, comma-separated: `sos`, `message`, `note` or a note's own word.
    kind: Option<String>,
    /// At most this many, the oldest ([`MARKERS_DEFAULT`], at most [`MARKERS_MAX`]).
    limit: Option<usize>,
}

/// The channel of a conversation's key, `c:ID`.
fn conv_channel(conv: &str) -> Option<u32> {
    conv.strip_prefix("c:")?.parse().ok()
}

/// The two people of a direct conversation's key, `d:A\nB`.
fn conv_people(conv: &str) -> Option<Vec<String>> {
    let (a, b) = conv.strip_prefix("d:")?.split_once('\n')?;
    Some(vec![a.to_owned(), b.to_owned()])
}

fn sos_marker(r: &SosRecord) -> Value {
    let mut m = json!({
        "id": format!("sos:{}", r.key),
        "kind": "sos",
        "at_ms": r.first_ms,
        "end_ms": r.ack_ms,
        "from": r.from,
        "from_id": r.from_id,
        "handset": null,
        "handset_id": null,
        "driver": null,
        "person": null,
        "person_id": null,
        "last_ms": r.time_ms,
        "count": r.count,
        "position": r.position,
        "by": r.by,
    });
    match &r.raised {
        SosFrom::Handset {
            handset_id,
            handset,
            driver,
        } => {
            m["handset"] = json!(handset);
            m["handset_id"] = json!(handset_id);
            m["driver"] = json!(driver);
        }
        SosFrom::Person { person_id, person } => {
            m["person"] = json!(person);
            m["person_id"] = json!(person_id);
        }
    }
    if !r.text.is_empty() {
        m["text"] = json!(r.text);
    }
    m
}

fn message_marker(x: &Message) -> Value {
    json!({
        "id": format!("msg:{}", x.seq),
        "kind": "message",
        "at_ms": x.time_ms,
        "text": x.text,
        "from": x.from,
        "from_id": x.from_id,
        "handset": x.handset,
        "handset_id": x.handset_id,
        "channel": conv_channel(&x.conv),
        "to": conv_people(&x.conv),
        "conversation": x.conversation,
        "conversation_name": x.conversation_name,
    })
}

fn note_marker(n: &Note) -> Value {
    json!({
        "id": format!("note:{}", n.id),
        "kind": n.kind,
        "at_ms": n.at_ms,
        "end_ms": n.end_ms,
        "text": n.text,
        "channel": n.channel,
        "by": n.by,
        "made_ms": n.made_ms,
    })
}

/// `GET BASE/api/markers`: the markers reaching into the range asked, by time (`at_ms`,
/// then `id`): `{id, kind, at_ms, end_ms?, text?, from?, from_id?, handset?, handset_id?,
/// channel?, …}`, with null for what a marker hasn't.
pub(super) async fn list(
    State(v): State<Voice>,
    headers: HeaderMap,
    Query(q): Query<MarkersQuery>,
) -> Response {
    if let Err(e) = admin(&v, &headers) {
        return e;
    }
    let r = tokio::task::spawn_blocking(move || {
        let since = q.since_ms.unwrap_or(0);
        let until = q.until_ms.unwrap_or(i64::MAX);
        let channel =
            channel_id(&v, q.channel.as_deref()).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let handset = handset_of(&v, q.handset.as_deref());
        let conversation = conversation_of(q.conversation.as_deref());
        let kinds: Option<Vec<String>> = q.kind.as_deref().map(|k| {
            k.split(',')
                .map(|x| x.trim().to_ascii_lowercase())
                .filter(|x| !x.is_empty())
                .collect()
        });
        let wants = |k: &str| kinds.as_ref().is_none_or(|ks| ks.iter().any(|x| x == k));
        let limit = q.limit.unwrap_or(MARKERS_DEFAULT).clamp(1, MARKERS_MAX);
        let fail = |e: io::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        let mut out: Vec<(i64, String, Value)> = Vec::new();
        if wants("sos") {
            for r in v.hub.store.sos_records(since, until).map_err(fail)? {
                if handset
                    .as_ref()
                    .is_none_or(|(id, _, _)| r.raised.handset_id() == Some(id.as_str()))
                    && conversation
                        .as_ref()
                        .is_none_or(|c| r.from_id.as_ref() == Some(c))
                {
                    out.push((r.first_ms, format!("sos:{:020}", r.key), sos_marker(&r)));
                }
            }
        }
        if wants("message") {
            for m in v
                .hub
                .store
                .messages_between(since, until, channel)
                .map_err(fail)?
            {
                let from_it = handset.as_ref().is_none_or(|(id, name, key)| {
                    m.handset_id.as_deref() == Some(id.as_str())
                        || m.handset
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(name))
                        || m.from_id.as_deref() == Some(key.as_str())
                });
                if from_it && (conversation.is_none() || m.conversation == conversation) {
                    out.push((m.time_ms, format!("msg:{:020}", m.seq), message_marker(&m)));
                }
            }
        }
        // (Notes are no handset's, and no conversation's.)
        if handset.is_none() && conversation.is_none() {
            for n in v.hub.store.notes(since, until).map_err(fail)? {
                let here = channel.is_none() || n.channel.is_none() || n.channel == channel;
                if here && wants(&n.kind) {
                    out.push((n.at_ms, format!("note:{:020}", n.id), note_marker(&n)));
                }
            }
        }
        out.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        out.truncate(limit);
        Ok::<_, (StatusCode, String)>(out.into_iter().map(|(_, _, m)| m).collect::<Vec<_>>())
    })
    .await;
    match r {
        Ok(Ok(list)) => axum::Json(json!(list)).into_response(),
        Ok(Err((status, e))) => err(status, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST BASE/api/markers`'s body: a note on the timeline.
#[derive(Deserialize)]
pub(super) struct NoteBody {
    at_ms: i64,
    end_ms: Option<i64>,
    text: String,
    /// The channel it is about (its id or name), or none for the whole site.
    channel: Option<Value>,
    /// Its kind: `note` (the default) or a word of the program's own (letters, digits,
    /// `-` and `_`, 32 at most; not `sos` or `message`).
    kind: Option<String>,
}

/// Whether `k` may be a note's kind.
fn note_kind_ok(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 32
        && k.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && k != "sos"
        && k != "message"
}

/// `POST BASE/api/markers`: a note put on the timeline, audited. The marker made (its
/// `id` is `note:N`).
pub(super) async fn add(
    State(v): State<Voice>,
    headers: HeaderMap,
    axum::Json(b): axum::Json<NoteBody>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let text: String = b
        .text
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect();
    if text.is_empty() || text.chars().count() > NOTE_MAX {
        return bad(format!("text: 1 to {NOTE_MAX} characters"));
    }
    if b.at_ms < 0 || b.end_ms.is_some_and(|e| e < b.at_ms) {
        return bad("at_ms: ms since 1970; end_ms: at or after at_ms");
    }
    let kind = b
        .kind
        .as_deref()
        .map(|k| k.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "note".to_owned());
    if !note_kind_ok(&kind) {
        return bad("kind: note, or a word of a-z, 0-9, - and _ (not sos or message)");
    }
    let channel = match &b.channel {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return bad("channel: its id or name"),
    };
    let channel = match channel_id(&v, channel.as_deref()) {
        Ok(Some(c)) if v.hub.channels().iter().any(|x| x.id == c) => Some(c),
        Ok(Some(_)) | Err(_) => return bad("no such channel"),
        Ok(None) => None,
    };
    let note = Note {
        id: 0,
        kind,
        at_ms: b.at_ms,
        end_ms: b.end_ms,
        text,
        channel,
        by: who.name.clone(),
        made_ms: crate::hub::now_ms(),
    };
    let hub = v.hub.clone();
    let r = tokio::task::spawn_blocking(move || hub.store.add_note(note))
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)));
    match r {
        Ok(n) => {
            v.hub.host.audit(
                &who.name,
                "voice.marker.add",
                json!({"id": format!("note:{}", n.id), "kind": n.kind, "at_ms": n.at_ms}),
            );
            axum::Json(note_marker(&n)).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `DELETE BASE/api/markers/{id}`: a note taken off the timeline (`note:N`, or `N`),
/// audited. SOS alerts and messages aren't removed here (400); 404 for no such note.
pub(super) async fn remove(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let Ok(n) = id.strip_prefix("note:").unwrap_or(&id).parse::<u64>() else {
        return bad("only notes are taken off the timeline: note:N");
    };
    let hub = v.hub.clone();
    let r = tokio::task::spawn_blocking(move || hub.store.remove_note(n))
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)));
    match r {
        Ok(true) => {
            v.hub.host.audit(
                &who.name,
                "voice.marker.remove",
                json!({"id": format!("note:{n}")}),
            );
            axum::Json(json!({})).into_response()
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "no such note"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversations_name_their_channel_or_people() {
        assert_eq!(conv_channel("c:12"), Some(12));
        assert_eq!(conv_channel("d:ann\nbob"), None);
        assert_eq!(
            conv_people(&crate::store::direct("bob", "ann")),
            Some(vec!["ann".to_owned(), "bob".to_owned()])
        );
        assert_eq!(conv_people("c:1"), None);
    }

    #[test]
    fn note_kinds() {
        assert!(note_kind_ok("note") && note_kind_ok("shift-change") && note_kind_ok("q_2"));
        assert!(!note_kind_ok("sos") && !note_kind_ok("message") && !note_kind_ok(""));
        assert!(!note_kind_ok("Bad Word") && !note_kind_ok(&"x".repeat(33)));
    }
}
