//! Recordings' transcripts over HTTP (§V.7, §V.10): one asked for (made once, kept, given
//! at once after), a range's asked for in one call, the jobs and their progress, a job
//! cancelled, a transcript removed, and a search of the text of those kept. Administrators
//! and the site's program only.
//!
//! Making one needs the host's transcriber (and a server built with Opus, to decode the
//! sound): without, those calls answer 501 and say why. Reading, searching and removing
//! those kept need neither.

use super::recordings::{LIST_MAX, ListQuery, entry, pick_of, yes};
use super::{admin, asked_here, bad, body_of, err, not_here};
use crate::Voice;
use crate::model::{model_name_form, transcript_language_form};
use crate::store::Transmission;
use crate::transcripts::{
    NO_TRANSCRIBER, TextMatch, Transcriber, Transcript, TranscriptJob, bulk_room,
};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// The longest text searched for, in characters.
pub const SEARCH_TEXT_MAX: usize = 200;
/// Recordings a search gives when no `limit` is asked.
pub const SEARCH_DEFAULT: usize = 50;

/// The host's transcriber, or the answer of a server that makes no transcripts.
#[allow(clippy::result_large_err)]
fn transcriber(v: &Voice) -> Result<Arc<dyn Transcriber>, Response> {
    if cfg!(not(feature = "opus")) {
        return Err(err(
            StatusCode::NOT_IMPLEMENTED,
            "this server decodes no sound (built without Opus): it makes no transcripts",
        ));
    }
    v.hub
        .transcripts
        .get()
        .ok_or_else(|| err(StatusCode::NOT_IMPLEMENTED, NO_TRANSCRIBER))
}

/// The language and model asked (none: the site's `transcript_language` and
/// `transcript_model`), as their forms go; whether the host has them is the transcriber's
/// to say.
fn asked(
    v: &Voice,
    language: Option<&str>,
    model: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let s = v.hub.settings();
    let language = language
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map_or(s.transcript_language, |l| l.to_ascii_lowercase());
    if !transcript_language_form(&language) {
        return Err("language: auto, or a language's code (en, es, …)".into());
    }
    let model = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .or_else(|| Some(s.transcript_model).filter(|m| !m.is_empty()));
    if let Some(m) = &model
        && !model_name_form(m)
    {
        return Err("model: a model's name (base.en, small, …)".into());
    }
    Ok((language, model))
}

/// A recording's transcript in `language` kept, if there is one: for `auto`, the one in
/// its first language kept (whatever it was heard in).
fn kept(v: &Voice, t: &Transmission, language: &str) -> std::io::Result<Option<Transcript>> {
    if language == "auto" {
        return match t.transcripts.first() {
            Some(l) => v.hub.store.transcript(t.id, l),
            None => Ok(None),
        };
    }
    v.hub.store.transcript(t.id, language)
}

/// What a request for one recording's transcript comes to.
enum Made {
    Kept(Transcript),
    /// Queued now.
    Queued(TranscriptJob),
    /// Under way (or waiting) already.
    Job(TranscriptJob),
    NoRecording,
    Full(usize),
}

fn answer(id: u64, m: Made) -> Response {
    match m {
        Made::Kept(t) => axum::Json(json!({"id": id, "transcript": t})).into_response(),
        Made::Queued(j) | Made::Job(j) => (
            StatusCode::ACCEPTED,
            axum::Json(json!({"id": id, "job": j})),
        )
            .into_response(),
        Made::NoRecording => err(StatusCode::NOT_FOUND, "no such recording"),
        Made::Full(n) => err(
            StatusCode::TOO_MANY_REQUESTS,
            format!("the transcript queue is full ({n} jobs): ask again once some have ended"),
        ),
    }
}

/// `POST BASE/api/recordings/{id}/transcript`'s body, all optional.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct MakeBody {
    /// `en`, `es`, … or `auto` (the site's `transcript_language`).
    language: Option<String>,
    /// One of the host's models (the site's `transcript_model`, else the host's choice).
    model: Option<String>,
    /// Made again even when one is kept in its language.
    #[serde(default)]
    again: bool,
}

/// `POST BASE/api/recordings/{id}/transcript`: its transcript in the language asked, kept
/// (200, at once) or being made (202 with its job; one under way already is given, not
/// started twice), audited. It goes before those of calls for many, and moves up a job of
/// one still waiting. 400 for a language or model the host's transcriber hasn't
/// (the reason lists those it has), 404 for no such recording, 429 with the queue full,
/// 501 without a transcriber.
pub(super) async fn make(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: Bytes,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let b: MakeBody = match body_of(&body) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let t = match transcriber(&v) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let (language, model) = match asked(&v, b.language.as_deref(), b.model.as_deref()) {
        Ok(x) => x,
        Err(e) => return bad(e),
    };
    let (v2, name) = (v.clone(), who.name.clone());
    // (The models' folder and the store off the runtime that carries everyone's sound.)
    let r = tokio::task::spawn_blocking(move || -> Result<Made, (StatusCode, String)> {
        let (language, model) = t
            .resolve(&language, model.as_deref())
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        one(&v2, id, &language, &model, b.again, &name, true)
    })
    .await
    .unwrap_or_else(|e| Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())));
    match r {
        Ok(m) => {
            if let Made::Queued(j) = &m {
                v.hub.host.audit(
                    &who.name,
                    "voice.recording.transcript",
                    json!({"id": id, "language": j.language, "model": j.model, "job": j.job}),
                );
            }
            answer(id, m)
        }
        Err((status, e)) => err(status, e),
    }
}

/// One recording's transcript asked for (resolved): kept, the job under way, or a job
/// queued (and handed over when there is room). Asked by itself (`single`) it goes before
/// those of calls for many, which leave it room in the queue. On a thread that may wait.
fn one(
    v: &Voice,
    id: u64,
    language: &str,
    model: &str,
    again: bool,
    by: &str,
    single: bool,
) -> Result<Made, (StatusCode, String)> {
    let five = |e: std::io::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let Some(rec) = v.hub.store.transmission(id).map_err(five)? else {
        return Ok(Made::NoRecording);
    };
    let jobs = &v.hub.transcripts;
    if !again && let Some(t) = kept(v, &rec, language).map_err(five)? {
        return Ok(Made::Kept(t));
    }
    let under_way = if single {
        jobs.move_up(id, language)
    } else {
        jobs.active(id, Some(language))
    };
    if let Some(j) = under_way {
        return Ok(Made::Job(j));
    }
    let queue = v.hub.settings().transcript_queue as usize;
    let most = if single { queue } else { bulk_room(queue) };
    let waiting = jobs.waiting();
    if waiting >= most {
        return Ok(Made::Full(waiting));
    }
    let j = jobs.enqueue(id, language, model, by, single);
    jobs.pump();
    Ok(Made::Queued(jobs.job(j.job).unwrap_or(j)))
}

#[derive(Deserialize, Default)]
pub(super) struct LanguageQuery {
    language: Option<String>,
}

/// `GET BASE/api/recordings/{id}/transcript[?language=]`: its transcript kept in
/// `language` (none: the site's `transcript_language` when kept, else the first kept), or
/// (202) the job making it with its progress and text so far; 404 for neither, saying why
/// the last try failed if it did.
pub(super) async fn get_one(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Query(q): Query<LanguageQuery>,
) -> Response {
    if let Err(e) = admin(&v, &headers) {
        return e;
    }
    let language = q
        .language
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty());
    if let Some(l) = &language
        && !transcript_language_form(l)
    {
        return bad("language: auto, or a language's code (en, es, …)");
    }
    let v2 = v.clone();
    let r = tokio::task::spawn_blocking(move || -> std::io::Result<Result<Made, String>> {
        let Some(rec) = v2.hub.store.transmission(id)? else {
            return Ok(Ok(Made::NoRecording));
        };
        let wanted = match &language {
            Some(l) => Some(l.clone()),
            None => {
                let first = v2.hub.settings().transcript_language;
                Some(first)
                    .filter(|f| rec.transcripts.contains(f))
                    .or_else(|| rec.transcripts.first().cloned())
            }
        };
        if let Some(l) = &wanted
            && let Some(t) = kept(&v2, &rec, l)?
        {
            return Ok(Ok(Made::Kept(t)));
        }
        let jobs = &v2.hub.transcripts;
        if let Some(j) = jobs.active(id, language.as_deref()) {
            return Ok(Ok(Made::Job(j)));
        }
        let why = jobs
            .last_failed(id, language.as_deref())
            .and_then(|j| j.error)
            .map_or_else(
                || "no transcript of it: ask for one (POST)".to_owned(),
                |e| format!("no transcript of it: the last try failed: {e}"),
            );
        Ok(Err(why))
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    match r {
        Ok(Ok(m)) => answer(id, m),
        Ok(Err(why)) => err(StatusCode::NOT_FOUND, why),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `DELETE BASE/api/recordings/{id}/transcript[?language=]`: its transcript in `language`
/// (none: all of them) forgotten and those jobs of it cancelled, audited. The languages
/// removed and the jobs cancelled; 404 for no such recording.
pub(super) async fn remove(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Query(q): Query<LanguageQuery>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let language = q
        .language
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty());
    if let Some(l) = &language
        && !transcript_language_form(l)
    {
        return bad("language: auto, or a language's code (en, es, …)");
    }
    let v2 = v.clone();
    let lang = language.clone();
    let r = tokio::task::spawn_blocking(move || {
        let cancelled = v2.hub.transcripts.cancel_clip(id, lang.as_deref());
        // (`auto` names no language kept: it removes the jobs only.)
        let removed = match lang.as_deref() {
            Some("auto") => v2.hub.store.transmission(id)?.map(|_| Vec::new()),
            l => v2.hub.store.remove_transcripts(id, l)?,
        };
        Ok::<_, std::io::Error>((removed, cancelled))
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    match r {
        Ok((Some(removed), cancelled)) => {
            v.hub.host.audit(
                &who.name,
                "voice.recording.transcript.remove",
                json!({"id": id, "removed": removed, "cancelled": cancelled}),
            );
            axum::Json(json!({"id": id, "removed": removed, "cancelled": cancelled}))
                .into_response()
        }
        Ok((None, _)) => err(StatusCode::NOT_FOUND, "no such recording"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `POST BASE/api/recordings/transcripts`'s body: the recordings by `ids`, or by a time
/// range (`since_ms`, `until_ms`) with the list's filters; the rest as for one.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct BulkBody {
    ids: Option<Vec<u64>>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    channel: Option<String>,
    from_id: Option<String>,
    handset: Option<String>,
    /// One conversation of a dispatch line: its driver's key.
    conversation: Option<String>,
    language: Option<String>,
    model: Option<String>,
    #[serde(default)]
    again: bool,
    /// Recordings queued at most (the site's `transcript_bulk_max`, at most that).
    limit: Option<usize>,
}

/// `POST BASE/api/recordings/transcripts`: transcripts asked for many recordings in one
/// call, audited. By `ids` (at most the site's `transcript_bulk_max`): each queued, kept
/// already, under way already or missing. By a range: those in it with none kept in the
/// language (any kept, for `auto`) and none under way, the newest `limit` of them, queued
/// oldest first; `more` says others are left (ask again once these are queued). They wait
/// behind recordings asked by themselves, and leave those some of the queue
/// ([`bulk_room`]). `full`: that room was taken before all were queued.
pub(super) async fn bulk(State(v): State<Voice>, headers: HeaderMap, body: Bytes) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let b: BulkBody = match body_of(&body) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let t = match transcriber(&v) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let (language, model) = match asked(&v, b.language.as_deref(), b.model.as_deref()) {
        Ok(x) => x,
        Err(e) => return bad(e),
    };
    let most = v.hub.settings().transcript_bulk_max.max(1) as usize;
    match (&b.ids, b.since_ms) {
        (Some(ids), _) if ids.is_empty() || ids.len() > most => {
            return bad(format!(
                "ids: 1 to {most} recordings (the site's transcript_bulk_max)"
            ));
        }
        (Some(_), Some(_)) => return bad("ids or a time range (since_ms), not both"),
        (None, None) => return bad("ids, or a time range: since_ms (and until_ms)"),
        _ => {}
    }
    if b.limit == Some(0) {
        return bad(format!("limit: 1 to {most}"));
    }
    let (v2, name) = (v.clone(), who.name.clone());
    let r = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let (language, model) = t
            .resolve(&language, model.as_deref())
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let five = |e: std::io::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        let (mut queued, mut kept_ids, mut already, mut missing) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut full, mut more) = (false, false);
        let ids: Vec<u64> = match &b.ids {
            Some(ids) => ids.clone(),
            None => {
                let limit = b.limit.unwrap_or(most).min(most);
                let q = ListQuery {
                    since_ms: b.since_ms,
                    until_ms: b.until_ms,
                    channel: b.channel.clone(),
                    from_id: b.from_id.clone(),
                    handset: b.handset.clone(),
                    conversation: b.conversation.clone(),
                    order: Some("asc".into()),
                    ..ListQuery::default()
                };
                let (mut pick, keep) =
                    pick_of(&v2, &q).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
                // (One more than is queued tells whether others are left; past the
                // list's own limit too.)
                pick.limit = limit + 1;
                let jobs = &v2.hub.transcripts;
                let wanted = |r: &Transmission| {
                    keep(r)
                        && (b.again
                            || if language == "auto" {
                                r.transcripts.is_empty()
                            } else {
                                !r.transcripts.contains(&language)
                            })
                        && jobs.active(r.id, Some(&language)).is_none()
                };
                let mut found: Vec<u64> = v2
                    .hub
                    .store
                    .transmissions(&pick, wanted)
                    .map_err(five)?
                    .iter()
                    .map(|r| r.id)
                    .collect();
                if found.len() > limit {
                    more = true;
                    // (Oldest first: the one left out is the oldest.)
                    found.remove(0);
                }
                found
            }
        };
        for id in ids {
            match one(&v2, id, &language, &model, b.again, &name, false)? {
                Made::Kept(_) => kept_ids.push(id),
                Made::Queued(j) => queued.push(j),
                Made::Job(_) => already.push(id),
                Made::NoRecording => missing.push(id),
                Made::Full(_) => {
                    full = true;
                    break;
                }
            }
        }
        Ok(json!({
            "queued": queued,
            "kept": kept_ids,
            "already": already,
            "missing": missing,
            "more": more,
            "full": full,
            "language": language,
            "model": model,
        }))
    })
    .await
    .unwrap_or_else(|e| Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())));
    match r {
        Ok(a) => {
            let n = a["queued"].as_array().map_or(0, Vec::len);
            v.hub.host.audit(
                &who.name,
                "voice.recording.transcripts",
                json!({"queued": n, "language": a["language"], "model": a["model"]}),
            );
            axum::Json(a).into_response()
        }
        Err((status, e)) => err(status, e),
    }
}

/// `GET BASE/api/recordings/transcripts/jobs`: the jobs (those not ended in the order
/// they run, then the last ended, newest first), how many wait or run, the site's limits and
/// defaults, and the models the host has installed. 501 without a transcriber.
pub(super) async fn jobs(State(v): State<Voice>, headers: HeaderMap) -> Response {
    if let Err(e) = admin(&v, &headers) {
        return e;
    }
    let t = match transcriber(&v) {
        Ok(t) => t,
        Err(e) => return e,
    };
    // (The models' folder read off the runtime.)
    let models = tokio::task::spawn_blocking(move || t.models())
        .await
        .unwrap_or_default();
    let s = v.hub.settings();
    let jobs = v.hub.transcripts.list();
    axum::Json(json!({
        "jobs": jobs,
        "waiting": v.hub.transcripts.waiting(),
        "queue": s.transcript_queue,
        "jobs_at_once": s.transcript_jobs,
        "bulk_max": s.transcript_bulk_max,
        "language": s.transcript_language,
        "model": s.transcript_model,
        "models": models,
    }))
    .into_response()
}

/// `DELETE BASE/api/recordings/transcripts/jobs/{job}`: the job stopped (waiting, or under
/// way: its transcriber stops it within a pass), audited; the job as it is now. 404 for no
/// such job, 409 for one ended already.
pub(super) async fn cancel_job(
    State(v): State<Voice>,
    headers: HeaderMap,
    Path(job): Path<u64>,
) -> Response {
    if !asked_here(&headers) {
        return not_here();
    }
    let who = match admin(&v, &headers) {
        Ok(u) => u,
        Err(e) => return e,
    };
    let jobs = &v.hub.transcripts;
    if !jobs.cancel_job(job) {
        return match jobs.job(job) {
            Some(j) => err(
                StatusCode::CONFLICT,
                format!(
                    "the job has ended ({})",
                    json!(j.state).as_str().unwrap_or("")
                ),
            ),
            None => err(StatusCode::NOT_FOUND, "no such job"),
        };
    }
    let j = jobs.job(job);
    v.hub.host.audit(
        &who.name,
        "voice.recording.transcript.cancel",
        json!({"job": job, "id": j.as_ref().map(|j| j.clip)}),
    );
    axum::Json(json!({"job": j})).into_response()
}

/// `GET BASE/api/recordings/search`'s query: `text`, and the list's filters.
#[derive(Deserialize)]
pub(super) struct SearchQuery {
    text: String,
    /// `1`: the text as a whole word (or words) only.
    whole_word: Option<String>,
    /// Only transcripts in this language.
    language: Option<String>,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    channel: Option<String>,
    from_id: Option<String>,
    handset: Option<String>,
    /// One conversation of a dispatch line: its driver's key.
    conversation: Option<String>,
    /// Recordings at most ([`SEARCH_DEFAULT`], at most the list's most).
    limit: Option<usize>,
    before_id: Option<u64>,
    order: Option<String>,
}

/// The segments of `t` that have the text: each that has it, and where it runs over from
/// one segment into the next, both.
fn hits(t: &Transcript, m: &TextMatch) -> Vec<usize> {
    let mut out = Vec::new();
    for (i, s) in t.segments.iter().enumerate() {
        if m.hits(&s.text) {
            out.push(i);
        } else if let Some(n) = t.segments.get(i + 1)
            && !m.hits(&n.text)
            && m.hits(&format!("{} {}", s.text.trim(), n.text.trim()))
        {
            out.extend([i, i + 1]);
        }
    }
    out.dedup();
    out
}

/// `GET BASE/api/recordings/search?text=…`: the recordings whose transcripts have `text`
/// (any case; with `whole_word=1` as whole words), filtered as the list is: for each
/// recording and language, its entry and the segments that have it, with their times in
/// the recording and on the clock (`at_ms`). Newest `limit` recordings, oldest first
/// unless asked otherwise (`order=desc`, or paging with `before_id`).
pub(super) async fn search(
    State(v): State<Voice>,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> Response {
    if let Err(e) = admin(&v, &headers) {
        return e;
    }
    let n = q.text.trim().chars().count();
    if n == 0 || n > SEARCH_TEXT_MAX {
        return bad(format!("text: 1 to {SEARCH_TEXT_MAX} characters"));
    }
    let whole = match yes(q.whole_word.as_deref(), "whole_word") {
        Ok(w) => w,
        Err(e) => return bad(e),
    };
    let Some(m) = TextMatch::new(&q.text, whole) else {
        return bad(format!("text: 1 to {SEARCH_TEXT_MAX} characters"));
    };
    let language = q
        .language
        .as_deref()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty());
    let r = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, (StatusCode, String)> {
        let lq = ListQuery {
            since_ms: q.since_ms,
            until_ms: q.until_ms,
            channel: q.channel,
            from_id: q.from_id,
            handset: q.handset,
            conversation: q.conversation,
            limit: Some(q.limit.unwrap_or(SEARCH_DEFAULT).clamp(1, LIST_MAX)),
            before_id: q.before_id,
            order: q.order,
            ..ListQuery::default()
        };
        let (pick, keep) = pick_of(&v, &lq).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        let found = v
            .hub
            .store
            .search_transcripts(&pick, keep, |t| {
                language.as_deref().is_none_or(|l| t.language == l) && m.hits(&t.text)
            })
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut out = Vec::new();
        for (rec, ts) in found {
            for t in ts {
                let segments: Vec<Value> = hits(&t, &m)
                    .into_iter()
                    .filter_map(|i| t.segments.get(i))
                    .map(|s| {
                        json!({
                            "start_ms": s.start_ms,
                            "end_ms": s.end_ms,
                            "at_ms": rec.start_ms + s.start_ms as i64,
                            "text": s.text,
                        })
                    })
                    .collect();
                out.push(json!({
                    "id": rec.id,
                    "recording": entry(&v, &rec, false),
                    "language": t.language,
                    "model": t.model,
                    "segments": segments,
                }));
            }
        }
        Ok(out)
    })
    .await
    .unwrap_or_else(|e| Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())));
    match r {
        Ok(list) => axum::Json(json!(list)).into_response(),
        Err((status, e)) => err(status, e),
    }
}
