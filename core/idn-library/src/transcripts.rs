//! Transcripts of the library's sound, made on request only (docs/MEDIA-API.md,
//! "Transcripts"): a sound item's, a desk recording's mix, or one of its tracks, each
//! written out with its parts' times. Nothing is ever transcribed by itself: no rule, no
//! scan, no import makes one; a program asks ([`kinds::TRANSCRIBE`]), the library queues
//! the job and hands it to the transcriber its host program gave it ([`Transcriber`]:
//! whisper in a low-priority worker process, `idn_captions::library::for_library` in IDN's
//! hosts), and keeps the result beside its subject, so the next ask is answered at once.
//!
//! - **Where they are kept**: a sound item's in the library's [`crate::META_DIR`]
//!   (`.library/transcripts/ID.LANG.json`), a recording's in its own folder
//!   (`Transcripts/mix.LANG.json`, `Transcripts/track-K.LANG.json`, `K` the track's place
//!   in its manifest as the player numbers it), so they move, go into the trash and come
//!   back with it. One a subject and language; asked `again`, it is made anew and
//!   replaces the one kept.
//! - **Gone with their subject**: an item's go once it leaves the trash for good; a
//!   recording's with its folder. An item whose bytes change (replaced, or another file
//!   put in its place) keeps none: those made of its old sound are no longer given and
//!   are removed at the next tidy. The same for a recording's mix once its sound is
//!   another (a newer mixdown, or the tracks summed in place of one) and a track's once
//!   its files change. A recording's are read from its folder whenever its transcripts'
//!   folder isn't as it was when last read (new here, back from the trash, copied in).
//! - **The jobs**: a bounded queue held by the library ([`TranscriptSettings::queue`]),
//!   [`TranscriptSettings::jobs_at_once`] of them with the transcriber at a time; the same
//!   subject and language asked while one is under way is that job. Their progress and
//!   end are told on the changes feed as `transcript` events; a new or removed transcript
//!   as the item's `changed` (`{"what": "transcripts"}`). Jobs are not kept across a
//!   restart; the transcripts made are.
//! - **The sound**: a recording's mix as a browser's player plays it (its newest
//!   whole-length mixdown in `Exports/`, else its tracks summed) and its tracks, read
//!   a stretch at a time ([`crate::play`]; an archived one's from the bucket by ranged
//!   reads); a sound item's from its WAV or Ogg Opus file (an archived one's from the
//!   bucket). Other formats and video are refused, saying why; so is a recording still
//!   being made or fetched.
//!
//! Without a transcriber nothing is made (the calls that make one say transcripts are not
//! available on this machine); those kept can still be read, searched and removed.

mod jobs;
mod kept;
mod sound;
#[cfg(test)]
mod tests;

pub use jobs::JobState;
pub(crate) use jobs::Transcripts;
pub use kept::{ITEMS_DIR, RECORDING_DIR};

use crate::index::Entry;
use crate::kinds;
use crate::server::{Caller, LibraryServer, refuse_unknown_fields};
use idn_common::sync::LockOk as _;
use jobs::Job;
use kept::{Of, Stamp};
use serde_json::{Value, json};
use std::io;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::Arc;

/// Sound for a transcriber: mono samples at its rate, read a piece at a time.
pub trait Pcm {
    /// Its sample rate.
    fn rate(&self) -> u32;
    /// The next samples into `out`: how many, fewer than asked only at its end (0 there).
    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize>;
}

/// How a job's sound is opened: by the transcriber, on its own thread, when the job's turn
/// comes (an archived item is read from the bucket then).
pub type OpenPcm = Box<dyn FnOnce() -> io::Result<Box<dyn Pcm>> + Send>;

/// A model the host's transcriber has installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriberModel {
    /// Its name (`base.en`, `small`…).
    pub name: String,
    /// It hears English only.
    pub english_only: bool,
}

/// Told how far a job is (0 to 1) and the text so far.
pub type Progress = Box<dyn Fn(f32, &str) + Send + Sync>;

/// What the library asks of a transcriber: one subject's speech written out.
pub struct TranscribeJob {
    /// The language as [`Transcriber::resolve`] gave it (`en`, `es`, … or `auto`).
    pub language: String,
    /// The model as [`Transcriber::resolve`] gave it.
    pub model: String,
    /// Its name in the transcriber's lists (`library:ID`, `library:ID/mix`,
    /// `library:ID/track K`).
    pub label: String,
    /// The sound's length, ms, for the progress.
    pub duration_ms: Option<u64>,
    pub source: OpenPcm,
    /// Told while the job runs (first when it starts): how far through, 0 to 1, and the
    /// text so far (its end).
    pub progress: Progress,
    /// Told once when the job ends: the transcript, or why there is none ([`CANCELLED`]
    /// for a job cancelled). On the transcriber's thread: it writes to the library.
    pub done: Box<dyn FnOnce(Result<Transcript, String>) + Send>,
}

/// The transcriber a host program gives the library
/// ([`LibraryServer::set_transcriber`]): IDN's hosts give whisper's
/// (`idn_captions::library::for_library` of an `idn_captions::Transcriber`, which runs
/// whisper in a worker process at the lowest priority, one job at a time by default).
/// Each call returns at once; jobs run on the transcriber's own threads.
pub trait Transcriber: Send + Sync + 'static {
    /// The models installed now.
    fn models(&self) -> Vec<TranscriberModel>;
    /// The language and model a request for `language` (a code, or `auto`) with `model`
    /// (none: the transcriber's default) would run with, or why it is refused (a language
    /// it doesn't know, a model not installed or that doesn't hear the language): a
    /// refusal says which models are installed.
    fn resolve(&self, language: &str, model: Option<&str>) -> Result<(String, String), String>;
    /// Queues `job`: its number in the transcriber, or why it is refused.
    fn submit(&self, job: TranscribeJob) -> Result<u64, String>;
    /// Stops job `id` (waiting or under way; its `done` is told [`CANCELLED`]). Whether
    /// there was such a job not yet ended.
    fn cancel(&self, id: u64) -> bool;
}

/// What a job cancelled ends with.
pub const CANCELLED: &str = "cancelled";

/// Why nothing is transcribed: the host program gave the library no transcriber.
pub const NO_TRANSCRIBER: &str = "transcripts are not available on this machine: they are made \
     by a host program that installs speech-to-text models and hands the library its transcriber";

/// `language` meaning "whichever is spoken" (the transcriber's own guess).
pub const AUTO: &str = "auto";

/// One part of a transcript: its words and where they are in the sound (ms from its
/// start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// A subject's speech written out, as kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    /// The language it was heard in (`auto` only for one with no speech to tell it by).
    pub language: String,
    /// The model that made it.
    pub model: String,
    /// When it was made (ms since 1970).
    pub made_ms: i64,
    /// The sound's length, ms.
    pub duration_ms: u64,
    /// The whole text, its segments one space apart.
    pub text: String,
    pub segments: Vec<TranscriptSegment>,
}

impl Transcript {
    /// As JSON: `{language, model, made_ms, duration_ms, text, segments: [{start_ms,
    /// end_ms, text}]}`.
    pub fn to_json(&self) -> Value {
        json!({
            "language": self.language,
            "model": self.model,
            "made_ms": self.made_ms,
            "duration_ms": self.duration_ms,
            "text": self.text,
            "segments": self
                .segments
                .iter()
                .map(|s| json!({"start_ms": s.start_ms, "end_ms": s.end_ms, "text": s.text}))
                .collect::<Vec<_>>(),
        })
    }

    /// Read back from [`to_json`](Self::to_json)'s form: `None` when it isn't one.
    pub fn from_json(v: &Value) -> Option<Transcript> {
        Some(Transcript {
            language: v["language"].as_str()?.to_owned(),
            model: v["model"].as_str().unwrap_or("").to_owned(),
            made_ms: v["made_ms"].as_i64().unwrap_or(0),
            duration_ms: v["duration_ms"].as_u64().unwrap_or(0),
            text: v["text"].as_str().unwrap_or("").to_owned(),
            segments: v["segments"]
                .as_array()?
                .iter()
                .filter_map(|s| {
                    Some(TranscriptSegment {
                        start_ms: s["start_ms"].as_u64()?,
                        end_ms: s["end_ms"].as_u64()?,
                        text: s["text"].as_str()?.to_owned(),
                    })
                })
                .collect(),
        })
    }
}

/// [`TranscriptSettings::queue`]'s range.
pub const QUEUE: RangeInclusive<u32> = 1..=10_000;
/// [`TranscriptSettings::jobs_at_once`]'s range.
pub const JOBS_AT_ONCE: RangeInclusive<u32> = 1..=8;
/// [`TranscriptSettings::bulk_max`]'s range.
pub const BULK_MAX: RangeInclusive<u32> = 1..=1_000;
/// The longest text searched for, in characters.
pub const SEARCH_TEXT_MAX: usize = 200;
/// Hits a search gives when no `limit` is asked, and at most.
pub const SEARCH_DEFAULT: usize = 50;
pub const SEARCH_MAX: usize = 500;

/// How the library makes transcripts ([`LibraryServer::set_transcript_settings`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptSettings {
    /// Jobs waiting or under way at most (default 256; [`QUEUE`]): past it a request is
    /// refused until some have ended.
    pub queue: u32,
    /// Jobs handed to the transcriber at once (default 1; [`JOBS_AT_ONCE`]).
    pub jobs_at_once: u32,
    /// Subjects one request asks for at most (default 100; [`BULK_MAX`]).
    pub bulk_max: u32,
    /// The language a request that names none is made in (default `en`): `auto`, or a
    /// language's code (`en`, `es`, …).
    pub language: String,
    /// The model a request that names none is made with; none (the default): the
    /// transcriber's own choice.
    pub model: Option<String>,
}

impl Default for TranscriptSettings {
    fn default() -> TranscriptSettings {
        TranscriptSettings {
            queue: 256,
            jobs_at_once: 1,
            bulk_max: 100,
            language: "en".into(),
            model: None,
        }
    }
}

impl TranscriptSettings {
    /// Why not, when one is out of its range or form.
    pub fn check(&self) -> Result<(), String> {
        fn within(name: &str, v: u32, r: &RangeInclusive<u32>) -> Result<(), String> {
            if r.contains(&v) {
                Ok(())
            } else {
                Err(format!("{name}: {} to {}, not {v}", r.start(), r.end()))
            }
        }
        within("queue", self.queue, &QUEUE)?;
        within("jobs_at_once", self.jobs_at_once, &JOBS_AT_ONCE)?;
        within("bulk_max", self.bulk_max, &BULK_MAX)?;
        if !language_form(&self.language) {
            return Err(LANGUAGE_FORM.into());
        }
        if let Some(m) = &self.model
            && !model_form(m)
        {
            return Err(MODEL_FORM.into());
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({"queue": self.queue, "jobs_at_once": self.jobs_at_once,
            "bulk_max": self.bulk_max, "language": self.language, "model": self.model})
    }
}

const LANGUAGE_FORM: &str = "language: auto, or a language's code (en, es, …)";
const MODEL_FORM: &str = "model: a model's name (base.en, small, …)";

/// Whether `l` is `auto` or a language's code: two or three small letters.
pub fn language_form(l: &str) -> bool {
    l == AUTO || ((2..=3).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_lowercase()))
}

/// Whether `m` is a model's name: 1–40 of `A–Z a–z 0–9 . - _`.
fn model_form(m: &str) -> bool {
    (1..=40).contains(&m.len())
        && m.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// What of a subject is written out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Part {
    /// A sound item.
    Item,
    /// A recording's mix.
    Mix,
    /// A recording's track, by its place in the manifest.
    Track(usize),
}

impl Part {
    /// As a request's `track` gives it (none for an item).
    pub(crate) fn track_json(self) -> Option<Value> {
        match self {
            Part::Item => None,
            Part::Mix => Some(json!("mix")),
            Part::Track(k) => Some(json!(k)),
        }
    }

    /// A request's `track`: `"mix"`, or a track's number (a number or its digits).
    fn of(v: &Value) -> Option<Part> {
        match v {
            Value::String(s) if s == "mix" => Some(Part::Mix),
            Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                s.parse().ok().map(Part::Track)
            }
            Value::Number(n) => n
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .map(Part::Track),
            _ => None,
        }
    }
}

/// What a transcript is of: an item (its own id, not an alias) and its part.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Subject {
    pub(crate) id: String,
    pub(crate) part: Part,
}

impl Subject {
    /// `{"id", "track"?}`.
    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({ "id": self.id });
        if let Some(t) = self.part.track_json() {
            v["track"] = t;
        }
        v
    }

    /// Its name in the transcriber's lists.
    fn label(&self) -> String {
        match self.part {
            Part::Item => format!("library:{}", self.id),
            Part::Mix => format!("library:{}/mix", self.id),
            Part::Track(k) => format!("library:{}/track {k}", self.id),
        }
    }
}

/// The refusals of a video and a read-only token.
const VIDEO: &str = "a video: transcripts are made of sound items and recordings";
const VIEWER: &str = "a read-only token doesn't make or remove transcripts";

/// What a request for one subject's transcript comes to.
enum Made {
    Kept(Transcript),
    /// Queued now.
    Queued(Job),
    /// Under way (or waiting) already.
    Already(Job),
    Refused(String),
    Full(usize),
}

/// The transcripts' requests, `None` when `kind` isn't one:
/// - `transcribe` `{"id", "track"?, "language"?, "model"?, "again"?}` → `{"id",
///   "track"?, "transcript"}` (kept) or `{"id", "track"?, "job"}`; or `{"subjects":
///   [{"id", "track"?}…], …}` → `{"queued", "kept", "already", "refused", "full",
///   "language", "model"}`;
/// - `transcript` `{"id", "track"?, "language"?}` → the transcript kept, or its job;
/// - `transcript_remove` `{"id", "track"?, "language"?}` → `{"id", "track"?, "removed",
///   "cancelled"}`;
/// - `transcript_jobs` `{}` → `{"available", "jobs", "waiting", "settings", "models"}`;
/// - `transcript_cancel` `{"job"}` → `{"job"}`;
/// - `transcript_search` `{"text", "whole_word"?, "language"?, "id"?, "in"?, "limit"?,
///   "from"?}` → `{"hits", "next"}`.
///
/// Making, removing and cancelling: whoever may change the library (not a read-only
/// token); reading and searching: whoever may read it.
pub(crate) fn request(
    lib: &LibraryServer,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    let changes = who.role != "viewer";
    Some(match kind {
        kinds::TRANSCRIBE => refuse_unknown_fields(
            kind,
            v,
            &["id", "track", "subjects", "language", "model", "again"],
        )
        .and_then(|()| {
            if !changes {
                return Err(VIEWER.into());
            }
            lib.transcribe(&who.label(), v)
        }),
        kinds::TRANSCRIPT => refuse_unknown_fields(kind, v, &["id", "track", "language"])
            .and_then(|()| lib.transcript(v)),
        kinds::TRANSCRIPT_REMOVE => refuse_unknown_fields(kind, v, &["id", "track", "language"])
            .and_then(|()| {
                if !changes {
                    return Err(VIEWER.into());
                }
                lib.transcript_remove(v)
            }),
        kinds::TRANSCRIPT_JOBS => {
            refuse_unknown_fields(kind, v, &[]).map(|()| lib.transcript_jobs())
        }
        kinds::TRANSCRIPT_CANCEL => refuse_unknown_fields(kind, v, &["job"]).and_then(|()| {
            if !changes {
                return Err(VIEWER.into());
            }
            let job = v["job"].as_u64().ok_or("job: a job's number")?;
            lib.transcript_cancel(job)
        }),
        kinds::TRANSCRIPT_SEARCH => refuse_unknown_fields(
            kind,
            v,
            &[
                "text",
                "whole_word",
                "language",
                "id",
                "in",
                "limit",
                "from",
            ],
        )
        .and_then(|()| lib.transcript_search(v)),
        _ => return None,
    })
}

/// A request's `language` (none: `default`), in small letters, as its form goes.
fn language_of(v: &Value, default: &str) -> Result<String, String> {
    let l = match &v["language"] {
        Value::Null => default.to_owned(),
        Value::String(s) if !s.trim().is_empty() => s.trim().to_ascii_lowercase(),
        _ => return Err(LANGUAGE_FORM.into()),
    };
    if language_form(&l) {
        Ok(l)
    } else {
        Err(LANGUAGE_FORM.into())
    }
}

/// A request's `language` when it gives one.
fn language_asked(v: &Value) -> Result<Option<String>, String> {
    match &v["language"] {
        Value::Null => Ok(None),
        _ => language_of(v, "").map(Some),
    }
}

impl LibraryServer {
    /// The transcriber transcripts are made with from now on (none: no longer made; jobs
    /// with the one before run to their end, those still in the library's queue fail).
    /// IDN's hosts give whisper's (`idn_captions::library::for_library`).
    pub fn set_transcriber(&self, t: Option<Arc<dyn Transcriber>>) {
        let none = t.is_none();
        self.transcripts.set(t);
        if let Some(me) = self.transcripts.me() {
            if none {
                self.transcripts.fail_waiting(&me, NO_TRANSCRIBER);
            }
            self.transcripts.pump(&me);
        }
    }

    /// Whether transcripts are made here (a transcriber was given).
    pub fn transcripts_available(&self) -> bool {
        self.transcripts.get().is_some()
    }

    /// How transcripts are made from now on: checked first. Jobs queued keep their
    /// language and model.
    pub fn set_transcript_settings(&self, s: TranscriptSettings) -> Result<(), String> {
        s.check()?;
        self.transcripts.set_settings(s);
        if let Some(me) = self.transcripts.me() {
            self.transcripts.pump(&me);
        }
        Ok(())
    }

    /// How transcripts are made now.
    pub fn transcript_settings(&self) -> TranscriptSettings {
        self.transcripts.settings()
    }

    /// The subject request `v` names (`{"id", "track"?}`: `track` `"mix"` or a track's
    /// number for a recording, none its mix; none for any other item), and its entry.
    fn transcript_subject(&self, v: &Value) -> Result<(Subject, Entry), String> {
        let id = v["id"].as_str().ok_or("id: an item's id")?;
        let e = self
            .index
            .lock_ok()
            .get(id)
            .cloned()
            .ok_or("no such item")?;
        let recording = e.kind == crate::recording::KIND;
        let part = match &v["track"] {
            Value::Null if recording => Part::Mix,
            Value::Null => Part::Item,
            _ if !recording => return Err("track: only a recording has tracks".into()),
            t => Part::of(t).ok_or("track: a track's number, or \"mix\"")?,
        };
        Ok((
            Subject {
                id: e.id.clone(),
                part,
            },
            e,
        ))
    }

    /// Whether subject `s` (its entry `e`) can be transcribed now: its sound's length when
    /// known (ms) and what its sound is ([`Of`]); why not, else.
    fn transcribable(&self, s: &Subject, e: &Entry) -> Result<(Option<u64>, Option<Of>), String> {
        let known = self
            .item(&s.id)
            .and_then(|i| i.duration)
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| (d * 1000.0).round() as u64);
        match s.part {
            Part::Item => {
                if e.kind == "video" {
                    return Err(VIDEO.into());
                }
                if e.kind != "sound" {
                    return Err(format!(
                        "a {} item: transcripts are made of sound items and recordings",
                        e.kind
                    ));
                }
                let format = sound::format_of(&e.path)?;
                let length = if e.archived.is_some() {
                    // (Read from the bucket when its turn comes: refused now without one.)
                    self.archived_source(&s.id)?;
                    None
                } else {
                    let path = self
                        .path_of(&s.id)
                        .ok_or("its file isn't in the library's folder now")?;
                    sound::check_file(&path, format)?
                };
                Ok((known.or(length), Some(Of::Bytes(Stamp::of(e)))))
            }
            Part::Mix | Part::Track(_) => {
                let keys = self.sound_keys(&s.id, None)?;
                if let Part::Track(k) = s.part
                    && !keys.tracks.contains_key(&k)
                {
                    return Err(format!(
                        "no track {k} to read in the recording (its tracks: {})",
                        keys.tracks
                            .keys()
                            .map(usize::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                Ok((known, Some(sound_of(&keys, s.part))))
            }
        }
    }

    /// The transcript of `s` kept in `language` (`auto`: the first kept), if there is one
    /// still of its sound as it is.
    fn kept_transcript(&self, s: &Subject, e: &Entry, language: &str) -> Option<Transcript> {
        let langs = self.current_languages(s, e);
        let lang = if language == AUTO {
            langs.first()?.clone()
        } else {
            langs.into_iter().find(|l| l == language)?
        };
        kept::read(&self.dir, &self.transcript_place(s)?, s, &lang)
    }

    /// Subject `s`'s languages kept (its entry `e`), made of its sound as it is now: an
    /// item's of its bytes, a recording's mix's or track's of what [`Self::sound_keys`]
    /// says (any, while that isn't known: a recording being made or fetched). A
    /// recording's are looked for in its folder first when its transcripts' folder
    /// changed since they were read.
    fn current_languages(&self, s: &Subject, e: &Entry) -> Vec<String> {
        let now = match s.part {
            Part::Item => Some(Of::Bytes(Stamp::of(e))),
            p => {
                self.learn_recording(&s.id);
                self.sound_keys(&s.id, None).ok().map(|k| sound_of(&k, p))
            }
        };
        self.transcripts.languages(s, now.as_ref())
    }

    /// Recording `id`'s transcripts read from its folder when its transcripts' folder
    /// isn't as it was when they were last read (the recording new here, moved, back
    /// from the trash, or its folder copied in with them): one look at the disk
    /// otherwise.
    pub(crate) fn learn_recording(&self, id: &str) {
        let folder = {
            let ix = self.index.lock_ok();
            ix.items
                .get(id)
                .filter(|e| e.kind == crate::recording::KIND)
                .and_then(|e| ix.full(&e.path))
        };
        if let Some(f) = folder {
            self.learn_recording_at(id, &f);
        }
    }

    /// [`learn_recording`](Self::learn_recording), its folder `folder`.
    fn learn_recording_at(&self, id: &str, folder: &Path) {
        let now = kept::seen_now(folder);
        if self.transcripts.kept.lock_ok().seen(id) == Some(&now) {
            return;
        }
        let read = kept::read_recording(folder);
        self.transcripts.kept.lock_ok().set_recording(id, read);
    }

    /// Where subject `s`'s transcripts are kept: the item's id in the library's meta
    /// folder, or the recording's folder.
    fn transcript_place(&self, s: &Subject) -> Option<kept::Place> {
        match s.part {
            Part::Item => Some(kept::Place::Item),
            _ => {
                let ix = self.index.lock_ok();
                let e = ix.get(&s.id)?;
                ix.full(&e.path).map(kept::Place::Recording)
            }
        }
    }

    /// One subject's transcript asked for (its language and model resolved): kept, the
    /// job under way, or a job queued (and handed over when there is room).
    fn transcribe_one(
        &self,
        me: &Arc<LibraryServer>,
        v: &Value,
        language: &str,
        model: &str,
        again: bool,
        by: &str,
    ) -> Made {
        let (s, e) = match self.transcript_subject(v) {
            Ok(x) => x,
            Err(e) => return Made::Refused(e),
        };
        if !again && let Some(t) = self.kept_transcript(&s, &e, language) {
            return Made::Kept(t);
        }
        if let Some(j) = self.transcripts.active(&s, Some(language)) {
            return Made::Already(j);
        }
        let (duration_ms, of) = match self.transcribable(&s, &e) {
            Ok(x) => x,
            Err(e) => return Made::Refused(e),
        };
        let most = self.transcripts.settings().queue as usize;
        let waiting = self.transcripts.waiting();
        if waiting >= most {
            return Made::Full(waiting);
        }
        let j = self
            .transcripts
            .enqueue(me, s, language, model, by, duration_ms, of);
        self.transcripts.pump(me);
        Made::Queued(self.transcripts.job(j.job).unwrap_or(j))
    }

    /// [`kinds::TRANSCRIBE`] asked by `by` (module docs).
    fn transcribe(&self, by: &str, v: &Value) -> Result<Value, String> {
        let t = self.transcripts.get().ok_or(NO_TRANSCRIBER)?;
        let me = self.transcripts.me().ok_or("the library is closing")?;
        let set = self.transcripts.settings();
        let language = language_of(v, &set.language)?;
        let model = match &v["model"] {
            Value::Null => set.model.clone(),
            Value::String(m) if model_form(m.trim()) => Some(m.trim().to_owned()),
            _ => return Err(MODEL_FORM.into()),
        };
        let again = v["again"] == true;
        let (language, model) = t.resolve(&language, model.as_deref())?;
        let Some(list) = v.get("subjects").filter(|s| !s.is_null()) else {
            return match self.transcribe_one(&me, v, &language, &model, again, by) {
                Made::Kept(t) => Ok(self.with_subject(v, json!({"transcript": t.to_json()}))),
                Made::Queued(j) | Made::Already(j) => {
                    Ok(self.with_subject(v, json!({"job": j.to_json()})))
                }
                Made::Refused(e) => Err(e),
                Made::Full(n) => Err(full(n)),
            };
        };
        if !v["id"].is_null() || !v["track"].is_null() {
            return Err("subjects, or one subject (id, track): not both".into());
        }
        let most = set.bulk_max as usize;
        let list = list
            .as_array()
            .filter(|l| (1..=most).contains(&l.len()))
            .ok_or_else(|| format!("subjects: 1 to {most} of {{\"id\", \"track\"?}}"))?;
        let (mut queued, mut kept, mut already, mut refused) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut is_full = false;
        for one in list {
            let subject = json!({"id": one["id"], "track": one["track"]});
            // (The item's own id where it is one, an alias's too; else the id as asked.)
            let mut said = subject_json(one);
            if let Some(id) = one["id"].as_str() {
                said["id"] = json!(self.real_id(id));
            }
            match self.transcribe_one(&me, &subject, &language, &model, again, by) {
                Made::Kept(_) => kept.push(said),
                Made::Queued(j) => queued.push(j.to_json()),
                Made::Already(j) => already.push(j.to_json()),
                Made::Refused(why) => {
                    said["why"] = json!(why);
                    refused.push(said);
                }
                Made::Full(_) => {
                    is_full = true;
                    break;
                }
            }
        }
        Ok(json!({
            "queued": queued, "kept": kept, "already": already, "refused": refused,
            "full": is_full, "language": language, "model": model,
        }))
    }

    /// `answer` with the subject request `v` names (`"id"`, `"track"` when given).
    fn with_subject(&self, v: &Value, mut answer: Value) -> Value {
        let s = subject_json(v);
        answer["id"] = s["id"].clone();
        if !s["track"].is_null() {
            answer["track"] = s["track"].clone();
        }
        // (The item's own id, for an alias asked by.)
        if let Some(id) = v["id"].as_str() {
            answer["id"] = json!(self.real_id(id));
        }
        answer
    }

    /// [`kinds::TRANSCRIPT`]: the subject's transcript kept in `language` (none: the
    /// settings' language when kept, else the first kept), or the job making it; refused
    /// when there is neither, saying why the last try failed if it did.
    fn transcript(&self, v: &Value) -> Result<Value, String> {
        let (s, e) = self.transcript_subject(v)?;
        let language = language_asked(v)?;
        let wanted = match &language {
            Some(l) => Some(l.clone()),
            None => {
                let langs = self.current_languages(&s, &e);
                let first = self.transcripts.settings().language;
                if langs.contains(&first) {
                    Some(first)
                } else {
                    langs.first().cloned()
                }
            }
        };
        if let Some(l) = &wanted
            && let Some(t) = self.kept_transcript(&s, &e, l)
        {
            return Ok(self.with_subject(v, json!({"transcript": t.to_json()})));
        }
        if let Some(j) = self.transcripts.active(&s, language.as_deref()) {
            return Ok(self.with_subject(v, json!({"job": j.to_json()})));
        }
        Err(self
            .transcripts
            .last_failed(&s, language.as_deref())
            .and_then(|j| j.error)
            .map_or_else(
                || "no transcript of it: ask for one (transcribe)".to_owned(),
                |e| format!("no transcript of it: the last try failed: {e}"),
            ))
    }

    /// [`kinds::TRANSCRIPT_REMOVE`]: the subject's transcripts in `language` (none: all
    /// of them; `"track": "all"` for every part of a recording) removed, and its jobs
    /// covering it cancelled: those asked in that language and those asked as `auto`
    /// (none: all its jobs). `auto` names no language kept: it cancels the jobs asked as
    /// `auto` only.
    fn transcript_remove(&self, v: &Value) -> Result<Value, String> {
        let language = language_asked(v)?;
        let me = self.transcripts.me();
        let (subjects, cancelled): (Vec<Subject>, usize) = if v["track"] == "all" {
            let (s, e) = self.transcript_subject(&json!({"id": v["id"]}))?;
            if e.kind != crate::recording::KIND {
                return Err("track: only a recording has tracks".into());
            }
            // (Every job of the recording, whether any of its parts has one kept or not.)
            let cancelled =
                self.transcripts
                    .cancel_recording(me.as_ref(), &s.id, language.as_deref());
            self.learn_recording(&s.id);
            let parts = self.transcripts.parts_of(&s.id);
            let subjects = parts
                .into_iter()
                .map(|part| Subject {
                    id: s.id.clone(),
                    part,
                })
                .collect();
            (subjects, cancelled)
        } else {
            let s = self.transcript_subject(v)?.0;
            let cancelled = self
                .transcripts
                .cancel_subject(me.as_ref(), &s, language.as_deref());
            (vec![s], cancelled)
        };
        let mut removed = Vec::new();
        for s in &subjects {
            if language.as_deref() == Some(AUTO) {
                continue;
            }
            for lang in self.remove_kept(s, language.as_deref()) {
                let mut r = s.to_json();
                if let Some(o) = r.as_object_mut() {
                    o.remove("id");
                }
                r["language"] = json!(lang);
                removed.push(r);
            }
        }
        let mut answer = json!({"removed": removed, "cancelled": cancelled});
        answer["id"] = json!(self.real_id(v["id"].as_str().unwrap_or("")));
        if !v["track"].is_null() {
            answer["track"] = v["track"].clone();
        }
        Ok(answer)
    }

    /// Subject `s`'s transcripts in `language` (none: all) removed from the disk and the
    /// languages kept: those removed. The item told `changed` when any were.
    pub(crate) fn remove_kept(&self, s: &Subject, language: Option<&str>) -> Vec<String> {
        if s.part != Part::Item {
            self.learn_recording(&s.id);
        }
        let langs: Vec<String> = self
            .transcripts
            .languages(s, None)
            .into_iter()
            .filter(|l| language.is_none_or(|x| x == l))
            .collect();
        let place = self.transcript_place(s);
        let mut removed = Vec::new();
        for l in langs {
            if let Some(p) = &place {
                match std::fs::remove_file(kept::file(&self.dir, p, s, &l)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        idn_open_protocol::log::log(&format!(
                            "library: a transcript of {} not removed: {e}",
                            s.id
                        ));
                        continue;
                    }
                    _ => {}
                }
            }
            self.transcripts.forget(s, &l);
            removed.push(l);
        }
        if !removed.is_empty() {
            self.transcripts_changed(&s.id);
        }
        removed
    }

    /// Item `id`'s transcripts changed: told on the feed as its `changed`.
    pub(crate) fn transcripts_changed(&self, id: &str) {
        let mut ix = self.index.lock_ok();
        if ix.items.contains_key(id) {
            ix.note_with("changed", id, Some(json!({"what": "transcripts"})));
            self.saved(&ix);
        }
    }

    /// [`kinds::TRANSCRIPT_JOBS`]: whether transcripts are made here, the jobs (those not
    /// ended in their order, then the last ended, newest first), how many wait or run,
    /// the settings, and the models the transcriber has installed.
    fn transcript_jobs(&self) -> Value {
        let t = self.transcripts.get();
        let models: Vec<Value> = t
            .as_ref()
            .map(|t| t.models())
            .unwrap_or_default()
            .into_iter()
            .map(|m| json!({"name": m.name, "english_only": m.english_only}))
            .collect();
        json!({
            "available": t.is_some(),
            "jobs": self.transcripts.list().iter().map(Job::to_json).collect::<Vec<_>>(),
            "waiting": self.transcripts.waiting(),
            "settings": self.transcripts.settings().to_json(),
            "models": models,
        })
    }

    /// [`kinds::TRANSCRIPT_CANCEL`]: job `job` stopped (waiting, or under way: the
    /// transcriber stops it within a pass); the job as it is now.
    fn transcript_cancel(&self, job: u64) -> Result<Value, String> {
        let me = self.transcripts.me();
        if !self.transcripts.cancel_job(me.as_ref(), job) {
            return Err(match self.transcripts.job(job) {
                Some(j) => format!("the job has ended ({})", j.state.name()),
                None => "no such job".into(),
            });
        }
        Ok(json!({"job": self.transcripts.job(job).map(|j| j.to_json())}))
    }

    /// [`kinds::TRANSCRIPT_SEARCH`]: the transcripts kept that have `text` (any case;
    /// `whole_word`: as whole words), in `language` when given, of item or recording `id`
    /// when given, of `"in": "items"` or `"recordings"` only when given: for each
    /// subject and language, its place and the segments that have it (a phrase running
    /// from one segment into the next: both). In the library's order (by path, then the
    /// mix, the tracks, the languages); `limit` hits from hit `from`, `next` the place of
    /// the next page (`null`: none).
    fn transcript_search(&self, v: &Value) -> Result<Value, String> {
        let text = v["text"].as_str().unwrap_or("");
        let n = text.trim().chars().count();
        if n == 0 || n > SEARCH_TEXT_MAX {
            return Err(format!("text: 1 to {SEARCH_TEXT_MAX} characters"));
        }
        let m = TextMatch::new(text, v["whole_word"] == true)
            .ok_or_else(|| format!("text: 1 to {SEARCH_TEXT_MAX} characters"))?;
        let language = language_asked(v)?;
        let (items, recordings) = match v["in"].as_str() {
            None => (true, true),
            Some("items") => (true, false),
            Some("recordings") => (false, true),
            Some(x) => return Err(format!("in: items or recordings, not {x:?}")),
        };
        let limit = match &v["limit"] {
            Value::Null => SEARCH_DEFAULT,
            x => x
                .as_u64()
                .map(|n| n as usize)
                .filter(|n| (1..=SEARCH_MAX).contains(n))
                .ok_or_else(|| format!("limit: 1 to {SEARCH_MAX}"))?,
        };
        let from = v["from"].as_u64().unwrap_or(0) as usize;
        let only = match v["id"].as_str() {
            Some(id) => Some(
                self.index
                    .lock_ok()
                    .get(id)
                    .map(|e| e.id.clone())
                    .ok_or("no such item")?,
            ),
            None => None,
        };
        // (The recordings' transcripts looked for first, as their folders are now.)
        if recordings {
            let folders: Vec<(String, std::path::PathBuf)> = {
                let ix = self.index.lock_ok();
                ix.items
                    .values()
                    .filter(|e| e.kind == crate::recording::KIND)
                    .filter(|e| only.as_ref().is_none_or(|o| *o == e.id))
                    .filter_map(|e| Some((e.id.clone(), ix.full(&e.path)?)))
                    .collect()
            };
            for (id, f) in &folders {
                self.learn_recording_at(id, f);
            }
        }
        // The subjects with transcripts, in the library's order: (path, title, subject,
        // place, what an item's sound is now).
        type Todo = (String, String, Subject, kept::Place, Option<Of>);
        let mut todo: Vec<Todo> = Vec::new();
        {
            let subjects = self.transcripts.all();
            let ix = self.index.lock_ok();
            for s in subjects {
                if only.as_ref().is_some_and(|o| *o != s.id) {
                    continue;
                }
                let is_item = s.part == Part::Item;
                if (is_item && !items) || (!is_item && !recordings) {
                    continue;
                }
                let Some(e) = ix.items.get(&s.id) else {
                    continue;
                };
                let place = if is_item {
                    kept::Place::Item
                } else {
                    match ix.full(&e.path) {
                        Some(d) => kept::Place::Recording(d),
                        None => continue,
                    }
                };
                let now = is_item.then(|| Of::Bytes(Stamp::of(e)));
                todo.push((e.path.clone(), title_of(e), s, place, now));
            }
        }
        todo.sort_by(|a, b| (&a.0, &a.2).cmp(&(&b.0, &b.2)));
        // A recording's parts: what their sound is now (the exports looked at once).
        let mixdowns = todo
            .iter()
            .any(|t| t.2.part != Part::Item)
            .then(|| self.mixdowns());
        let mut keys: std::collections::BTreeMap<String, Option<crate::play::SoundKeys>> =
            std::collections::BTreeMap::new();
        for t in &mut todo {
            if t.2.part == Part::Item {
                continue;
            }
            let k = keys
                .entry(t.2.id.clone())
                .or_insert_with(|| self.sound_keys(&t.2.id, mixdowns.as_ref()).ok());
            t.4 = k.as_ref().map(|k| sound_of(k, t.2.part));
        }
        let mut hits = Vec::new();
        let mut seen = 0usize;
        let mut more = false;
        'all: for (path, title, s, place, now) in todo {
            let langs = self.transcripts.languages(&s, now.as_ref());
            for lang in langs {
                if language.as_ref().is_some_and(|l| *l != lang) {
                    continue;
                }
                let Some(t) = kept::read(&self.dir, &place, &s, &lang) else {
                    continue;
                };
                if !m.hits(&t.text) {
                    continue;
                }
                let segments: Vec<Value> = hits_in(&t, &m)
                    .into_iter()
                    .filter_map(|i| t.segments.get(i))
                    .map(|g| json!({"start_ms": g.start_ms, "end_ms": g.end_ms, "text": g.text}))
                    .collect();
                if segments.is_empty() {
                    continue;
                }
                if seen < from {
                    seen += 1;
                    continue;
                }
                if hits.len() == limit {
                    more = true;
                    break 'all;
                }
                seen += 1;
                let mut h = s.to_json();
                h["path"] = json!(path);
                h["title"] = json!(title);
                h["language"] = json!(t.language);
                h["model"] = json!(t.model);
                h["duration_ms"] = json!(t.duration_ms);
                h["segments"] = json!(segments);
                hits.push(h);
            }
        }
        Ok(json!({"hits": hits, "next": more.then_some(from + limit)}))
    }

    /// The transcripts' languages added to the catalog's `items`: an item's own (those of
    /// its sound as it is), a recording's mix's, and in a recording's facts its mix's
    /// (`"transcripts"`) and each track's (`tracks[K].transcripts`).
    pub(crate) fn annotate_transcripts(&self, items: &mut [crate::Item]) {
        // The recordings' transcripts looked for (one look at each one's folder), and
        // what the sound of those with any is now (the exports looked at once).
        let folders: Vec<(String, std::path::PathBuf)> = {
            let ix = self.index.lock_ok();
            items
                .iter()
                .filter(|it| it.kind == crate::recording::KIND)
                .filter_map(|it| Some((it.id.clone(), ix.full(&it.path)?)))
                .collect()
        };
        for (id, f) in &folders {
            self.learn_recording_at(id, f);
        }
        let with: Vec<String> = {
            let kept = self.transcripts.kept.lock_ok();
            folders
                .into_iter()
                .map(|(id, _)| id)
                .filter(|id| !kept.parts(id).is_empty())
                .collect()
        };
        let mixdowns = (!with.is_empty()).then(|| self.mixdowns());
        let keys: std::collections::BTreeMap<String, crate::play::SoundKeys> = with
            .into_iter()
            .filter_map(|id| {
                let k = self.sound_keys(&id, mixdowns.as_ref()).ok()?;
                Some((id, k))
            })
            .collect();
        let kept = self.transcripts.kept.lock_ok();
        for it in items {
            if it.kind == crate::recording::KIND {
                let k = keys.get(&it.id);
                let parts = kept.recording(&it.id, |p| k.map(|k| sound_of(k, p)));
                it.transcripts = parts.get(&Part::Mix).cloned().unwrap_or_default();
                if let Some(r) = it.recording.as_mut() {
                    annotate_recording(r, &parts);
                }
            } else {
                let now = Stamp {
                    size: it.size,
                    modified: it.modified,
                    sha256: it.sha256.clone(),
                };
                it.transcripts = kept.item(&it.id, Some(&now));
            }
        }
    }

    /// Recording `id`'s facts (`r`, as [`kinds::RECORDING`] answers them) with its
    /// transcripts' languages.
    pub(crate) fn annotate_recording_facts(&self, id: &str, r: &mut Value) {
        self.learn_recording(id);
        let keys = self.sound_keys(id, None).ok();
        let parts = self
            .transcripts
            .kept
            .lock_ok()
            .recording(id, |p| keys.as_ref().map(|k| sound_of(k, p)));
        annotate_recording(r, &parts);
    }

    /// What is kept looked at again (when the library opens, and hourly): the
    /// transcripts in the meta folder and in each recording's folder read into memory;
    /// those of items gone for good (not in the library, not in its trash, not kept aside
    /// to come back), those of items whose bytes changed since, and those of a recording's
    /// mix or track whose sound changed since (another mixdown, the tracks summed in its
    /// place, a track's files changed) removed. (A recording whose sound can't be told
    /// now, being made or fetched, keeps its own.)
    pub(crate) fn transcripts_tidy(&self) {
        let (stamps, trash, recordings) = {
            let ix = self.index.lock_ok();
            let stamps: std::collections::BTreeMap<String, Stamp> = ix
                .items
                .values()
                .filter(|e| e.kind != crate::recording::KIND)
                .map(|e| (e.id.clone(), Stamp::of(e)))
                .collect();
            // (Those of items kept aside, their files away a while or expected back from a
            // copy of the library, kept as those in the trash are.)
            let trash: std::collections::BTreeSet<String> = ix
                .trash
                .keys()
                .cloned()
                .chain(ix.gone.iter().map(|(e, ..)| e.id.clone()))
                .collect();
            let recordings: Vec<(String, std::path::PathBuf)> = ix
                .items
                .values()
                .filter(|e| e.kind == crate::recording::KIND)
                .filter_map(|e| Some((e.id.clone(), ix.full(&e.path)?)))
                .collect();
            (stamps, trash, recordings)
        };
        let (mut fresh, mut gone) = kept::Kept::load(&self.dir, &recordings, &stamps, &trash);
        let with = fresh.recordings_kept();
        let mixdowns = (!with.is_empty()).then(|| self.mixdowns());
        for (id, folder) in with {
            let (Some(folder), Ok(k)) = (folder, self.sound_keys(&id, mixdowns.as_ref())) else {
                continue;
            };
            // (A track without its files now keeps its own: not known to have changed.)
            let now = |p: Part| match p {
                Part::Track(t) if !k.tracks.contains_key(&t) => None,
                _ => Some(sound_of(&k, p)),
            };
            for (part, lang) in fresh.stale(&id, now) {
                let s = Subject {
                    id: id.clone(),
                    part,
                };
                gone.push(kept::file(
                    &self.dir,
                    &kept::Place::Recording(folder.clone()),
                    &s,
                    &lang,
                ));
                fresh.remove(&s, &lang);
            }
        }
        for f in gone {
            if let Err(e) = std::fs::remove_file(&f)
                && e.kind() != io::ErrorKind::NotFound
            {
                idn_open_protocol::log::log(&format!("library: {}: not removed: {e}", f.display()));
            }
        }
        *self.transcripts.kept.lock_ok() = fresh;
    }

    /// Transcript `t` of subject `s` kept (its sound as `of` said when it was asked
    /// for): refused when the subject is gone, or its sound changed meanwhile.
    pub(crate) fn keep_transcript(
        &self,
        s: &Subject,
        of: Option<&Of>,
        t: &Transcript,
    ) -> Result<(), String> {
        // (A recording's sound now: its mixdown or tracks may have changed meanwhile.)
        if let Some(Of::Sound(was)) = of
            && let Ok(k) = self.sound_keys(&s.id, None)
            && sound_of(&k, s.part) != Of::Sound(was.clone())
        {
            return Err("the recording's sound changed meanwhile: ask again".into());
        }
        let place = {
            let ix = self.index.lock_ok();
            let e = ix
                .items
                .get(&s.id)
                .ok_or("the item was removed meanwhile")?;
            if let Some(Of::Bytes(was)) = of
                && !was.matches(&Stamp::of(e))
            {
                return Err("the item's bytes changed meanwhile: ask again".into());
            }
            match s.part {
                Part::Item => kept::Place::Item,
                _ => kept::Place::Recording(
                    ix.full(&e.path)
                        .ok_or("the recording's folder isn't there now")?,
                ),
            }
        };
        if !language_form(&t.language) {
            return Err(format!("the transcriber's language {:?}", t.language));
        }
        kept::write(&self.dir, &place, s, of, t).map_err(|e| format!("keeping it: {e}"))?;
        self.transcripts.remember(s, &t.language, of.cloned());
        self.transcripts_changed(&s.id);
        Ok(())
    }
}

/// A request's subject as answers give it: `{"id", "track"?}`.
fn subject_json(v: &Value) -> Value {
    let mut s = json!({ "id": v["id"] });
    if !v["track"].is_null() {
        s["track"] = v["track"].clone();
    }
    s
}

/// An entry's title as the catalog lists it: its own, else its file's name (without its
/// ending, but for a recording's folder).
fn title_of(e: &Entry) -> String {
    let name = e.path.rsplit('/').next().unwrap_or(&e.path);
    if !e.title.is_empty() {
        e.title.clone()
    } else if e.kind == crate::recording::KIND {
        name.to_owned()
    } else {
        name.rsplit_once('.').map_or(name, |(s, _)| s).to_owned()
    }
}

/// What recording part `p`'s sound is now, by its recording's `keys` (a track it hasn't
/// now: none that matches).
fn sound_of(keys: &crate::play::SoundKeys, p: Part) -> Of {
    Of::Sound(match p {
        Part::Track(k) => keys.tracks.get(&k).cloned().unwrap_or_default(),
        _ => keys.mix.clone(),
    })
}

/// The refusal of a request with the queue full.
fn full(n: usize) -> String {
    format!("the transcript queue is full ({n} jobs): ask again once some have ended")
}

/// A recording's facts `r` with its transcripts' languages (`parts`): its mix's as
/// `"transcripts"`, each track's as its `"transcripts"`.
fn annotate_recording(r: &mut Value, parts: &std::collections::BTreeMap<Part, Vec<String>>) {
    if !r.is_object() {
        return;
    }
    r["transcripts"] = json!(parts.get(&Part::Mix).cloned().unwrap_or_default());
    if let Some(tracks) = r["tracks"].as_array_mut() {
        for (k, t) in tracks.iter_mut().enumerate() {
            if t.is_object() {
                t["transcripts"] = json!(parts.get(&Part::Track(k)).cloned().unwrap_or_default());
            }
        }
    }
}

/// What a search looks for: a text, any case, as a whole word or anywhere.
pub(crate) struct TextMatch {
    needle: String,
    whole_word: bool,
}

impl TextMatch {
    /// `text` (trimmed; none for an empty one).
    pub(crate) fn new(text: &str, whole_word: bool) -> Option<TextMatch> {
        let needle = text.trim().to_lowercase();
        (!needle.is_empty()).then_some(TextMatch { needle, whole_word })
    }

    /// Whether `text` has it: anywhere, or (whole word) with no letter or digit just
    /// before or after.
    pub(crate) fn hits(&self, text: &str) -> bool {
        let hay = text.to_lowercase();
        hay.match_indices(self.needle.as_str()).any(|(i, m)| {
            !self.whole_word
                || (hay[..i]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric())
                    && hay[i + m.len()..]
                        .chars()
                        .next()
                        .is_none_or(|c| !c.is_alphanumeric()))
        })
    }
}

/// The segments of `t` that have the text: each that has it, and where it runs over from
/// one segment into the next, both.
fn hits_in(t: &Transcript, m: &TextMatch) -> Vec<usize> {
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

impl crate::Library {
    /// Asks for a transcript ([`kinds::TRANSCRIBE`]): `{"id", "track"?, "language"?,
    /// "model"?, "again"?}`, or `{"subjects": [{"id", "track"?}…], …}`.
    pub fn transcribe(&self, ask: &Value) -> io::Result<Value> {
        self.ask_json(kinds::TRANSCRIBE, ask.to_string().as_bytes())
    }

    /// A transcript kept, or the job making it ([`kinds::TRANSCRIPT`]): `{"id",
    /// "track"?, "language"?}`.
    pub fn transcript(&self, ask: &Value) -> io::Result<Value> {
        self.ask_json(kinds::TRANSCRIPT, ask.to_string().as_bytes())
    }

    /// Removes transcripts ([`kinds::TRANSCRIPT_REMOVE`]): `{"id", "track"?,
    /// "language"?}`.
    pub fn transcript_remove(&self, ask: &Value) -> io::Result<Value> {
        self.ask_json(kinds::TRANSCRIPT_REMOVE, ask.to_string().as_bytes())
    }

    /// The transcript jobs, settings and models ([`kinds::TRANSCRIPT_JOBS`]).
    pub fn transcript_jobs(&self) -> io::Result<Value> {
        self.ask_json(kinds::TRANSCRIPT_JOBS, b"{}")
    }

    /// Stops transcript job `job` ([`kinds::TRANSCRIPT_CANCEL`]).
    pub fn transcript_cancel(&self, job: u64) -> io::Result<Value> {
        self.ask_json(
            kinds::TRANSCRIPT_CANCEL,
            json!({ "job": job }).to_string().as_bytes(),
        )
    }

    /// Searches the transcripts kept ([`kinds::TRANSCRIPT_SEARCH`]): `{"text",
    /// "whole_word"?, "language"?, "id"?, "in"?, "limit"?, "from"?}`.
    pub fn transcript_search(&self, ask: &Value) -> io::Result<Value> {
        self.ask_json(kinds::TRANSCRIPT_SEARCH, ask.to_string().as_bytes())
    }
}
