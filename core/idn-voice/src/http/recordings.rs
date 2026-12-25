//! Recordings over HTTP (§V.7, §V.10): the list with its filters, a recording's sound as
//! an Ogg Opus file any player takes (or its packets as stored), its waveform and loudness,
//! protecting it from removal, who listened to it, a recording removed, and those of a time
//! range (or named by their ids) exported as one file. Administrators and the site's
//! program only. A recording's sound is read from disk, else from where it was put (the site's
//! bucket then), whatever the setting says now.

use super::{admin, asked_here, bad, err, not_here};
use crate::Voice;
use crate::hub::Sound;
use crate::store::{ClipAt, ListenedPick, Pick, Removal, Transmission};
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
#[cfg(feature = "opus")]
use idn_common::code::Code;
#[cfg(feature = "opus")]
use idn_web::axum::refused;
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

/// The filters every call for recordings takes (the list, the search, the call for many
/// transcripts, the export), all optional: flattened into each one's query or body, so one
/// added here is there in all four. `C`: what a channel is given as (the export's body takes
/// its number as a number too).
///
/// Text only: a flattened field of a query is handed over as text, whatever its type (the
/// times and numbers are each call's own fields).
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
pub(super) struct Filter<C = String> {
    /// The channel's id or name.
    pub(super) channel: Option<C>,
    /// Who talked: a key (`driver:…`, `handset:…`, `person:…`) or a user's name.
    pub(super) from_id: Option<String>,
    /// The handset's id or name.
    pub(super) handset: Option<String>,
    /// One conversation of a dispatch line: its driver's key.
    pub(super) conversation: Option<String>,
}

#[cfg(feature = "opus")]
impl Filter<Value> {
    /// Whether any filter is given (not empty).
    fn any(&self) -> bool {
        let given = |f: &Option<String>| f.as_deref().is_some_and(|f| !f.trim().is_empty());
        let channel = match &self.channel {
            None | Some(Value::Null) => false,
            Some(Value::String(s)) => !s.trim().is_empty(),
            Some(_) => true,
        };
        channel || given(&self.from_id) || given(&self.handset) || given(&self.conversation)
    }

    /// The filters with the channel as text, none for an empty one; `Err`: why it is
    /// refused.
    fn in_text(&self) -> Result<Filter, String> {
        let channel = match &self.channel {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => Some(n.to_string()),
            Some(Value::String(s)) => Some(s.clone()).filter(|s| !s.trim().is_empty()),
            Some(_) => return Err("channel: its id or name".into()),
        };
        Ok(Filter {
            channel,
            from_id: self.from_id.clone(),
            handset: self.handset.clone(),
            conversation: self.conversation.clone(),
        })
    }
}

/// `GET BASE/api/recordings`'s query, all optional.
#[derive(Deserialize, Default)]
pub(super) struct ListQuery {
    /// Started at or after (ms).
    pub(super) since_ms: Option<i64>,
    /// Started before (ms).
    pub(super) until_ms: Option<i64>,
    #[serde(flatten)]
    pub(super) filter: Filter,
    /// At most this many ([`LIST_DEFAULT`], at most [`LIST_MAX`]).
    pub(super) limit: Option<usize>,
    /// Only ids below this (paging): newest first then.
    pub(super) before_id: Option<u64>,
    /// `asc` (oldest first, the default) or `desc` (newest first).
    pub(super) order: Option<String>,
    /// `1`: each with its waveform (`peaks`), when it has one.
    pub(super) peaks: Option<String>,
    /// `1`: the protected ones only.
    pub(super) protected: Option<String>,
}

/// A query's yes or no (`1`, `true`; `0`, `false`, empty); `Err` for anything else.
pub(super) fn yes(v: Option<&str>, what: &str) -> Result<bool, String> {
    match v.map(str::trim) {
        None | Some("" | "0" | "false") => Ok(false),
        Some("1" | "true") => Ok(true),
        Some(_) => Err(format!("{what}: 1 or 0")),
    }
}

/// A channel asked by its id, else by its name as it is now; none for none asked. `Err`
/// for a name no channel has.
pub(super) fn channel_id(v: &Voice, c: Option<&str>) -> Result<Option<u32>, String> {
    match c.map(str::trim) {
        None | Some("") => Ok(None),
        Some(c) => match c.parse::<u32>() {
            Ok(id) => Ok(Some(id)),
            Err(_) => v
                .hub
                .channels()
                .iter()
                .find(|x| x.name.eq_ignore_ascii_case(c))
                .map(|x| Some(x.id))
                .ok_or_else(|| "no such channel".to_owned()),
        },
    }
}

/// A handset asked for ([`handset_of`]).
pub(super) struct AskedHandset {
    pub(super) id: String,
    name: String,
    /// `handset:<id>`.
    key: String,
}

impl AskedHandset {
    /// Whether a recording or message naming handset `name` with `id`, from `from_id`, is
    /// this one's.
    pub(super) fn sent(&self, id: Option<&str>, name: Option<&str>, from_id: Option<&str>) -> bool {
        id == Some(self.id.as_str())
            || name.is_some_and(|n| n.eq_ignore_ascii_case(&self.name))
            || from_id == Some(self.key.as_str())
    }
}

/// A handset asked by its id or its name. Recordings and messages name it and give its id,
/// and without a driver give its key; one removed since is still found by what was asked.
pub(super) fn handset_of(v: &Voice, h: Option<&str>) -> Option<AskedHandset> {
    let h = h.map(str::trim).filter(|h| !h.is_empty())?;
    let known = v.hub.store.handsets().unwrap_or_default();
    let found = known
        .iter()
        .find(|x| x.id == h || x.name.eq_ignore_ascii_case(h));
    let id = found.map_or(h, |x| x.id.as_str()).to_owned();
    let name = found.map_or(h.to_owned(), |x| x.name.clone());
    let key = format!("handset:{id}");
    Some(AskedHandset { id, name, key })
}

/// A dispatch line's conversation asked by its driver's key; none for none asked.
pub(super) fn conversation_of(c: Option<&str>) -> Option<String> {
    c.map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
}

impl Filter {
    /// Whether a recording is one of those asked for; `Err`: why the filters are refused.
    fn takes(&self, v: &Voice) -> Result<impl Fn(&Transmission) -> bool + use<>, String> {
        let channel = channel_id(v, self.channel.as_deref())?;
        let handset = handset_of(v, self.handset.as_deref());
        let from = self.from_id.clone().filter(|f| !f.is_empty());
        let conversation = conversation_of(self.conversation.as_deref());
        Ok(move |t: &Transmission| {
            channel.is_none_or(|c| t.channel == Some(c))
                && from.as_deref().is_none_or(|f| t.from_key() == f)
                && (conversation.is_none() || t.conversation == conversation)
                && handset.as_ref().is_none_or(|h| {
                    h.sent(
                        t.handset_id.as_deref(),
                        t.handset.as_deref(),
                        t.from_id.as_deref(),
                    )
                })
        })
    }
}

/// The query as the store picks it, and the filter asked in its scan; `Err`: why it is
/// refused.
pub(super) fn pick_of(
    v: &Voice,
    q: &ListQuery,
) -> Result<(Pick, impl Fn(&Transmission) -> bool), String> {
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
    let takes = q.filter.takes(v)?;
    let protected = yes(q.protected.as_deref(), "protected")?;
    let keep = move |t: &Transmission| (!protected || t.protected) && takes(t);
    Ok((pick, keep))
}

/// A transmission as listed: its record, `duration_ms`, the languages of its `transcripts`
/// and its sound's `bytes`: its file's while that is on disk, else its object's in the
/// bucket (as its entry says), else none. Where that object was put is `place`, none with an
/// `object` whose place was never noted. Its waveform only when asked (`peaks`).
pub(super) fn entry(v: &Voice, t: &Transmission, peaks: bool) -> Value {
    let mut e = json!(t);
    if !peaks && let Some(o) = e.as_object_mut() {
        o.remove("peaks");
    }
    // (Always there: none for silence, or not worked out yet.)
    e["loudness_db"] = json!(t.loudness_db);
    e["duration_ms"] = json!((t.end_ms - t.start_ms).max(0));
    // (Always there: none outside a dispatch line, and for an announcement in one.)
    e["conversation"] = json!(t.conversation);
    e["conversation_name"] = json!(t.conversation_name);
    // (Always there: none while its sound is on this machine, or never noted.)
    e["place"] = json!(t.place);
    // (Always there: none made yet.)
    e["transcripts"] = json!(t.transcripts);
    match std::fs::metadata(crate::record::path(&v.hub.dir, t.id)) {
        Ok(m) => e["bytes"] = json!(m.len()),
        Err(_) => {
            if let Some(b) = t.object_bytes.filter(|_| t.object.is_some()) {
                e["bytes"] = json!(b);
            }
        }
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
    if let Err(e) = admin(&v, &headers).await {
        return e;
    }
    // (The store's scan off the runtime that carries everyone's sound.)
    let r = tokio::task::spawn_blocking(move || {
        let peaks = yes(q.peaks.as_deref(), "peaks").map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let (pick, keep) = pick_of(&v, &q).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let store = &v.hub.store;
        let list = if peaks {
            store.transmissions_with_peaks(&pick, keep)
        } else {
            store.transmissions(&pick, keep)
        };
        let list = list.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok::<_, (StatusCode, String)>(list.iter().map(|t| entry(&v, t, peaks)).collect::<Vec<_>>())
    })
    .await;
    match r {
        Ok(Ok(list)) => axum::Json(json!(list)).into_response(),
        Ok(Err((status, e))) => err(status, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `DELETE BASE/api/recordings/{id}`: its index entry and its file gone, audited; its
/// object in the bucket removed too (tried again until the bucket confirms it). 409 while
/// it is protected.
pub(super) async fn remove(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers).await {
        Ok(u) => u,
        Err(e) => return e,
    };
    let hub = v.hub.clone();
    let gone = tokio::task::spawn_blocking(move || hub.store.remove_unprotected(id))
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)));
    match gone {
        Ok(Removal::Protected) => {
            return err(
                StatusCode::CONFLICT,
                "the recording is protected: unprotect it first",
            );
        }
        Ok(Removal::Gone(t)) => {
            // (Marked in the store with the entry's removal: until it is gone from where it
            // was put, it waits.)
            if let (Some(at), Some(c)) = (t.clip(), v.hub.clips()) {
                c.delete(at);
            }
        }
        Ok(Removal::Missing) => {}
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    // (Its transcripts went with its entry; one being made is of no use now.)
    v.hub.transcripts.cancel(|c| *c == id, None);
    crate::record::remove(&v.hub.dir, id);
    v.hub
        .host
        .audit(&who.name, "voice.recording.remove", json!({"id": id}));
    axum::Json(json!({})).into_response()
}

/// `POST BASE/api/recordings/{id}/protect` (`on`) and `DELETE` (off): kept whatever the
/// retention and not removed while protected; who did it and when kept with it, audited.
/// The entry as it is now; 404 for none.
async fn set_protected(v: Voice, headers: HeaderMap, id: u64, on: bool) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers).await {
        Ok(u) => u,
        Err(e) => return e,
    };
    let (hub, name) = (v.hub.clone(), who.name.clone());
    let r = tokio::task::spawn_blocking(move || {
        let by = on.then(|| (name.as_str(), crate::hub::now_ms()));
        hub.store.set_protected(id, by)
    })
    .await
    .unwrap_or_else(|e| Err(io::Error::other(e)));
    match r {
        Ok(Some(t)) => {
            let action = if on {
                "voice.recording.protect"
            } else {
                "voice.recording.unprotect"
            };
            v.hub.host.audit(&who.name, action, json!({"id": id}));
            axum::Json(entry(&v, &t, false)).into_response()
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "no such recording"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub(super) async fn protect(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    set_protected(v, headers, id, true).await
}

pub(super) async fn unprotect(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    set_protected(v, headers, id, false).await
}

/// `POST BASE/api/recordings/{id}/listened`'s body.
#[derive(Deserialize)]
pub(super) struct ListenedBody {
    /// Who listened, as the site's program names them.
    who: String,
    /// How much of it was played, ms.
    ms: Option<u64>,
}

/// The longest name a listen is kept under.
const LISTENER_MAX: usize = 200;

/// `POST BASE/api/recordings/{id}/listened`: the site's program says who listened to a
/// recording (now): kept for the site's `listened_keep_days`, after the recording too.
/// The record kept; 404 for a recording there is none of.
pub(super) async fn listened_add(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    axum::Json(b): axum::Json<ListenedBody>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    if let Err(e) = admin(&v, &headers).await {
        return e;
    }
    let who: String = b.who.trim().chars().filter(|c| !c.is_control()).collect();
    if who.is_empty() || who.chars().count() > LISTENER_MAX {
        return bad(format!("who: a name of 1 to {LISTENER_MAX} characters"));
    }
    let hub = v.hub.clone();
    let r = tokio::task::spawn_blocking(move || {
        if hub.store.transmission(id)?.is_none() {
            return Ok(None);
        }
        hub.store
            .add_listened(id, &who, crate::hub::now_ms(), b.ms)
            .map(Some)
    })
    .await
    .unwrap_or_else(|e| Err(io::Error::other(e)));
    match r {
        Ok(Some(l)) => axum::Json(json!(l)).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such recording"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `GET BASE/api/recordings/listened`'s filters, all optional.
#[derive(Deserialize)]
pub(super) struct ListenedQuery {
    id: Option<u64>,
    who: Option<String>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    /// At most this many ([`LIST_DEFAULT`], at most [`LIST_MAX`]).
    limit: Option<usize>,
    /// Only records numbered below this (paging back: the last one's `seq`).
    before: Option<u64>,
}

/// `GET BASE/api/recordings/listened`: who listened to what, newest first.
pub(super) async fn listened_list(
    State(v): State<Voice>,
    headers: HeaderMap,
    Query(q): Query<ListenedQuery>,
) -> Response {
    if let Err(e) = admin(&v, &headers).await {
        return e;
    }
    let pick = ListenedPick {
        id: q.id,
        who: q.who.map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()),
        since_ms: q.since_ms,
        until_ms: q.until_ms,
        before: q.before,
        limit: q.limit.unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX),
    };
    let hub = v.hub.clone();
    match tokio::task::spawn_blocking(move || hub.store.listened(&pick)).await {
        Ok(Ok(list)) => axum::Json(json!(list)).into_response(),
        Ok(Err(e)) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST BASE/api/recordings/{id}/analyse`: its waveform and loudness made now from its
/// sound (a recording from before they were made, or one the thread that makes them
/// missed) and kept; the entry with its `peaks`. 404 for no such recording or sound; 502
/// when the bucket can't be read; 501 on a server built without Opus.
pub(super) async fn analyse(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    if let Err(e) = admin(&v, &headers).await {
        return e;
    }
    analyse_now(v, id).await
}

#[cfg(feature = "opus")]
async fn analyse_now(v: Voice, id: u64) -> Response {
    let hub = v.hub.clone();
    let r = tokio::task::spawn_blocking(move || crate::analyse::analyse_and_keep(&hub, id))
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)));
    match r {
        Ok(Some(t)) => axum::Json(entry(&v, &t, true)).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such recording"),
        Err(e) if crate::clips::not_found(&e) => err(StatusCode::NOT_FOUND, e),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            err(StatusCode::NOT_FOUND, "its sound is gone")
        }
        Err(e) => err(StatusCode::BAD_GATEWAY, format!("its sound: {e}")),
    }
}

/// Without Opus nothing is decoded.
#[cfg(not(feature = "opus"))]
async fn analyse_now(_v: Voice, _id: u64) -> Response {
    no_opus()
}

/// The answer of a call that decodes sound on a server built without Opus.
#[cfg(not(feature = "opus"))]
fn no_opus() -> Response {
    err(
        StatusCode::NOT_IMPLEMENTED,
        "this server decodes no sound (built without Opus)",
    )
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
/// read (never held whole) from its file; once sent to the site's bucket, read from where it
/// was put (the object is that Ogg Opus file). The whole file each time: no `Range`. 404 for a
/// recording not listed, whose sound is gone, or whose place isn't known or listed now; 502
/// when that place can't be read.
pub(super) async fn sound(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Query(q): Query<SoundQuery>,
) -> Response {
    if let Err(e) = admin(&v, &headers).await {
        return e;
    }
    let format = match q.format.as_deref() {
        None | Some("ogg") => Format::Ogg,
        Some("raw") => Format::Raw,
        Some(_) => return bad("format: ogg or raw"),
    };
    let hub = v.hub.clone();
    let opened = tokio::task::spawn_blocking(move || {
        let Some(t) = hub.store.transmission(id)? else {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        };
        hub.sound_of(&t)
    })
    .await
    .unwrap_or_else(|e| Err(io::Error::other(e)));
    let frames = match opened {
        Ok(Sound::Disk(f)) => f,
        Ok(Sound::Bucket(at)) => return from_bucket(&v, id, &at, format).await,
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
    sound_answer(format, id, body)
}

/// A recording's sound from its object, where that was put: the Ogg Opus file as it is,
/// or its packets read out of it.
async fn from_bucket(v: &Voice, id: u64, at: &ClipAt, format: Format) -> Response {
    let Some(c) = v.hub.clips() else {
        return err(StatusCode::NOT_FOUND, crate::clips::not_open(at));
    };
    let file = match c.fetch(id, at).await {
        Ok(f) => f,
        Err(e) if crate::clips::not_found(&e) => return err(StatusCode::NOT_FOUND, e),
        Err(e) => return err(StatusCode::BAD_GATEWAY, e),
    };
    let body = match format {
        Format::Ogg => file,
        Format::Raw => match crate::ogg::packets(&file) {
            Ok(packets) => {
                let mut out = Vec::with_capacity(file.len());
                for p in packets {
                    out.extend_from_slice(&(p.len() as u16).to_le_bytes());
                    out.extend_from_slice(&p);
                }
                out
            }
            Err(e) => {
                return err(
                    StatusCode::BAD_GATEWAY,
                    format!("the bucket's copy of recording {id}: {e}"),
                );
            }
        },
    };
    sound_answer(format, id, Body::from(body))
}

/// A sound answer: its type and file name as `format` says, never cached.
fn sound_answer(format: Format, id: u64, body: Body) -> Response {
    let (ctype, name) = match format {
        Format::Ogg => (crate::clips::CONTENT_TYPE, format!("voice-{id}.opus")),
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
    let (mut w, head) = crate::ogg::writer(id as u32, channels, &[]);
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

/// `POST BASE/api/recordings/export`'s body.
#[derive(Deserialize)]
#[cfg_attr(not(feature = "opus"), allow(dead_code))]
pub(super) struct ExportBody {
    /// The recordings by their ids, in place of a range and its filters.
    ids: Option<Vec<u64>>,
    /// The talks that started from `since_ms` until before `until_ms`.
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    /// (No channel: every channel's and every call's.)
    #[serde(flatten)]
    filter: Filter<Value>,
    /// `wav` (the default) or `opus`.
    format: Option<String>,
    /// `real` (the default: the time between talks kept) or `packed`.
    mode: Option<String>,
    /// Each talk brought toward the site's loudness target (the default), or each as it is.
    level_match: Option<bool>,
    /// `packed`: each gap longer than this (ms) shortened to it.
    packed_gap_ms: Option<u64>,
}

/// The recordings an export is asked for.
#[cfg(feature = "opus")]
#[derive(Debug, PartialEq)]
enum Wanted {
    /// By their ids, each once.
    Ids(Vec<u64>),
    /// Those of a time range (since, until).
    Range(i64, i64),
}

#[cfg(feature = "opus")]
impl ExportBody {
    /// What it asks for, `most` ids at most; `Err`: why it is refused.
    fn wanted(&self, most: usize) -> Result<Wanted, String> {
        let Some(ids) = &self.ids else {
            return match (self.since_ms, self.until_ms) {
                (Some(since), Some(until)) if until > since => Ok(Wanted::Range(since, until)),
                (Some(_), Some(_)) => Err("until_ms: after since_ms".into()),
                _ => Err("ids, or a time range: since_ms and until_ms".into()),
            };
        };
        if self.since_ms.is_some() || self.until_ms.is_some() {
            return Err("ids or a time range (since_ms, until_ms), not both".into());
        }
        if self.filter.any() {
            return Err(
                "channel, from_id, handset and conversation go with a time range, not with ids"
                    .into(),
            );
        }
        if ids.is_empty() || ids.len() > most {
            return Err(format!("ids: 1 to {most} recordings"));
        }
        let mut seen = std::collections::HashSet::new();
        Ok(Wanted::Ids(
            ids.iter().copied().filter(|id| seen.insert(*id)).collect(),
        ))
    }
}

/// The ids no recording has, for the message: the first few of them, and how many more.
#[cfg(feature = "opus")]
fn no_such(ids: &[u64]) -> String {
    let (named, more) = ids.split_at(ids.len().min(UNKNOWN_NAMED));
    let named: Vec<String> = named.iter().map(u64::to_string).collect();
    let mut out = format!("no such recording: {}", named.join(", "));
    if !more.is_empty() {
        out += &format!(" and {} more", more.len());
    }
    out
}

/// Ids of unknown recordings a refusal names at most.
#[cfg(feature = "opus")]
const UNKNOWN_NAMED: usize = 5;
/// Ids an export's audit record lists at most (`ids_more` counts the rest).
#[cfg(feature = "opus")]
const AUDIT_IDS_MAX: usize = 100;
/// Talks one export takes at most.
#[cfg(feature = "opus")]
const EXPORT_CLIPS_MAX: usize = 100_000;
/// A packed export's gap between talks: by default, and at most.
#[cfg(feature = "opus")]
const PACKED_GAP_DEFAULT: u64 = 250;
#[cfg(feature = "opus")]
const PACKED_GAP_MAX: u64 = 60_000;

/// `POST BASE/api/recordings/export`: the talks of a time range (one channel's, talker's
/// or handset's, when asked), or the recordings named by `ids`
/// ([`crate::VoiceConfig::export_max_ids`] at most), as one WAV or Ogg Opus file, a
/// chapter for each talk, audited. 400 for an ask that doesn't hold; 404 when no talk is
/// in it, or an id is no recording's; 413 for a range or a sound longer than the server
/// makes at once ([`crate::VoiceConfig::export_max_range`],
/// [`crate::VoiceConfig::export_max_sound`]); 429 (`busy`) while another export is
/// being made; 501
/// on a server built without Opus.
pub(super) async fn export(
    State(v): State<Voice>,
    headers: HeaderMap,
    axum::Json(b): axum::Json<ExportBody>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers).await {
        Ok(u) => u,
        Err(e) => return e,
    };
    export_now(v, who.name, b).await
}

#[cfg(not(feature = "opus"))]
async fn export_now(_v: Voice, _who: String, _b: ExportBody) -> Response {
    no_opus()
}

/// A length as the limits' messages give it: hours, minutes or seconds.
#[cfg(feature = "opus")]
fn span(d: std::time::Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 && s.is_multiple_of(3600) {
        format!("{} h", s / 3600)
    } else if s >= 60 && s.is_multiple_of(60) {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

/// A talk's chapter name: who talked, and the channel (as it is called now; in a dispatch
/// line with the driver a dispatcher answered) or the people it went to.
#[cfg(feature = "opus")]
fn chapter_name(t: &Transmission, channels: &std::collections::BTreeMap<u32, String>) -> String {
    let place = match t.channel {
        Some(c) => channels
            .get(&c)
            .cloned()
            .unwrap_or_else(|| format!("channel {c}")),
        None if !t.to.is_empty() => format!("to {}", t.to.join(", ")),
        None => "direct".to_owned(),
    };
    // (In a dispatch line: whom the dispatcher answered.)
    match (&t.conversation, &t.conversation_name) {
        (Some(key), Some(name)) if t.from_key() != key => {
            format!("{} · {place} to {name}", t.from)
        }
        _ => format!("{} · {place}", t.from),
    }
}

/// The export's file while it is sent: removed once dropped (sent, the client gone, or an
/// error).
#[cfg(feature = "opus")]
struct TempFile(std::path::PathBuf);

#[cfg(feature = "opus")]
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Set once dropped: an export whose client is gone (its request dropped) stops there.
#[cfg(feature = "opus")]
struct StopOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

#[cfg(feature = "opus")]
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(feature = "opus")]
async fn export_now(v: Voice, who: String, b: ExportBody) -> Response {
    use crate::export::{self as ex, Format, Levels, Mode};
    let format = match Format::parse(b.format.as_deref().unwrap_or("wav")) {
        Some(f) => f,
        None => return bad("format: wav or opus"),
    };
    let mode = match b.mode.as_deref().unwrap_or("real") {
        "real" => Mode::Real,
        "packed" => Mode::Packed,
        _ => return bad("mode: real or packed"),
    };
    let gap = b.packed_gap_ms.unwrap_or(PACKED_GAP_DEFAULT);
    if gap > PACKED_GAP_MAX {
        return bad(format!("packed_gap_ms: 0 to {PACKED_GAP_MAX}"));
    }
    let wanted = match b.wanted(v.cfg.export_max_ids) {
        Ok(w) => w,
        Err(e) => return bad(e),
    };
    let range_most = v.cfg.export_max_range;
    if let Wanted::Range(since, until) = wanted
        && u128::from(until.abs_diff(since)) > range_most.as_millis()
    {
        return err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "the range is longer than this server exports at once ({}): ask for a shorter one",
                span(range_most)
            ),
        );
    }
    let filter = match b.filter.in_text() {
        Ok(f) => f,
        Err(e) => return bad(e),
    };
    let Some(slot) = v.hub.export_slot() else {
        return refused(
            StatusCode::TOO_MANY_REQUESTS,
            Code::Busy,
            "an export is being made: try again once it is done",
        );
    };
    let s = v.hub.settings();
    let levels = Levels {
        level_match: b.level_match.unwrap_or(true),
        target_db: s.export_target_db as f32,
        range_db: s.export_range_db as f32,
        ceiling_db: s.export_ceiling_db as f32,
    };
    // (Recordings named by their ids are all taken, two of one talk too.)
    let one_copy = filter.channel.is_none() && matches!(wanted, Wanted::Range(..));
    let audit_ids = match &wanted {
        Wanted::Ids(ids) => Some((
            ids[..ids.len().min(AUDIT_IDS_MAX)].to_vec(),
            ids.len().saturating_sub(AUDIT_IDS_MAX),
        )),
        Wanted::Range(..) => None,
    };
    let q = ListQuery {
        since_ms: b.since_ms,
        until_ms: b.until_ms,
        filter,
        ..ListQuery::default()
    };
    let sound_most = v.cfg.export_max_sound;
    let most_samples = sound_most.as_millis() as u64 * u64::from(crate::analyse::RATE / 1000);
    let v2 = v.clone();
    // (Listed, decoded, mixed and written off the runtime that carries everyone's sound;
    // the slot and the file come back with the answer. The client gone first, this future
    // is dropped: the making stops, and the slot and the file go with it.)
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _gone = StopOnDrop(stop.clone());
    let made = tokio::task::spawn_blocking(move || -> Result<_, (StatusCode, String)> {
        let fail = |status: StatusCode, e: String| (status, e);
        let five = |e: io::Error| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        let (clips, (from, until), shorter) = match &wanted {
            Wanted::Range(since, until) => {
                let (mut pick, keep) =
                    pick_of(&v2, &q).map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
                pick.limit = EXPORT_CLIPS_MAX;
                pick.newest_first = false;
                let clips = v2.hub.store.transmissions(&pick, keep).map_err(five)?;
                if clips.is_empty() {
                    return Err(fail(
                        StatusCode::NOT_FOUND,
                        "no recordings in that range".into(),
                    ));
                }
                (
                    clips,
                    (*since, *until),
                    "a shorter range, one channel, or packed",
                )
            }
            Wanted::Ids(ids) => {
                let (mut clips, mut unknown) = (Vec::with_capacity(ids.len()), Vec::new());
                for &id in ids {
                    match v2.hub.store.transmission(id).map_err(five)? {
                        Some(t) => clips.push(t),
                        None => unknown.push(id),
                    }
                }
                if !unknown.is_empty() {
                    return Err(fail(StatusCode::NOT_FOUND, no_such(&unknown)));
                }
                let ends = ex::ends(&clips).unwrap_or_default();
                (clips, ends, "fewer recordings, or packed")
            }
        };
        let names: std::collections::BTreeMap<u32, String> = v2
            .hub
            .channels()
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        let plan = ex::plan(clips, mode, gap, &levels, one_copy, |t| {
            chapter_name(t, &names)
        });
        if plan.samples > most_samples {
            return Err(fail(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "the sound would be longer than this server exports at once ({}): ask for {shorter}",
                    span(sound_most)
                ),
            ));
        }
        let tmp = TempFile(
            v2.hub
                .dir
                .join(format!("export-{}.tmp", crate::hub::now_ms())),
        );
        let most = most_samples + u64::from(crate::analyse::RATE);
        let done = ex::write(&v2.hub, &plan, format, &levels, most, &tmp.0, &stop)
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let file = std::fs::File::open(&tmp.0)
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok((tmp, file, done, slot, ex::file_name(from, until, format)))
    })
    .await;
    let (tmp, file, done, slot, name) = match made {
        Ok(Ok(x)) => x,
        Ok(Err((status, e))) => return err(status, e),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let bytes = file.metadata().map(|m| m.len()).ok();
    let ms = done.samples / u64::from(crate::analyse::RATE / 1000);
    let mode_name = match mode {
        Mode::Real => "real",
        Mode::Packed => "packed",
    };
    let mut detail = json!({
        "since_ms": b.since_ms, "until_ms": b.until_ms, "channel": b.filter.channel,
        "from_id": b.filter.from_id, "handset": b.filter.handset,
        "conversation": b.filter.conversation, "format": format.extension(), "mode": mode_name,
        "clips": done.clips, "missing": done.missing, "duration_ms": ms,
    });
    if let Some((ids, more)) = audit_ids {
        detail["ids"] = json!(ids);
        detail["ids_more"] = json!(more);
    }
    v.hub.host.audit(&who, "voice.recording.export", detail);
    let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(AHEAD);
    tokio::task::spawn_blocking(move || send_file(file, tmp, slot, &tx));
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|c| (c, rx))
    }));
    let mut r = (
        [
            (header::CONTENT_TYPE, format.content_type().to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        body,
    )
        .into_response();
    let h = r.headers_mut();
    if let Some(n) = bytes {
        h.insert(header::CONTENT_LENGTH, n.into());
    }
    h.insert("x-voice-export-clips", done.clips.into());
    h.insert("x-voice-export-missing", done.missing.into());
    h.insert("x-voice-export-duration-ms", ms.into());
    r
}

/// Sends the export's file in chunks of [`CHUNK`] until its end or the client is gone,
/// then removes it and lets the next export start (on a blocking thread).
#[cfg(feature = "opus")]
fn send_file(
    mut file: std::fs::File,
    tmp: TempFile,
    slot: crate::hub::ExportSlot,
    tx: &tokio::sync::mpsc::Sender<io::Result<Bytes>>,
) {
    use std::io::Read;
    loop {
        let mut buf = vec![0u8; CHUNK];
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                buf.truncate(n);
                if tx.blocking_send(Ok(Bytes::from(buf))).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
                break;
            }
        }
    }
    // (Closed before it is removed: a file still open can't be removed everywhere.)
    drop(file);
    drop(tmp);
    drop(slot);
}

#[cfg(all(test, feature = "opus"))]
mod tests {
    use super::*;

    fn wanted(body: Value, most: usize) -> Result<Wanted, String> {
        serde_json::from_value::<ExportBody>(body)
            .unwrap()
            .wanted(most)
    }

    /// Ids or a range, one of them; no filters with ids; each id once.
    #[test]
    fn an_export_is_of_ids_or_a_range() {
        assert_eq!(
            wanted(json!({"since_ms": 1, "until_ms": 5}), 3),
            Ok(Wanted::Range(1, 5))
        );
        assert_eq!(
            wanted(json!({"ids": [7, 3, 7], "channel": null, "handset": ""}), 3),
            Ok(Wanted::Ids(vec![7, 3]))
        );
        for (body, why) in [
            (json!({}), "ids, or a time range"),
            (json!({"since_ms": 1}), "ids, or a time range"),
            (json!({"since_ms": 5, "until_ms": 5}), "after since_ms"),
            (json!({"ids": [1], "since_ms": 1}), "not both"),
            (json!({"ids": [1], "until_ms": 1}), "not both"),
            (json!({"ids": []}), "1 to 3"),
            (json!({"ids": [1, 2, 3, 4]}), "1 to 3"),
            (json!({"ids": [1], "channel": 2}), "not with ids"),
            (json!({"ids": [1], "from_id": "ann"}), "not with ids"),
            (json!({"ids": [1], "handset": "Truck 3"}), "not with ids"),
            (
                json!({"ids": [1], "conversation": "driver:7"}),
                "not with ids",
            ),
        ] {
            let e = wanted(body.clone(), 3).unwrap_err();
            assert!(e.contains(why), "{body}: {e}");
        }
    }

    /// A dispatcher's answer in a dispatch line is named with the driver it went to.
    #[test]
    fn a_dispatch_lines_chapters_name_the_driver() {
        let names = std::collections::BTreeMap::from([(4, "Dispatch".to_owned())]);
        let mut t = Transmission {
            channel: Some(4),
            from: "Dan".into(),
            from_id: Some("driver:7".into()),
            conversation: Some("driver:7".into()),
            conversation_name: Some("Dan".into()),
            ..Transmission::default()
        };
        assert_eq!(chapter_name(&t, &names), "Dan · Dispatch");
        t.from = "bob".into();
        t.from_id = None;
        assert_eq!(chapter_name(&t, &names), "bob · Dispatch to Dan");
        t.conversation = None;
        t.conversation_name = None;
        assert_eq!(chapter_name(&t, &names), "bob · Dispatch");
    }

    /// A few of the unknown ids are named, the rest counted.
    #[test]
    fn unknown_ids_are_named() {
        assert_eq!(no_such(&[4, 9]), "no such recording: 4, 9");
        assert_eq!(
            no_such(&[1, 2, 3, 4, 5, 6, 7]),
            "no such recording: 1, 2, 3, 4, 5 and 2 more"
        );
    }
}
