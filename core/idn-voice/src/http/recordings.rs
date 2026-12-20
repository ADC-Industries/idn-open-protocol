//! Recordings over HTTP (§V.7, §V.10): the list with its filters, a recording's sound as
//! an Ogg Opus file any player takes (or its packets as stored), and a recording removed.
//! Administrators and the site's program only.

use super::{admin, asked_here, bad, err, not_here};
use crate::Voice;
use crate::store::{Pick, Transmission};
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;

/// Recordings listed when no `limit` is given, and at most.
pub const LIST_DEFAULT: usize = 200;
pub const LIST_MAX: usize = 1000;

/// What a sound answer is sent in (bytes); a chunk is sent once it holds this much.
const CHUNK: usize = 32 << 10;
/// Chunks read ahead of the client at most.
const AHEAD: usize = 4;

/// `GET BASE/api/recordings`'s filters, all optional.
#[derive(Deserialize)]
pub(super) struct ListQuery {
    /// Started at or after (ms).
    since_ms: Option<i64>,
    /// Started before (ms).
    until_ms: Option<i64>,
    /// The channel's id or name.
    channel: Option<String>,
    /// Who talked: a key (`driver:…`, `handset:…`, `person:…`) or a user's name.
    from_id: Option<String>,
    /// The handset's id or name.
    handset: Option<String>,
    /// At most this many ([`LIST_DEFAULT`], at most [`LIST_MAX`]).
    limit: Option<usize>,
    /// Only ids below this (paging): newest first then.
    before_id: Option<u64>,
    /// `asc` (oldest first, the default) or `desc` (newest first).
    order: Option<String>,
}

/// The query as the store picks it, and the filter asked in its scan; `Err`: why it is
/// refused.
fn pick_of(v: &Voice, q: &ListQuery) -> Result<(Pick, impl Fn(&Transmission) -> bool), String> {
    let newest_first = match q.order.as_deref() {
        None => q.before_id.is_some(),
        Some("asc") => false,
        Some("desc") => true,
        Some(_) => return Err("order: asc or desc".into()),
    };
    let pick = Pick {
        since_ms: q.since_ms.unwrap_or(0),
        until_ms: q.until_ms,
        before_id: q.before_id,
        limit: q.limit.unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX),
        newest_first,
    };
    // A channel by its id, else by its name as it is now.
    let channel = match q.channel.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(c) => match c.parse::<u32>() {
            Ok(id) => Some(id),
            Err(_) => Some(
                v.hub
                    .channels()
                    .iter()
                    .find(|x| x.name.eq_ignore_ascii_case(c))
                    .map(|x| x.id)
                    .ok_or("no such channel")?,
            ),
        },
    };
    // A handset by its id or its name: the recordings name it (`handset`) and, without a
    // driver, give its key (`handset:<id>`). One removed since is still found by either.
    let handset = q
        .handset
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| {
            let known = v.hub.store.handsets().unwrap_or_default();
            let found = known
                .iter()
                .find(|x| x.id == h || x.name.eq_ignore_ascii_case(h));
            let name = found.map_or(h.to_owned(), |x| x.name.clone());
            let key = format!("handset:{}", found.map_or(h, |x| x.id.as_str()));
            (name, key)
        });
    let from = q.from_id.clone().filter(|f| !f.is_empty());
    let keep = move |t: &Transmission| {
        channel.is_none_or(|c| t.channel == Some(c))
            && from.as_deref().is_none_or(|f| t.from_key() == f)
            && handset.as_ref().is_none_or(|(name, key)| {
                t.handset
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
                    || t.from_id.as_deref() == Some(key.as_str())
            })
    };
    Ok((pick, keep))
}

/// A transmission as listed: its record, `duration_ms` and, while its file is there, its
/// file's `bytes`.
fn entry(v: &Voice, t: &Transmission) -> Value {
    let mut e = json!(t);
    e["duration_ms"] = json!((t.end_ms - t.start_ms).max(0));
    if let Ok(m) = std::fs::metadata(crate::record::path(&v.hub.dir, t.id)) {
        e["bytes"] = json!(m.len());
    }
    e
}

/// `GET BASE/api/recordings`: the newest `limit` that match, oldest first unless asked
/// otherwise (`order=desc`, or paging with `before_id`).
pub(super) async fn list(
    State(v): State<Voice>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    if let Err(e) = admin(&v, &headers) {
        return e;
    }
    // (The store's scan off the runtime that carries everyone's sound.)
    let r = tokio::task::spawn_blocking(move || {
        let (pick, keep) = pick_of(&v, &q).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let list = v
            .hub
            .store
            .transmissions(&pick, keep)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok::<_, (StatusCode, String)>(list.iter().map(|t| entry(&v, t)).collect::<Vec<_>>())
    })
    .await;
    match r {
        Ok(Ok(list)) => axum::Json(json!(list)).into_response(),
        Ok(Err((status, e))) => err(status, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `DELETE BASE/api/recordings/{id}`: its index entry and its file gone, audited.
pub(super) async fn remove(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let _ = v.hub.store.remove_transmission(id);
    crate::record::remove(&v.hub.dir, id);
    v.hub
        .host
        .audit(&who.name, "voice.recording.remove", json!({"id": id}));
    axum::Json(json!({})).into_response()
}

#[derive(Deserialize)]
pub(super) struct SoundQuery {
    /// `ogg` (the default) or `raw`.
    format: Option<String>,
}

/// How a recording's sound is sent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    /// An Ogg Opus file.
    Ogg,
    /// The packets as stored, each its length (u16 LE) and its bytes.
    Raw,
}

/// `GET BASE/api/recordings/{id}/sound`: the recording as an Ogg Opus file
/// (`?format=raw`: its packets, each its length as u16 LE then its bytes), sent as it is
/// read (never held whole). The whole file each time: no `Range`. 404 for a recording
/// not listed or whose file is gone.
pub(super) async fn sound(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Query(q): Query<SoundQuery>,
) -> Response {
    if let Err(e) = admin(&v, &headers) {
        return e;
    }
    let format = match q.format.as_deref() {
        None | Some("ogg") => Format::Ogg,
        Some("raw") => Format::Raw,
        Some(_) => return bad("format: ogg or raw"),
    };
    let dir = v.hub.dir.clone();
    let opened = tokio::task::spawn_blocking(move || {
        if v.hub.store.transmission(id)?.is_none() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        crate::record::Frames::open(&dir, id)
    })
    .await
    .unwrap_or_else(|e| Err(io::Error::other(e)));
    let frames = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return err(StatusCode::NOT_FOUND, "no such recording");
        }
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(AHEAD);
    tokio::task::spawn_blocking(move || send_sound(frames, format, id, &tx));
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|c| (c, rx))
    }));
    let (ctype, name) = match format {
        Format::Ogg => ("audio/ogg; codecs=opus", format!("voice-{id}.opus")),
        Format::Raw => ("application/octet-stream", format!("voice-{id}.raw")),
    };
    (
        [
            (header::CONTENT_TYPE, ctype.to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("inline; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        body,
    )
        .into_response()
}

/// Reads `frames` and sends them as `format` in chunks of about [`CHUNK`], until the end
/// or the client is gone (on a blocking thread: the file is read as it is sent).
fn send_sound(
    frames: crate::record::Frames,
    format: Format,
    id: u64,
    tx: &tokio::sync::mpsc::Sender<io::Result<Bytes>>,
) {
    let mut buf: Vec<u8> = Vec::with_capacity(CHUNK + 4096);
    let out = |buf: &mut Vec<u8>, last: bool| -> bool {
        if buf.len() < CHUNK && !last {
            return true;
        }
        let chunk = Bytes::from(std::mem::replace(buf, Vec::with_capacity(CHUNK + 4096)));
        tx.blocking_send(Ok(chunk)).is_ok()
    };
    let mut frames = frames.peekable();
    if format == Format::Raw {
        for f in frames {
            match f {
                Ok((_, p)) => {
                    buf.extend_from_slice(&(p.len() as u16).to_le_bytes());
                    buf.extend_from_slice(&p);
                    if !out(&mut buf, false) {
                        return;
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
            }
        }
        let _ = out(&mut buf, true);
        return;
    }
    // Stereo when the recording's first packet is (an IEM channel's), else mono.
    let channels = match frames.peek() {
        Some(Ok((_, p))) if crate::ogg::packet_stereo(p) => 2,
        _ => 1,
    };
    let (mut w, head) = crate::ogg::Writer::new(id as u32, channels, "idn-voice");
    buf.extend(head);
    for f in frames {
        match f {
            // (A packet lost on the way was never written: nothing is counted for it,
            // and players play the packets back to back.)
            Ok((_, p)) => {
                if let Some(page) = w.push(&p) {
                    buf.extend(page);
                    if !out(&mut buf, false) {
                        return;
                    }
                }
            }
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
                return;
            }
        }
    }
    buf.extend(w.finish());
    let _ = out(&mut buf, true);
}
