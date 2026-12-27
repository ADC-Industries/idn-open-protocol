//! Transcripts on request: a recording's speech written out with each part's times, made
//! only when an application asks, by whisper in the captions worker process at the lowest
//! priority by default, so that it never takes CPU from live sound or frames.
//!
//! One [`Transcriber`] serves every caller of a process (Voice's recorded talks, the
//! library's files, the desk's recordings): its jobs run [`TranscribeConfig::jobs_at_once`]
//! at a time (one by default), the rest wait in a bounded queue. A job reads its sound a
//! piece at a time through a [`Pcm`] (mono, at any rate), so a long recording never
//! sits in memory whole: whisper hears it a window at a time (30 s at most), and a window
//! whose last part was cut off by the window's end starts the next one, so no word is cut
//! in two. Each segment's times are from the start of the sound.
//!
//! A job is asked for with [`Transcriber::submit`]: its language (`en`, `es`, … or `auto`,
//! whisper's own guess) and, if wanted, the model, one of those installed in the models
//! folder ([`installed_models`]: `ggml-NAME.bin` as `idn captions` downloads them). A
//! language or model that isn't there is refused at once, with what is. Its progress comes
//! to its own callback; its result (or why there is none) to another, once, on the job's
//! thread: the caller may be gone by then (a web request answered long ago), so the result
//! is the callback's to keep. [`Transcriber::cancel`] stops one, waiting or under way.
//!
//! A worker that ends during a job (a crash, a GPU driver gone) fails that job with why;
//! the next job starts a worker of its own. With no worker program to run whisper in, a
//! job fails rather than running whisper in this process, unless the configuration asks
//! for that ([`crate::Priority::Normal`]).

use crate::model_file;
use idn_common::sync::LockOk as _;
use idn_voice_audio::transcribe as shared;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

pub use idn_voice_audio::transcribe::{
    CANCELLED, JobState, OpenPcm, Pcm, TEXT_SHOWN, Transcript, TranscriptSegment,
};

mod job;
mod models;
mod settings;
use job::{Loader, load_whisper, work};
use models::resolve_in;
pub use models::{InstalledModel, installed_models};
pub use settings::{
    FINISHED_KEPT, FINISHED_KEPT_MAX, JOBS_AT_ONCE, JOBS_AT_ONCE_MAX, KEEP_LOADED, KEEP_LOADED_MAX,
    PASS_TIMEOUT, QUEUE, QUEUE_MAX, TranscribeConfig, WINDOW, WINDOW_MIN,
};

/// Samples in memory as a [`Pcm`].
pub struct Samples {
    rate: u32,
    data: Vec<f32>,
    at: usize,
}

impl Samples {
    pub fn new(rate: u32, data: Vec<f32>) -> Samples {
        Samples { rate, data, at: 0 }
    }
}

impl Pcm for Samples {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize> {
        let n = out.len().min(self.data.len() - self.at);
        out[..n].copy_from_slice(&self.data[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// Told a job's status as it changes: when it starts, after each window, and at its end.
pub type OnProgress = Box<dyn Fn(&JobStatus) + Send + Sync>;

/// Told a job's result once it ends: the transcript, or why there is none ([`CANCELLED`]
/// for one cancelled).
pub type OnDone = Box<dyn FnOnce(Result<Transcript, String>) + Send>;

/// A job as it is now.
#[derive(Debug, Clone, PartialEq)]
pub struct JobStatus {
    pub id: u64,
    /// The caller's own words for it (`voice:42`, a file's name), shown in lists.
    pub label: String,
    pub state: JobState,
    /// The language it runs in (`auto` until whisper has heard one).
    pub language: String,
    pub model: String,
    /// How far through its sound, 0 to 1 (0 while its length isn't known; 1 once done).
    pub progress: f32,
    /// The text so far: its last [`TEXT_SHOWN`] characters.
    pub text: String,
    /// Why it failed (or [`CANCELLED`]).
    pub error: Option<String>,
    pub queued_ms: i64,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    /// While it waits: how many are ahead of it (0: next).
    pub position: Option<usize>,
}

impl JobStatus {
    /// As JSON: `{id, label, state, language, model, progress, text, error, queued_ms,
    /// started_ms, ended_ms, position}`.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.label,
            "state": self.state.name(),
            "language": self.language,
            "model": self.model,
            "progress": self.progress,
            "text": self.text,
            "error": self.error,
            "queued_ms": self.queued_ms,
            "started_ms": self.started_ms,
            "ended_ms": self.ended_ms,
            "position": self.position,
        })
    }
}

/// What a job is asked to do.
#[derive(Debug, Clone, Default)]
pub struct Request {
    /// `en`, `es`, … (whisper's codes), or `auto`.
    pub language: String,
    /// One of the installed models; none: the default ([`Transcriber::resolve`]).
    pub model: Option<String>,
    /// The caller's own words for the job, shown in lists.
    pub label: String,
    /// The sound's length when known (ms), for the progress.
    pub duration_ms: Option<u64>,
    /// Names and words to spell right, given to whisper as its prompt.
    pub words: String,
}

/// A job waiting.
struct Job {
    status: JobStatus,
    model_path: PathBuf,
    duration_ms: Option<u64>,
    words: String,
    source: OpenPcm,
    on_progress: Option<OnProgress>,
    on_done: OnDone,
}

/// A job under way.
struct Active {
    status: JobStatus,
    stop: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    running: BTreeMap<u64, Active>,
    /// Those ended, oldest first ([`TranscribeConfig::finished_kept`] at most).
    finished: VecDeque<JobStatus>,
    /// The transcriber was let go: the job threads end.
    stopped: bool,
}

struct Shared {
    cfg: TranscribeConfig,
    st: Mutex<State>,
    /// Told when a job is queued, and when the transcriber is let go.
    wake: Condvar,
    loader: Loader,
    next_id: AtomicU64,
}

impl Shared {
    fn finish(&self, st: &mut State, s: JobStatus) {
        if self.cfg.finished_kept == 0 {
            return;
        }
        while st.finished.len() >= self.cfg.finished_kept {
            st.finished.pop_front();
        }
        st.finished.push_back(s);
    }
}

/// What lets the job threads go when the last [`Transcriber`] goes.
struct Handle(Arc<Shared>);

impl Drop for Handle {
    /// Jobs under way are stopped (each told [`CANCELLED`]), those waiting told that the
    /// transcriber stopped; the job threads end, and their worker processes with them.
    fn drop(&mut self) {
        let queued = {
            let mut g = self.0.st.lock_ok();
            g.stopped = true;
            for a in g.running.values() {
                a.stop.store(true, Ordering::Relaxed);
            }
            std::mem::take(&mut g.queue)
        };
        self.0.wake.notify_all();
        for j in queued {
            (j.on_done)(Err("the transcriber was stopped".to_owned()));
        }
    }
}

/// Transcripts on request (see the module's documentation). Cheap to clone: every clone
/// is the same queue and job threads, let go with the last one.
#[derive(Clone)]
pub struct Transcriber {
    h: Arc<Handle>,
}

impl std::fmt::Debug for Transcriber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transcriber")
            .field("models_dir", &self.h.0.cfg.models_dir)
            .finish_non_exhaustive()
    }
}

/// Milliseconds since 1970.
fn now_ms() -> i64 {
    idn_common::epoch::millis() as i64
}

impl Transcriber {
    /// Its job threads started (the models are loaded when a job needs them); the
    /// configuration's error, else.
    pub fn start(cfg: TranscribeConfig) -> Result<Transcriber, String> {
        Transcriber::start_with(cfg, Arc::new(load_whisper))
    }

    pub(crate) fn start_with(cfg: TranscribeConfig, loader: Loader) -> Result<Transcriber, String> {
        cfg.check()?;
        let threads = cfg.jobs_at_once;
        let sh = Arc::new(Shared {
            cfg,
            st: Mutex::default(),
            wake: Condvar::new(),
            loader,
            next_id: AtomicU64::new(1),
        });
        // (Made first: a thread that can't be started lets the others go with it.)
        let t = Transcriber {
            h: Arc::new(Handle(sh.clone())),
        };
        for n in 0..threads {
            let sh = sh.clone();
            std::thread::Builder::new()
                .name(format!("idn-transcribe-{n}"))
                .spawn(move || work(&sh))
                .map_err(|e| format!("the transcriber's threads: {e}"))?;
        }
        Ok(t)
    }

    /// Where its models are.
    pub fn models_dir(&self) -> &Path {
        &self.h.0.cfg.models_dir
    }

    /// The models installed now ([`installed_models`]).
    pub fn models(&self) -> Vec<InstalledModel> {
        installed_models(self.models_dir())
    }

    /// The language and model a request for `language` (`en`, `es`, … or `auto`) with
    /// `model` (none: the default) runs with: the language in lower case (`auto` with an
    /// English-only model is `en`), the model one installed that hears it. Why not, else:
    /// a language whisper doesn't know, a model not installed or that doesn't hear the
    /// language, or none installed that does, with what is installed.
    pub fn resolve(&self, language: &str, model: Option<&str>) -> Result<(String, String), String> {
        resolve_in(
            &self.models(),
            self.h.0.cfg.default_model.as_deref(),
            self.models_dir(),
            language,
            model,
        )
    }

    /// A job for `req` on the sound `source` opens: its number, or why it is refused (the
    /// language or model, [`resolve`](Self::resolve); the queue full). `on_progress` is
    /// told its status as it goes; `on_done` its result, once (on the job's thread).
    pub fn submit(
        &self,
        req: Request,
        source: OpenPcm,
        on_progress: Option<OnProgress>,
        on_done: OnDone,
    ) -> Result<u64, String> {
        let sh = &self.h.0;
        let (language, model) = self.resolve(&req.language, req.model.as_deref())?;
        let file = model_file(&model).ok_or_else(|| format!("model {model:?}: not one known"))?;
        let mut g = sh.st.lock_ok();
        if g.stopped {
            return Err("the transcriber is stopped".to_owned());
        }
        if g.queue.len() >= sh.cfg.queue {
            return Err(format!(
                "the transcription queue is full ({} waiting): try again later",
                g.queue.len()
            ));
        }
        let id = sh.next_id.fetch_add(1, Ordering::Relaxed);
        let position = g.queue.len();
        g.queue.push_back(Job {
            status: JobStatus {
                id,
                label: req.label,
                state: JobState::Queued,
                language,
                model,
                progress: 0.0,
                text: String::new(),
                error: None,
                queued_ms: now_ms(),
                started_ms: None,
                ended_ms: None,
                position: Some(position),
            },
            model_path: sh.cfg.models_dir.join(file),
            duration_ms: req.duration_ms,
            words: req.words,
            source,
            on_progress,
            on_done,
        });
        drop(g);
        sh.wake.notify_one();
        Ok(id)
    }

    /// Stops job `id`: one waiting is taken off the queue (told [`CANCELLED`] at once),
    /// one under way stops within about a second (told it then). Whether there was such
    /// a job not yet ended.
    pub fn cancel(&self, id: u64) -> bool {
        let sh = &self.h.0;
        let mut g = sh.st.lock_ok();
        if let Some(a) = g.running.get(&id) {
            a.stop.store(true, Ordering::Relaxed);
            return true;
        }
        let Some(i) = g.queue.iter().position(|j| j.status.id == id) else {
            return false;
        };
        let Some(job) = g.queue.remove(i) else {
            return false;
        };
        let Job {
            mut status,
            on_progress,
            on_done,
            ..
        } = job;
        status.state = JobState::Cancelled;
        status.error = Some(CANCELLED.to_owned());
        status.ended_ms = Some(now_ms());
        status.position = None;
        sh.finish(&mut g, status.clone());
        drop(g);
        if let Some(f) = &on_progress {
            f(&status);
        }
        on_done(Err(CANCELLED.to_owned()));
        true
    }

    /// Job `id` as it is now: waiting (with how many are ahead), under way, or ended (while
    /// it is among the last [`TranscribeConfig::finished_kept`]).
    pub fn status(&self, id: u64) -> Option<JobStatus> {
        let g = self.h.0.st.lock_ok();
        if let Some(a) = g.running.get(&id) {
            return Some(a.status.clone());
        }
        if let Some((i, j)) = g.queue.iter().enumerate().find(|(_, j)| j.status.id == id) {
            let mut s = j.status.clone();
            s.position = Some(i);
            return Some(s);
        }
        g.finished.iter().rev().find(|s| s.id == id).cloned()
    }

    /// Every job: those under way, those waiting in their order, then those ended, the
    /// newest first.
    pub fn jobs(&self) -> Vec<JobStatus> {
        let g = self.h.0.st.lock_ok();
        let mut out: Vec<JobStatus> = g.running.values().map(|a| a.status.clone()).collect();
        out.extend(g.queue.iter().enumerate().map(|(i, j)| {
            let mut s = j.status.clone();
            s.position = Some(i);
            s
        }));
        out.extend(g.finished.iter().rev().cloned());
        out
    }
}

/// As IDN Voice and the media library take one. Its clones are the same queue: one may
/// serve both, and the host's other callers.
impl shared::Transcriber for Transcriber {
    fn models(&self) -> Vec<shared::TranscriberModel> {
        Transcriber::models(self)
            .into_iter()
            .map(|m| shared::TranscriberModel {
                name: m.name,
                english_only: m.english_only,
            })
            .collect()
    }

    fn resolve(&self, language: &str, model: Option<&str>) -> Result<(String, String), String> {
        Transcriber::resolve(self, language, model)
    }

    fn submit(&self, job: shared::TranscribeJob) -> Result<u64, String> {
        let progress = job.progress;
        Transcriber::submit(
            self,
            Request {
                language: job.language,
                model: Some(job.model),
                label: job.label,
                duration_ms: job.duration_ms,
                words: String::new(),
            },
            job.source,
            // (The asker is told only while the job runs: its own state says the rest.)
            Some(Box::new(move |s: &JobStatus| {
                if s.state == JobState::Running {
                    progress(s.progress, &s.text);
                }
            })),
            job.done,
        )
    }

    fn cancel(&self, id: u64) -> bool {
        Transcriber::cancel(self, id)
    }
}

#[cfg(test)]
mod tests;
