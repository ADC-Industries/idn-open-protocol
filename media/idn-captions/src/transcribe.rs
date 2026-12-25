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

use crate::engine::{NoWorker, Whisper, open_whisper};
use crate::sound::heard;
use crate::whisper::{PassParams, Segment, known_language};
use crate::{
    EngineConfig, MODEL_LIST, Priority, RATE, STOPPED, already_checked, left_out, model_file,
    model_pin, model_speaks, noise, say_once, to_16k,
};
use idn_common::speech;
use idn_common::sync::LockOk as _;
use idn_voice_audio::transcribe as shared;
use idn_voice_audio::transcribe::{AUTO, tail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub use idn_voice_audio::transcribe::{
    CANCELLED, JobState, OpenPcm, Pcm, TEXT_SHOWN, Transcript, TranscriptSegment,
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

/// A model in the models folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledModel {
    /// Its name in [`MODEL_LIST`] (`base.en`, `small`…).
    pub name: String,
    /// It hears English only (`.en`).
    pub english_only: bool,
    /// Its file's size.
    pub bytes: u64,
}

/// The models of [`MODEL_LIST`] whose files are in `dir` (`ggml-NAME.bin`), in that list's
/// order. A file is checked against its pinned hash only when a job first loads it.
pub fn installed_models(dir: &Path) -> Vec<InstalledModel> {
    MODEL_LIST
        .iter()
        .filter_map(|(name, _, _)| {
            let m = std::fs::metadata(dir.join(model_file(name)?)).ok()?;
            m.is_file().then(|| InstalledModel {
                name: (*name).to_owned(),
                english_only: name.ends_with(".en"),
                bytes: m.len(),
            })
        })
        .collect()
}

/// The model taken when a request names none and the configuration has no default (or
/// its default isn't installed or doesn't hear the language): the first installed of
/// these. A transcript is background work, so a model that is accurate but still fits a
/// CPU (`small`) comes before the faster ones; the large ones only when nothing else is
/// there, as on a CPU they take several times the sound's length.
const ENGLISH_ORDER: [&str; 9] = [
    "small.en",
    "base.en",
    "medium.en",
    "small",
    "base",
    "medium",
    "large-v3-turbo",
    "tiny.en",
    "tiny",
];
const OTHER_ORDER: [&str; 5] = ["small", "base", "medium", "large-v3-turbo", "tiny"];

/// [`TranscribeConfig::jobs_at_once`]'s default, and its range.
pub const JOBS_AT_ONCE: usize = 1;
pub const JOBS_AT_ONCE_MAX: usize = 8;
/// [`TranscribeConfig::queue`]'s default, and its range.
pub const QUEUE: usize = 256;
pub const QUEUE_MAX: usize = 100_000;
/// [`TranscribeConfig::window`]'s default (whisper's most), and its least.
pub const WINDOW: Duration = Duration::from_secs(30);
pub const WINDOW_MIN: Duration = Duration::from_secs(5);
/// [`TranscribeConfig::keep_loaded`]'s default, and its most.
pub const KEEP_LOADED: Duration = Duration::from_secs(60);
pub const KEEP_LOADED_MAX: Duration = Duration::from_secs(3600);
/// [`TranscribeConfig::finished_kept`]'s default, and its most.
pub const FINISHED_KEPT: usize = 256;
pub const FINISHED_KEPT_MAX: usize = 10_000;
/// How long a window of whisper's may take by default ([`EngineConfig::worker_timeout`]
/// in [`TranscribeConfig::engine`]): 30 s of speech at the lowest priority on a busy CPU.
pub const PASS_TIMEOUT: Duration = Duration::from_secs(300);

/// The settings of a [`Transcriber`], each with its default ([`TranscribeConfig::new`])
/// and range ([`TranscribeConfig::check`]).
#[derive(Debug, Clone)]
pub struct TranscribeConfig {
    /// Where the models are (`ggml-NAME.bin`): the folder `idn captions --models-dir`
    /// downloads into, by default `models` in IDN's state folder.
    pub models_dir: PathBuf,
    /// The model taken when a request names none (when installed and it hears the
    /// language); none: the first installed of a fixed order (`small.en`, `base.en`, …).
    pub default_model: Option<String>,
    /// Jobs run at once, 1 to [`JOBS_AT_ONCE_MAX`] ([`JOBS_AT_ONCE`]): each its own
    /// whisper, its own worker process and the model's memory again.
    pub jobs_at_once: usize,
    /// Jobs waiting at most, 1 to [`QUEUE_MAX`] ([`QUEUE`]); past it a submit is refused.
    pub queue: usize,
    /// The sound whisper hears in one pass, [`WINDOW_MIN`] to [`WINDOW`] (30 s, whisper's
    /// most and the default).
    pub window: Duration,
    /// How long a job's model stays loaded after it, for the next job (none: let go at
    /// once), at most [`KEEP_LOADED_MAX`] ([`KEEP_LOADED`]).
    pub keep_loaded: Duration,
    /// Jobs ended kept for [`Transcriber::status`] and [`Transcriber::jobs`], 0 to
    /// [`FINISHED_KEPT_MAX`] ([`FINISHED_KEPT`]).
    pub finished_kept: usize,
    /// How whisper runs: its priority ([`Priority::Lowest`] by default: the worker at the
    /// idle priority class, nice 19), the worker program, the GPU, CPU threads, how long a
    /// pass may take ([`PASS_TIMEOUT`]) and the level below which sound is quiet (a window
    /// with nothing louder isn't passed to whisper). Its language, words and caption
    /// timings are not used: each request has its own.
    pub engine: EngineConfig,
}

impl TranscribeConfig {
    /// The defaults, the models in `models_dir`.
    pub fn new(models_dir: PathBuf) -> TranscribeConfig {
        TranscribeConfig {
            models_dir,
            default_model: None,
            jobs_at_once: JOBS_AT_ONCE,
            queue: QUEUE,
            window: WINDOW,
            keep_loaded: KEEP_LOADED,
            finished_kept: FINISHED_KEPT,
            engine: EngineConfig {
                priority: Priority::Lowest,
                worker_timeout: PASS_TIMEOUT,
                ..EngineConfig::default()
            },
        }
    }

    /// Each value within its range: why not, else.
    pub fn check(&self) -> Result<(), String> {
        if !(1..=JOBS_AT_ONCE_MAX).contains(&self.jobs_at_once) {
            return Err(format!("jobs_at_once: 1 to {JOBS_AT_ONCE_MAX}"));
        }
        if !(1..=QUEUE_MAX).contains(&self.queue) {
            return Err(format!("queue: 1 to {QUEUE_MAX}"));
        }
        if !(WINDOW_MIN..=WINDOW).contains(&self.window) {
            return Err(format!(
                "window: {} s to {} s",
                WINDOW_MIN.as_secs(),
                WINDOW.as_secs()
            ));
        }
        if self.keep_loaded > KEEP_LOADED_MAX {
            return Err(format!(
                "keep_loaded: at most {} s",
                KEEP_LOADED_MAX.as_secs()
            ));
        }
        if self.finished_kept > FINISHED_KEPT_MAX {
            return Err(format!("finished_kept: at most {FINISHED_KEPT_MAX}"));
        }
        if !(Duration::from_secs(10)..=Duration::from_secs(3600))
            .contains(&self.engine.worker_timeout)
        {
            return Err("engine.worker_timeout: 10 s to 3600 s".to_owned());
        }
        if let Some(m) = &self.default_model
            && model_file(m).is_none()
        {
            return Err(format!("default_model {m:?}: one of {}", speech::names()));
        }
        Ok(())
    }
}

/// whisper as a job runs it: in a worker process or in this one (or, in tests, a fake).
pub(crate) trait Passes: Send {
    fn run_pass(
        &mut self,
        p: &PassParams,
        audio: &[f32],
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<Segment>, String>;
}

impl Passes for Whisper {
    fn run_pass(
        &mut self,
        p: &PassParams,
        audio: &[f32],
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<Segment>, String> {
        self.pass(p, audio, Some(stop))
    }
}

/// How a job's model is loaded: its name, its file, how whisper runs, and the job's stop.
pub(crate) type Loader = Arc<
    dyn Fn(&str, &Path, &EngineConfig, &AtomicBool) -> Result<Box<dyn Passes>, String>
        + Send
        + Sync,
>;

/// The model `name` at `path`, checked against its pinned hash (once; a marker beside it
/// after), loaded where `cfg` says: in a worker process at its priority, never in this
/// process instead unless [`Priority::Normal`] is asked.
fn load_whisper(
    name: &str,
    path: &Path,
    cfg: &EngineConfig,
    stop: &AtomicBool,
) -> Result<Box<dyn Passes>, String> {
    let pin = model_pin(name).ok_or_else(|| format!("model {name:?}: no pinned hash"))?;
    match already_checked(path, pin, stop) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "{}: not the model as downloaded (its size or SHA-256 differs); download it again",
                path.display()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(CANCELLED.to_owned()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let o = open_whisper(path, cfg, NoWorker::Fail)?;
    if let Some(note) = &o.note {
        say_once(note);
    }
    Ok(Box::new(o.whisper))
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

/// [`Transcriber::resolve`] over the models `installed` (in `dir`), `default` the
/// configuration's.
fn resolve_in(
    installed: &[InstalledModel],
    default: Option<&str>,
    dir: &Path,
    language: &str,
    model: Option<&str>,
) -> Result<(String, String), String> {
    let lang = language.trim().to_ascii_lowercase();
    if lang.is_empty() {
        return Err("language: a code (en, es, …) or auto".to_owned());
    }
    if lang != AUTO && !known_language(&lang) {
        return Err(format!(
            "language {lang:?}: not one whisper knows (en, es, … or auto)"
        ));
    }
    let listed = || {
        installed
            .iter()
            .map(|m| {
                if m.english_only {
                    format!("{} (English only)", m.name)
                } else {
                    m.name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    if installed.is_empty() {
        return Err(format!(
            "no whisper model is installed (none in {}: ggml-NAME.bin, NAME one of {})",
            dir.display(),
            speech::names()
        ));
    }
    // `auto` with an English-only model can only be English.
    let fit = |m: &InstalledModel| m.english_only.then(|| "en".to_owned());
    if let Some(name) = model.map(str::trim).filter(|m| !m.is_empty()) {
        let Some(m) = installed.iter().find(|m| m.name == name) else {
            return Err(format!(
                "model {name:?} isn't installed here; installed: {}",
                listed()
            ));
        };
        if lang != AUTO && !model_speaks(&m.name, &lang) {
            return Err(format!(
                "model {name} hears English only, not {lang:?}; installed: {}",
                listed()
            ));
        }
        let lang = if lang == AUTO {
            fit(m).unwrap_or(lang)
        } else {
            lang
        };
        return Ok((lang, m.name.clone()));
    }
    let hears = |name: &str| {
        installed
            .iter()
            .find(|m| m.name == name && (lang == AUTO || model_speaks(&m.name, &lang)))
    };
    let order: &[&str] = if lang == "en" || lang == AUTO {
        &ENGLISH_ORDER
    } else {
        &OTHER_ORDER
    };
    // (`auto` prefers a model that hears every language: an English-only one would hear
    // Spanish as English.)
    let chosen = default
        .and_then(hears)
        .or_else(|| {
            (lang == AUTO)
                .then(|| OTHER_ORDER.iter().find_map(|n| hears(n)))
                .flatten()
        })
        .or_else(|| order.iter().find_map(|n| hears(n)));
    match chosen {
        Some(m) => {
            let lang = if lang == AUTO {
                fit(m).unwrap_or(lang)
            } else {
                lang
            };
            Ok((lang, m.name.clone()))
        }
        None => Err(format!(
            "no installed model hears {lang:?} (English-only models hear only en); installed: {}",
            listed()
        )),
    }
}

/// A model loaded on a job thread, kept for the next job a while.
struct Loaded {
    model: String,
    passes: Box<dyn Passes>,
    /// Its last use.
    since: Instant,
    /// Loaded for the job under way (not kept from an earlier one).
    fresh: bool,
}

/// A job thread: takes the next job, runs it, tells its end; a model kept loaded is let
/// go once [`TranscribeConfig::keep_loaded`] passes without a job.
fn work(sh: &Arc<Shared>) {
    let mut loaded: Option<Loaded> = None;
    loop {
        let (job, stop) = {
            let mut g = sh.st.lock_ok();
            loop {
                if g.stopped {
                    return;
                }
                if let Some(mut j) = g.queue.pop_front() {
                    for (i, w) in g.queue.iter_mut().enumerate() {
                        w.status.position = Some(i);
                    }
                    let stop = Arc::new(AtomicBool::new(false));
                    j.status.state = JobState::Running;
                    j.status.started_ms = Some(now_ms());
                    j.status.position = None;
                    g.running.insert(
                        j.status.id,
                        Active {
                            status: j.status.clone(),
                            stop: stop.clone(),
                        },
                    );
                    break (j, stop);
                }
                let wait = match &loaded {
                    Some(l) => sh.cfg.keep_loaded.saturating_sub(l.since.elapsed()),
                    None => Duration::from_secs(3600),
                };
                if loaded.is_some() && wait.is_zero() {
                    // (A worker is let go on a thread of its own: nothing waits here.)
                    loaded = None;
                    continue;
                }
                g = sh
                    .wake
                    .wait_timeout(g, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        let Job {
            status,
            model_path,
            duration_ms,
            words,
            source,
            on_progress,
            on_done,
        } = job;
        let id = status.id;
        if let Some(f) = &on_progress {
            f(&status);
        }
        let mut told = |progress: f32, text: &str| {
            let now = {
                let mut g = sh.st.lock_ok();
                let Some(a) = g.running.get_mut(&id) else {
                    return;
                };
                a.status.progress = progress;
                a.status.text = tail(text, TEXT_SHOWN);
                a.status.clone()
            };
            if let Some(f) = &on_progress {
                f(&now);
            }
        };
        let job = Run {
            model: &status.model,
            model_path: &model_path,
            language: &status.language,
            duration_ms,
            words: &words,
            stop: &stop,
        };
        // (Stopped as its last pass ended: cancelled all the same, as its asker was told
        // it would be.)
        let r = match run(sh, &mut loaded, &job, source, &mut told) {
            Ok(_) if stop.load(Ordering::Relaxed) => Err(CANCELLED.to_owned()),
            Ok(t) => Ok(t),
            Err(e) if stop.load(Ordering::Relaxed) || e == STOPPED => Err(CANCELLED.to_owned()),
            Err(e) => Err(e),
        };
        let ended = {
            let mut g = sh.st.lock_ok();
            let mut s = g.running.remove(&id).map_or(status, |a| a.status);
            s.ended_ms = Some(now_ms());
            match &r {
                Ok(t) => {
                    s.state = JobState::Done;
                    s.progress = 1.0;
                    s.language = t.language.clone();
                    s.text = tail(&t.text, TEXT_SHOWN);
                }
                Err(e) if e == CANCELLED => {
                    s.state = JobState::Cancelled;
                    s.error = Some(e.clone());
                }
                Err(e) => {
                    s.state = JobState::Failed;
                    s.error = Some(e.clone());
                }
            }
            sh.finish(&mut g, s.clone());
            s
        };
        if let Some(f) = &on_progress {
            f(&ended);
        }
        on_done(r);
    }
}

/// What one job is: its model, language, length, prompt words and stop.
struct Run<'a> {
    model: &'a str,
    model_path: &'a Path,
    language: &'a str,
    duration_ms: Option<u64>,
    words: &'a str,
    stop: &'a Arc<AtomicBool>,
}

/// The previous text given to whisper with each window, at most this many characters (its
/// end): it carries names and the sentence under way across windows.
const PROMPT_CHARS: usize = 200;

/// A segment ending this close to its window's end (ms) may have been cut by it.
const EDGE_MS: i64 = 1000;

/// `out` filled from `src` as far as it goes: fewer only at its end.
fn fill_all(src: &mut dyn Pcm, out: &mut [f32]) -> io::Result<usize> {
    let mut n = 0;
    while n < out.len() {
        let k = src.fill(&mut out[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// One job: its sound read a window at a time (whisper hears 16 kHz) and passed to whisper
/// (the model kept in `loaded` from an earlier job, else loaded now), `told` its progress
/// after each window.
fn run(
    sh: &Shared,
    loaded: &mut Option<Loaded>,
    job: &Run<'_>,
    source: OpenPcm,
    told: &mut dyn FnMut(f32, &str),
) -> Result<Transcript, String> {
    let mut src = source().map_err(|e| format!("its sound: {e}"))?;
    let rate = src.rate();
    if !(1000..=768_000).contains(&rate) {
        return Err(format!("its sound's rate {rate} Hz isn't one taken"));
    }
    let r16 = RATE as usize;
    let window = ((sh.cfg.window.as_millis() as usize) * r16 / 1000).clamp(r16, 30 * r16);
    // whisper needs a second at least; a shorter window is padded with quiet.
    let least = r16 + r16 / 10;
    let quiet = sh.cfg.engine.quiet;
    let mut buf: Vec<f32> = Vec::with_capacity(window + r16);
    // One second of the source at a time (its rate's worth of samples: 16 000 at 16 kHz).
    let mut chunk = vec![0f32; rate as usize];
    // Samples at 16 kHz before `buf`'s first, and of the source read in all.
    let (mut at, mut read) = (0u64, 0u64);
    let mut done = false;
    let mut lang = job.language.to_owned();
    let mut text = String::new();
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    let mut passes = 0u32;
    told(0.0, "");
    loop {
        while !done && buf.len() < window {
            if job.stop.load(Ordering::Relaxed) {
                return Err(CANCELLED.to_owned());
            }
            let n = fill_all(&mut *src, &mut chunk).map_err(|e| format!("its sound: {e}"))?;
            read += n as u64;
            if n > 0 {
                buf.extend(to_16k(&chunk[..n], rate));
            }
            if n < chunk.len() {
                done = true;
            }
        }
        if buf.is_empty() {
            break;
        }
        if job.stop.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_owned());
        }
        let take = buf.len().min(window);
        let last = done && take == buf.len();
        let at_ms = (at * 1000 / RATE as u64) as i64;
        let take_ms = (take as u64 * 1000 / RATE as u64) as i64;
        let speech = heard(&buf[..take], quiet);
        let advance = if !speech {
            // Only quiet: not passed. Its last half second stays (a word may start there).
            if last {
                take
            } else {
                take.saturating_sub(r16 / 2).max(1)
            }
        } else {
            let mut padded;
            let audio: &[f32] = if take < least {
                padded = buf[..take].to_vec();
                padded.resize(least, 0.0);
                &padded
            } else {
                &buf[..take]
            };
            let previous = tail(&text, PROMPT_CHARS);
            let p = PassParams {
                threads: sh.cfg.engine.threads,
                lang: lang.clone(),
                prompt: [job.words.trim(), previous.trim()]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
                max_tokens: None,
                temperature_inc: None,
                timestamps: true,
            };
            let mut segs = pass(sh, loaded, job, &p, audio, passes == 0)?;
            passes += 1;
            for s in &mut segs {
                s.start_ms = s.start_ms.clamp(0, take_ms);
                s.end_ms = s.end_ms.clamp(s.start_ms, take_ms);
            }
            // The window's last segment, ending at its end, may be cut there: unless the
            // sound ends here, the next window starts where it starts and hears it whole.
            let mut advance = take;
            if !last
                && segs.len() >= 2
                && let Some(cut) = segs.last()
                && cut.end_ms >= take_ms - EDGE_MS
            {
                let from = cut.start_ms as usize * r16 / 1000;
                if from >= r16 && from < take {
                    advance = from;
                    segs.pop();
                }
            }
            for s in segs {
                if lang == AUTO && !s.lang.is_empty() && !noise(&s.text) {
                    // Heard once: the rest is passed in that language.
                    lang = s.lang.clone();
                }
                if left_out(&s).0.is_some() || noise(&s.text) {
                    continue;
                }
                let words = s.text.split_whitespace().collect::<Vec<_>>().join(" ");
                if words.is_empty() {
                    continue;
                }
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&words);
                segments.push(TranscriptSegment {
                    start_ms: (at_ms + s.start_ms) as u64,
                    end_ms: (at_ms + s.end_ms) as u64,
                    text: words,
                });
            }
            advance
        };
        buf.drain(..advance);
        at += advance as u64;
        let progress = match job.duration_ms.filter(|d| *d > 0) {
            Some(d) => ((at * 1000 / RATE as u64) as f64 / d as f64).min(0.99) as f32,
            None => 0.0,
        };
        told(progress, &text);
    }
    Ok(Transcript {
        language: lang,
        model: job.model.to_owned(),
        made_ms: now_ms(),
        duration_ms: read * 1000 / u64::from(rate),
        text,
        segments,
    })
}

/// One window through whisper: the job's model loaded first when it isn't (kept for the
/// next). A model kept from an earlier job whose worker has ended since fails the job's
/// first pass: that one is tried once more with the model loaded afresh. Any other
/// failure fails the job, and the model is let go (the next job loads it afresh, in a
/// worker of its own).
fn pass(
    sh: &Shared,
    loaded: &mut Option<Loaded>,
    job: &Run<'_>,
    p: &PassParams,
    audio: &[f32],
    first: bool,
) -> Result<Vec<Segment>, String> {
    let mut tried_again = false;
    loop {
        if loaded.as_ref().is_none_or(|l| l.model != job.model) {
            *loaded = None;
            let stop: &AtomicBool = job.stop;
            let passes = (sh.loader)(job.model, job.model_path, &sh.cfg.engine, stop)?;
            *loaded = Some(Loaded {
                model: job.model.to_owned(),
                passes,
                since: Instant::now(),
                fresh: true,
            });
        }
        let Some(l) = loaded.as_mut() else {
            return Err("whisper: no model".to_owned());
        };
        let r = l.passes.run_pass(p, audio, job.stop);
        let fresh = std::mem::replace(&mut l.fresh, false);
        l.since = Instant::now();
        match r {
            Ok(segs) => return Ok(segs),
            Err(_) if job.stop.load(Ordering::Relaxed) => {
                *loaded = None;
                return Err(CANCELLED.to_owned());
            }
            Err(e) => {
                *loaded = None;
                if first && !fresh && !tried_again {
                    tried_again = true;
                    continue;
                }
                return Err(format!("whisper: {e}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A whisper stand-in: each pass reads the second it starts at from the sound (each
    /// second of the test's sound holds its own number) and says one segment every four
    /// seconds of what it was given, the last one running to the window's end.
    struct Fake {
        /// Passes before it "ends" (an error as a dead worker gives); none: never.
        dies_after: Option<u32>,
        passes: u32,
        /// Held while set: each pass waits for it (a job kept under way).
        gate: Arc<(Mutex<bool>, Condvar)>,
        /// The languages it was asked for, in order.
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl Passes for Fake {
        fn run_pass(
            &mut self,
            p: &PassParams,
            audio: &[f32],
            stop: &Arc<AtomicBool>,
        ) -> Result<Vec<Segment>, String> {
            {
                let (held, cv) = &*self.gate;
                let mut g = held.lock_ok();
                while *g {
                    if stop.load(Ordering::Relaxed) {
                        return Err(STOPPED.to_owned());
                    }
                    g = cv
                        .wait_timeout(g, Duration::from_millis(10))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
            self.asked.lock_ok().push(p.lang.clone());
            self.passes += 1;
            if self.dies_after.is_some_and(|n| self.passes > n) {
                return Err("it ended (killed)".to_owned());
            }
            let r = RATE as usize;
            let len_ms = (audio.len() * 1000 / r) as i64;
            let mut out = Vec::new();
            let mut start = 0i64;
            while start < len_ms {
                let end = (start + 4000).min(len_ms);
                let i = (start as usize * r / 1000 + r / 2).min(audio.len() - 1);
                // (Each second is 0.1 + its number / 1000: the number read back.)
                let second = ((audio[i] - 0.1) * 1000.0).round() as i64;
                out.push(Segment {
                    text: format!(" s{second}"),
                    probs: vec![0.9; 4],
                    start_ms: start,
                    end_ms: end,
                    lang: if p.lang == AUTO {
                        "es".to_owned()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                });
                start = end;
            }
            Ok(out)
        }
    }

    /// `secs` seconds at 16 kHz, each second holding its own number (0.1 + n / 1000).
    fn numbered(secs: usize) -> Vec<f32> {
        (0..secs * RATE as usize)
            .map(|i| 0.1 + (i / RATE as usize) as f32 / 1000.0)
            .collect()
    }

    struct Rig {
        t: Transcriber,
        gate: Arc<(Mutex<bool>, Condvar)>,
        asked: Arc<Mutex<Vec<String>>>,
        _dir: idn_common::testing::TempDir,
    }

    /// A transcriber with fake models `base.en` and `small` installed and `fake` as
    /// whisper (its job's first model load dies after `dies_after` passes).
    fn rig(window_s: u64, queue: usize, dies_after: Option<u32>) -> Rig {
        let dir = idn_common::testing::TempDir::new("captions-transcribe");
        for m in ["base.en", "small"] {
            std::fs::write(dir.join(model_file(m).unwrap()), b"fake").unwrap();
        }
        let mut cfg = TranscribeConfig::new(dir.to_path_buf());
        cfg.window = Duration::from_secs(window_s);
        cfg.queue = queue;
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let loads = Arc::new(AtomicU64::new(0));
        let (g, a) = (gate.clone(), asked.clone());
        let loader: Loader = Arc::new(
            move |_: &str,
                  _: &Path,
                  _: &EngineConfig,
                  _: &AtomicBool|
                  -> Result<Box<dyn Passes>, String> {
                let first = loads.fetch_add(1, Ordering::Relaxed) == 0;
                Ok(Box::new(Fake {
                    dies_after: dies_after.filter(|_| first),
                    passes: 0,
                    gate: g.clone(),
                    asked: a.clone(),
                }))
            },
        );
        Rig {
            t: Transcriber::start_with(cfg, loader).unwrap(),
            gate,
            asked,
            _dir: dir,
        }
    }

    fn hold(gate: &Arc<(Mutex<bool>, Condvar)>, on: bool) {
        *gate.0.lock_ok() = on;
        gate.1.notify_all();
    }

    /// A job submitted: its number and where its result comes.
    fn ask(
        t: &Transcriber,
        lang: &str,
        secs: usize,
        rate: u32,
    ) -> (u64, mpsc::Receiver<Result<Transcript, String>>) {
        let (tx, rx) = mpsc::channel();
        let samples = numbered(secs);
        let data = if rate == RATE {
            samples
        } else {
            // (The same seconds at `rate`: each sample repeated.)
            let k = (rate / RATE) as usize;
            samples
                .iter()
                .flat_map(|x| std::iter::repeat_n(*x, k))
                .collect()
        };
        let id = t
            .submit(
                Request {
                    language: lang.into(),
                    label: format!("{secs} s"),
                    duration_ms: Some(secs as u64 * 1000),
                    ..Default::default()
                },
                Box::new(move || Ok(Box::new(Samples::new(rate, data)) as Box<dyn Pcm>)),
                None,
                Box::new(move |r| {
                    let _ = tx.send(r);
                }),
            )
            .unwrap();
        (id, rx)
    }

    fn result(rx: &mpsc::Receiver<Result<Transcript, String>>) -> Result<Transcript, String> {
        rx.recv_timeout(Duration::from_secs(20)).expect("a result")
    }

    /// A long sound is heard a window at a time; a segment cut by a window's end is heard
    /// again whole from the next window's start, so each segment's time is right in the
    /// whole sound, none twice, none missing.
    #[test]
    fn long_sound_is_heard_in_windows_with_times_from_its_start() {
        let r = rig(10, 16, None);
        // 25 s at 48 kHz: windows of 10 s.
        let (_, rx) = ask(&r.t, "en", 25, 48_000);
        let t = result(&rx).unwrap();
        assert_eq!((t.language.as_str(), t.model.as_str()), ("en", "base.en"));
        assert_eq!(t.duration_ms, 25_000);
        let got: Vec<(u64, u64, &str)> = t
            .segments
            .iter()
            .map(|s| (s.start_ms, s.end_ms, s.text.as_str()))
            .collect();
        // Windows [0, 10): s0, s4 kept, s8 cut → [8, 18): s8, s12, s16 cut → [16, 25):
        // s16, s20, s24 (the end).
        assert_eq!(
            got,
            [
                (0, 4000, "s0"),
                (4000, 8000, "s4"),
                (8000, 12_000, "s8"),
                (12_000, 16_000, "s12"),
                (16_000, 20_000, "s16"),
                (20_000, 24_000, "s20"),
                (24_000, 25_000, "s24"),
            ]
        );
        assert_eq!(t.text, "s0 s4 s8 s12 s16 s20 s24");
        // A short sound is one window; quiet is not passed at all.
        let (_, rx) = ask(&r.t, "en", 2, RATE);
        assert_eq!(result(&rx).unwrap().text, "s0");
        let before = r.asked.lock_ok().len();
        let (tx, rx) = mpsc::channel();
        r.t.submit(
            Request {
                language: "en".into(),
                ..Default::default()
            },
            Box::new(|| {
                Ok(Box::new(Samples::new(RATE, vec![0.0; 40 * RATE as usize])) as Box<dyn Pcm>)
            }),
            None,
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        )
        .unwrap();
        let quiet = result(&rx).unwrap();
        assert!(quiet.text.is_empty() && quiet.segments.is_empty());
        assert_eq!(quiet.duration_ms, 40_000);
        assert_eq!(r.asked.lock_ok().len(), before);
    }

    /// `auto` is passed as asked until whisper says what it heard; then the rest is passed
    /// in that language, and the transcript says it.
    #[test]
    fn auto_takes_the_language_whisper_heard() {
        let r = rig(10, 16, None);
        let (_, rx) = ask(&r.t, "auto", 15, RATE);
        let t = result(&rx).unwrap();
        // (`auto` takes a model that hears every language.)
        assert_eq!((t.language.as_str(), t.model.as_str()), ("es", "small"));
        assert_eq!(*r.asked.lock_ok(), ["auto", "es"]);
    }

    /// A language or model not installed is refused at once, saying what is; `auto` with
    /// only English-only models is English.
    #[test]
    fn languages_and_models_not_installed_are_refused_with_what_is() {
        let dir = Path::new("/models");
        let m = |name: &str| InstalledModel {
            name: name.into(),
            english_only: name.ends_with(".en"),
            bytes: 1,
        };
        let english = [m("base.en")];
        assert_eq!(
            resolve_in(&english, None, dir, " EN ", None).unwrap(),
            ("en".to_owned(), "base.en".to_owned())
        );
        assert_eq!(
            resolve_in(&english, None, dir, "auto", None).unwrap(),
            ("en".to_owned(), "base.en".to_owned())
        );
        let e = resolve_in(&english, None, dir, "es", None).unwrap_err();
        assert!(e.contains("base.en (English only)"), "{e}");
        let e = resolve_in(&english, None, dir, "en", Some("small")).unwrap_err();
        assert!(
            e.contains("isn't installed") && e.contains("base.en"),
            "{e}"
        );
        let e = resolve_in(&english, None, dir, "xx", None).unwrap_err();
        assert!(e.contains("not one whisper knows"), "{e}");
        let e = resolve_in(&[], None, dir, "en", None).unwrap_err();
        assert!(e.contains("no whisper model is installed"), "{e}");
        // Spanish: a multilingual model; English: the English one first, unless the
        // default says otherwise; a model named that can't hear the language: refused.
        let both = [m("base.en"), m("small"), m("medium")];
        assert_eq!(resolve_in(&both, None, dir, "es", None).unwrap().1, "small");
        assert_eq!(
            resolve_in(&both, None, dir, "en", None).unwrap().1,
            "base.en"
        );
        assert_eq!(
            resolve_in(&both, Some("medium"), dir, "en", None)
                .unwrap()
                .1,
            "medium"
        );
        assert_eq!(
            resolve_in(&both, Some("base.en"), dir, "es", None)
                .unwrap()
                .1,
            "small"
        );
        assert!(resolve_in(&both, None, dir, "es", Some("base.en")).is_err());
        assert_eq!(
            resolve_in(&both, None, dir, "es", Some("medium")).unwrap(),
            ("es".to_owned(), "medium".to_owned())
        );
        // The models folder read as files are there.
        let r = rig(10, 16, None);
        let names: Vec<String> = r.t.models().into_iter().map(|m| m.name).collect();
        assert_eq!(names, ["base.en", "small"]);
        assert!(r.t.resolve("fr", None).is_ok());
        let mut cfg = TranscribeConfig::new(PathBuf::from("/m"));
        assert!(cfg.check().is_ok());
        cfg.jobs_at_once = 0;
        assert!(cfg.check().is_err());
        cfg.jobs_at_once = 1;
        cfg.window = Duration::from_secs(31);
        assert!(cfg.check().is_err());
        cfg.window = WINDOW;
        cfg.default_model = Some("huge".into());
        assert!(cfg.check().is_err());
    }

    /// One job at a time, the rest waiting in order (as many as the queue holds); one
    /// waiting is cancelled at once, one under way within its pass.
    #[test]
    fn jobs_wait_their_turn_and_are_cancelled() {
        let r = rig(10, 2, None);
        hold(&r.gate, true);
        let (a, ra) = ask(&r.t, "en", 3, RATE);
        // (The first is under way, held in its pass.)
        let end = Instant::now() + Duration::from_secs(10);
        while r.t.status(a).is_none_or(|s| s.state != JobState::Running) {
            assert!(Instant::now() < end, "under way");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (b, rb) = ask(&r.t, "en", 3, RATE);
        let (c, rc) = ask(&r.t, "en", 3, RATE);
        assert_eq!(r.t.status(b).unwrap().position, Some(0));
        assert_eq!(r.t.status(c).unwrap().position, Some(1));
        // Full: refused.
        let e =
            r.t.submit(
                Request {
                    language: "en".into(),
                    ..Default::default()
                },
                Box::new(|| Ok(Box::new(Samples::new(RATE, vec![])) as Box<dyn Pcm>)),
                None,
                Box::new(|_| {}),
            )
            .unwrap_err();
        assert!(e.contains("queue is full"), "{e}");
        // Waiting: off the queue at once.
        assert!(r.t.cancel(b));
        assert_eq!(result(&rb).unwrap_err(), CANCELLED);
        assert_eq!(r.t.status(b).unwrap().state, JobState::Cancelled);
        assert_eq!(r.t.status(c).unwrap().position, Some(0));
        // Under way: stopped in its pass.
        assert!(r.t.cancel(a));
        assert_eq!(result(&ra).unwrap_err(), CANCELLED);
        hold(&r.gate, false);
        assert_eq!(result(&rc).unwrap().text, "s0");
        assert!(!r.t.cancel(c), "ended already");
        let states: Vec<&str> = r.t.jobs().iter().map(|s| s.state.name()).collect();
        assert_eq!(states, ["done", "cancelled", "cancelled"]);
    }

    /// whisper's worker ending during a job fails that job with why; the next job loads
    /// the model afresh and runs.
    #[test]
    fn a_worker_that_ends_fails_its_job_and_the_next_runs() {
        let r = rig(10, 16, Some(1));
        let (a, ra) = ask(&r.t, "en", 25, RATE);
        let (_, rb) = ask(&r.t, "en", 3, RATE);
        let e = result(&ra).unwrap_err();
        assert!(e.contains("it ended"), "{e}");
        let s = r.t.status(a).unwrap();
        assert_eq!(s.state, JobState::Failed);
        assert!(s.error.unwrap().contains("it ended"));
        assert_eq!(result(&rb).unwrap().text, "s0");
    }

    /// Letting the transcriber go tells the jobs still waiting.
    #[test]
    fn jobs_waiting_are_told_when_the_transcriber_goes() {
        let r = rig(10, 16, None);
        hold(&r.gate, true);
        let (_, ra) = ask(&r.t, "en", 3, RATE);
        let (_, rb) = ask(&r.t, "en", 3, RATE);
        let Rig { t, gate, .. } = r;
        drop(t);
        hold(&gate, false);
        assert_eq!(result(&rb).unwrap_err(), "the transcriber was stopped");
        assert!(result(&ra).is_err());
    }
    /// Handed to IDN Voice or the media library, it is the same queue: a job's sound goes
    /// in and its progress (only while it runs) and its transcript come out whole.
    #[test]
    fn a_job_through_the_shared_transcriber() {
        let r = rig(10, 16, None);
        let t: Arc<dyn shared::Transcriber> = Arc::new(r.t.clone());
        let models: Vec<(String, bool)> = t
            .models()
            .into_iter()
            .map(|m| (m.name, m.english_only))
            .collect();
        assert_eq!(
            models,
            [("base.en".to_owned(), true), ("small".to_owned(), false)]
        );
        assert_eq!(t.resolve("en", None), r.t.resolve("en", None));
        assert!(t.resolve("es", Some("base.en")).is_err());
        let told = Arc::new(Mutex::new(Vec::new()));
        let job = |done: mpsc::Sender<Result<Transcript, String>>| {
            let told = told.clone();
            shared::TranscribeJob {
                language: "es".into(),
                model: "small".into(),
                label: "voice:7".into(),
                duration_ms: Some(15_000),
                source: Box::new(|| Ok(Box::new(Samples::new(RATE, numbered(15))) as Box<dyn Pcm>)),
                progress: Box::new(move |p, text| told.lock_ok().push((p, text.to_owned()))),
                done: Box::new(move |r| {
                    let _ = done.send(r);
                }),
            }
        };
        let (tx, rx) = mpsc::channel();
        let id = t.submit(job(tx)).unwrap();
        let got = result(&rx).unwrap();
        assert_eq!((got.language.as_str(), got.model.as_str()), ("es", "small"));
        assert_eq!(
            (got.duration_ms, got.text.as_str()),
            (15_000, "s0 s4 s8 s12")
        );
        assert_eq!(got.segments.len(), 4);
        assert_eq!(
            (got.segments[3].start_ms, got.segments[3].end_ms),
            (12_000, 15_000)
        );
        let status = r.t.status(id).unwrap();
        assert_eq!(
            (status.label.as_str(), status.state),
            ("voice:7", JobState::Done)
        );
        let seen = std::mem::take(&mut *told.lock_ok());
        assert_eq!(seen.first(), Some(&(0.0, String::new())), "as it starts");
        assert!(seen.iter().all(|(p, _)| *p < 1.0), "its end is `done`'s");
        assert!(seen.iter().any(|(_, text)| text == "s0 s4"), "{seen:?}");
        // Stopped by its number.
        hold(&r.gate, true);
        let (tx, rx) = mpsc::channel();
        let id = t.submit(job(tx)).unwrap();
        assert!(t.cancel(id));
        assert_eq!(result(&rx).unwrap_err(), CANCELLED);
        assert!(!t.cancel(id));
        hold(&r.gate, false);
    }
}
