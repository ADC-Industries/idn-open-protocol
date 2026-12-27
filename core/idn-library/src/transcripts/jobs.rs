//! The transcript jobs: the library's own queue
//! ([`idn_voice_audio::transcribe::queue`]), handed to the transcriber a few at a time,
//! their progress and end told on the changes feed.

use super::kept::{Kept, Of};
use super::{NO_TRANSCRIBER, Part, Subject, Transcript, TranscriptSettings};
use crate::proxy::make::{self, MediaTools};
use crate::server::LibraryServer;
use idn_common::sync::{LockOk as _, RwLockOk as _};
use idn_voice_audio::transcribe::queue::{Keeper, Order, Queue, Sound};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

/// What a job is of.
#[derive(Debug, Clone)]
pub(crate) struct Asked {
    pub(crate) subject: Subject,
    /// The sound's length when known (ms).
    pub(crate) duration_ms: Option<u64>,
    /// What its sound was when it was asked for: an item's bytes, a recording's mix or
    /// track.
    pub(crate) of: Option<Of>,
}

/// A transcript job.
pub(crate) type Job = idn_voice_audio::transcribe::queue::Job<Asked>;

/// Job `j` as the requests give it: `{"job", "id", "track"?, "language", "model", "state",
/// "progress", "text", "error", "code"?, "by", "queued_ms", "started_ms", "ended_ms"}`
/// (`code`: the error's, when its text tells one: `no_media_worker`, `unsupported`).
pub(crate) fn job_json(j: &Job) -> Value {
    let mut v = j.to_json();
    v["id"] = json!(j.subject.subject.id);
    if let Some(t) = j.subject.subject.part.track_json() {
        v["track"] = t;
    }
    idn_common::code::with_code(v)
}

/// The library's transcript jobs and the transcriber they go to, its settings and the
/// transcripts kept (one a library, in its server).
pub(crate) struct Transcripts {
    pub(crate) jobs: Arc<Queue<OfLibrary>>,
    settings: RwLock<TranscriptSettings>,
    /// What is kept, in memory ([`Kept`]). Never held while the index is taken.
    pub(crate) kept: Mutex<Kept>,
    /// A test's own tools, in place of the program's.
    #[cfg(test)]
    pub(crate) stand_in: OnceLock<MediaTools>,
}

impl Transcripts {
    pub(crate) fn new() -> Transcripts {
        Transcripts {
            jobs: Queue::new(OfLibrary::default()),
            settings: RwLock::new(TranscriptSettings::default()),
            kept: Mutex::default(),
            #[cfg(test)]
            stand_in: OnceLock::new(),
        }
    }

    /// What reads the files the library doesn't decode itself: the program's tools, the
    /// media worker unless it gave others; why there is nothing to (its text tells its
    /// code).
    pub(crate) fn tools(&self) -> Result<MediaTools, String> {
        #[cfg(test)]
        if let Some(t) = self.stand_in.get() {
            return Ok(*t);
        }
        make::can_thumb().map(|()| *make::tools())
    }

    /// The library it belongs to (once, as it opens).
    pub(crate) fn attach(&self, lib: Weak<LibraryServer>) {
        let _ = self.jobs.keeper().0.set(lib);
    }

    pub(crate) fn set_settings(&self, s: TranscriptSettings) {
        *self.settings.write_ok() = s;
    }

    pub(crate) fn settings(&self) -> TranscriptSettings {
        self.settings.read_ok().clone()
    }

    /// Subject `s`'s languages kept (made of its sound as it is `now`, when given).
    pub(crate) fn languages(&self, s: &Subject, now: Option<&Of>) -> Vec<String> {
        self.kept.lock_ok().languages(s, now)
    }

    /// The parts of item or recording `id` with a transcript kept (of whatever sound).
    pub(crate) fn parts_of(&self, id: &str) -> Vec<Part> {
        self.kept.lock_ok().parts(id)
    }

    /// Every subject with a transcript kept.
    pub(crate) fn all(&self) -> Vec<Subject> {
        self.kept.lock_ok().subjects()
    }

    pub(crate) fn remember(&self, s: &Subject, lang: &str, of: Option<Of>) {
        self.kept.lock_ok().add(s, lang, of);
    }

    pub(crate) fn forget(&self, s: &Subject, lang: &str) {
        self.kept.lock_ok().remove(s, lang);
    }
}

/// The library the jobs are of, which they never keep alive.
#[derive(Default)]
pub(crate) struct OfLibrary(OnceLock<Weak<LibraryServer>>);

impl OfLibrary {
    fn lib(&self) -> Option<Arc<LibraryServer>> {
        self.0.get().and_then(Weak::upgrade)
    }
}

impl Keeper for OfLibrary {
    type Subject = Asked;
    const ORDER: Order = Order::Asked;
    const NO_TRANSCRIBER: &'static str = NO_TRANSCRIBER;

    fn at_once(&self) -> Option<usize> {
        self.lib()
            .map(|l| l.transcripts.settings().jobs_at_once as usize)
    }

    fn sound(&self, a: &Asked) -> Result<Sound, String> {
        Ok(Sound {
            label: a.subject.label(),
            duration_ms: a.duration_ms,
            source: super::sound::opener(
                self.0.get().cloned().unwrap_or_default(),
                a.subject.clone(),
            ),
        })
    }

    /// Kept with its subject, unless the subject is gone or its sound changed meanwhile.
    fn keep(&self, a: &Asked, t: &Transcript) -> Result<(), String> {
        self.lib()
            .ok_or("the library has closed")?
            .keep_transcript(&a.subject, a.of.as_ref(), t)
    }

    /// A job's state told on the changes feed as a `transcript` event about its item:
    /// `{"kind": "transcript", "id", "job", "track"?, "language", "model", "state",
    /// "progress", "error", "code"?, "by"}`.
    fn tell(&self, j: &Job) {
        let Some(lib) = self.lib() else { return };
        let of = &j.subject.subject;
        let mut detail = idn_common::code::with_code(json!({
            "job": j.job, "language": j.language, "model": j.model,
            "state": j.state.name(), "progress": j.progress, "error": j.error, "by": j.by,
        }));
        if let Some(t) = of.part.track_json() {
            detail["track"] = t;
        }
        let mut ix = lib.index.lock_ok();
        ix.tell("transcript", &of.id, Some(detail));
        lib.touched(&ix);
    }

    fn failed(&self, a: &Asked, why: &str) {
        idn_open_protocol::log::log(&format!(
            "library: transcript of {}: {why}",
            a.subject.label()
        ));
    }
}
