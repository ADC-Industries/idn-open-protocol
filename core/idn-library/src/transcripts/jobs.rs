//! The transcript jobs: the library's own queue, handed to the transcriber a few at a
//! time, their progress and end told on the changes feed.

use super::kept::{Kept, Of};
use super::{CANCELLED, Part, Subject, TranscribeJob, Transcriber, Transcript, TranscriptSettings};
use crate::server::LibraryServer;
use idn_common::sync::{LockOk as _, RwLockOk as _};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

/// Where a job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    /// Waiting: in the library's queue, or handed to the transcriber and waiting there.
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    /// Its name: `queued`, `running`, `done`, `failed`, `cancelled`.
    pub fn name(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }

    /// Whether it has ended (done, failed or cancelled).
    pub fn ended(self) -> bool {
        matches!(
            self,
            JobState::Done | JobState::Failed | JobState::Cancelled
        )
    }
}

/// A transcript job.
#[derive(Debug, Clone)]
pub(crate) struct Job {
    /// Its number (the library's own; from 1 at each start).
    pub(crate) job: u64,
    pub(crate) subject: Subject,
    /// The language asked (`auto` until heard; then, once done, the one heard).
    pub(crate) language: String,
    pub(crate) model: String,
    pub(crate) state: JobState,
    /// How far through, 0 to 1.
    pub(crate) progress: f32,
    /// The text so far (its last [`TEXT_SHOWN`] characters).
    pub(crate) text: String,
    /// Why it failed, or `cancelled`.
    pub(crate) error: Option<String>,
    /// Who asked.
    pub(crate) by: String,
    pub(crate) queued_ms: i64,
    pub(crate) started_ms: Option<i64>,
    pub(crate) ended_ms: Option<i64>,
    /// The sound's length when known (ms).
    duration_ms: Option<u64>,
    /// What its sound was when it was asked for: an item's bytes, a recording's mix or
    /// track.
    of: Option<Of>,
    /// Handed to the transcriber.
    handed: bool,
    /// The transcriber it was handed to and its number there, once handed: stopped there
    /// (the library's transcriber may have changed since).
    engine: Option<Handed>,
    /// Its place among the jobs ended (from 1), once ended.
    ended_seq: u64,
    /// Asked to stop.
    cancel: bool,
    /// When its progress was last told.
    told: Option<Instant>,
}

impl Job {
    /// As the requests give it: `{"job", "id", "track"?, "language", "model", "state",
    /// "progress", "text", "error", "by", "queued_ms", "started_ms", "ended_ms"}`.
    pub(crate) fn to_json(&self) -> Value {
        let mut v = json!({
            "job": self.job, "id": self.subject.id, "language": self.language,
            "model": self.model, "state": self.state.name(), "progress": self.progress,
            "text": self.text, "error": self.error, "by": self.by,
            "queued_ms": self.queued_ms, "started_ms": self.started_ms,
            "ended_ms": self.ended_ms,
        });
        if let Some(t) = self.subject.part.track_json() {
            v["track"] = t;
        }
        v
    }
}

/// A job's transcriber and its number there.
#[derive(Clone)]
struct Handed {
    to: Arc<dyn Transcriber>,
    id: u64,
}

impl std::fmt::Debug for Handed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Handed({})", self.id)
    }
}

/// The most of a job's text it shows while it runs (its end); the transcript has all.
pub(crate) const TEXT_SHOWN: usize = 4000;
/// Jobs ended kept to list (those that ended last).
const ENDED_KEPT: usize = 200;
/// A running job's progress is told at most this often.
const TELL_EVERY: Duration = Duration::from_secs(2);

/// The last `max` characters of `s`.
fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_owned();
    }
    s.chars().skip(n - max).collect()
}

fn now_ms() -> i64 {
    idn_common::epoch::millis() as i64
}

/// The library's transcript jobs, the transcriber they go to, its settings and the
/// transcripts kept (one a library, in its server).
pub(crate) struct Transcripts {
    transcriber: RwLock<Option<Arc<dyn Transcriber>>>,
    settings: RwLock<TranscriptSettings>,
    jobs: Mutex<BTreeMap<u64, Job>>,
    next: AtomicU64,
    /// The next job ended's place ([`Job::ended_seq`]).
    ends: AtomicU64,
    /// What is kept, in memory ([`Kept`]). Never held while the index is taken.
    pub(crate) kept: Mutex<Kept>,
    /// The library, for the transcriber's callbacks (which never keep it alive).
    lib: OnceLock<Weak<LibraryServer>>,
}

impl Transcripts {
    pub(crate) fn new() -> Transcripts {
        Transcripts {
            transcriber: RwLock::new(None),
            settings: RwLock::new(TranscriptSettings::default()),
            jobs: Mutex::default(),
            next: AtomicU64::new(1),
            ends: AtomicU64::new(1),
            kept: Mutex::default(),
            lib: OnceLock::new(),
        }
    }

    /// The library it belongs to (once, as it opens).
    pub(crate) fn attach(&self, lib: Weak<LibraryServer>) {
        let _ = self.lib.set(lib);
    }

    pub(crate) fn me(&self) -> Option<Arc<LibraryServer>> {
        self.lib.get().and_then(Weak::upgrade)
    }

    pub(crate) fn set(&self, t: Option<Arc<dyn Transcriber>>) {
        *self.transcriber.write_ok() = t;
    }

    pub(crate) fn get(&self) -> Option<Arc<dyn Transcriber>> {
        self.transcriber.read_ok().clone()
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

    /// Recording `id`'s parts with a transcript kept (of whatever sound).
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

    /// Every job: those not ended in their order, then those ended, the one that ended
    /// last first.
    pub(crate) fn list(&self) -> Vec<Job> {
        let g = self.jobs.lock_ok();
        let mut out: Vec<Job> = g.values().filter(|j| !j.state.ended()).cloned().collect();
        let mut ended: Vec<Job> = g.values().filter(|j| j.state.ended()).cloned().collect();
        ended.sort_by_key(|j| std::cmp::Reverse(j.ended_seq));
        out.extend(ended);
        out
    }

    /// Job `j` ended now, in `state` (`error` why, for one that didn't end done).
    fn end(&self, j: &mut Job, state: JobState, error: Option<String>) {
        j.state = state;
        j.error = error;
        j.ended_ms = Some(now_ms());
        j.ended_seq = self.ends.fetch_add(1, Ordering::Relaxed);
    }

    /// The jobs ended past [`ENDED_KEPT`] let go, those that ended first.
    fn prune(jobs: &mut BTreeMap<u64, Job>) {
        let mut ended: Vec<(u64, u64)> = jobs
            .values()
            .filter(|j| j.state.ended())
            .map(|j| (j.ended_seq, j.job))
            .collect();
        if ended.len() <= ENDED_KEPT {
            return;
        }
        ended.sort_unstable();
        for (_, job) in &ended[..ended.len() - ENDED_KEPT] {
            jobs.remove(job);
        }
    }

    pub(crate) fn job(&self, job: u64) -> Option<Job> {
        self.jobs.lock_ok().get(&job).cloned()
    }

    /// Jobs waiting or under way.
    pub(crate) fn waiting(&self) -> usize {
        self.jobs
            .lock_ok()
            .values()
            .filter(|j| !j.state.ended())
            .count()
    }

    /// Whether a job of `language` covers it: the same language, or `auto` (which may turn
    /// out to be it); any job for none.
    fn covers(j: &Job, language: Option<&str>) -> bool {
        language.is_none_or(|l| j.language == l || j.language == super::AUTO)
    }

    /// Subject `s`'s job not yet ended for `language` (none: any).
    pub(crate) fn active(&self, s: &Subject, language: Option<&str>) -> Option<Job> {
        self.jobs
            .lock_ok()
            .values()
            .find(|j| j.subject == *s && !j.state.ended() && Self::covers(j, language))
            .cloned()
    }

    /// Subject `s`'s last job for `language` (none: any) that failed.
    pub(crate) fn last_failed(&self, s: &Subject, language: Option<&str>) -> Option<Job> {
        self.jobs
            .lock_ok()
            .values()
            .rev()
            .find(|j| j.subject == *s && j.state == JobState::Failed && Self::covers(j, language))
            .cloned()
    }

    /// A job for subject `s` in `language` with `model` (as the transcriber resolved
    /// them), asked by `by`: queued (the caller checked the queue's room), handed to the
    /// transcriber by [`pump`](Self::pump).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue(
        &self,
        lib: &LibraryServer,
        s: Subject,
        language: &str,
        model: &str,
        by: &str,
        duration_ms: Option<u64>,
        of: Option<Of>,
    ) -> Job {
        let job = self.next.fetch_add(1, Ordering::Relaxed);
        let j = Job {
            job,
            subject: s,
            language: language.to_owned(),
            model: model.to_owned(),
            state: JobState::Queued,
            progress: 0.0,
            text: String::new(),
            error: None,
            by: by.to_owned(),
            queued_ms: now_ms(),
            started_ms: None,
            ended_ms: None,
            duration_ms,
            of,
            handed: false,
            engine: None,
            ended_seq: 0,
            cancel: false,
            told: None,
        };
        self.jobs.lock_ok().insert(job, j.clone());
        tell(lib, &j);
        j
    }

    /// Jobs waiting in the library's queue handed to the transcriber, oldest first, until
    /// the settings' `jobs_at_once` are with it. Never under a lock of its own while it
    /// asks the transcriber.
    pub(crate) fn pump(&self, lib: &Arc<LibraryServer>) {
        let Some(t) = self.get() else {
            return;
        };
        let most = self.settings().jobs_at_once.max(1) as usize;
        loop {
            let (job, subject, language, model, duration_ms) = {
                let mut g = self.jobs.lock_ok();
                let handed = g.values().filter(|j| j.handed && !j.state.ended()).count();
                if handed >= most {
                    return;
                }
                let Some(j) = g
                    .values_mut()
                    .find(|j| !j.handed && j.state == JobState::Queued)
                else {
                    return;
                };
                j.handed = true;
                (
                    j.job,
                    j.subject.clone(),
                    j.language.clone(),
                    j.model.clone(),
                    j.duration_ms,
                )
            };
            let weak = Arc::downgrade(lib);
            let (on_progress, on_done) = (weak.clone(), weak.clone());
            let submitted = t.submit(TranscribeJob {
                language,
                model,
                label: subject.label(),
                duration_ms,
                source: super::sound::opener(weak, subject),
                progress: Box::new(move |p, text| {
                    if let Some(l) = on_progress.upgrade() {
                        l.transcripts.progressed(&l, job, p, text);
                    }
                }),
                done: Box::new(move |r| {
                    if let Some(l) = on_done.upgrade() {
                        l.transcripts.finish(&l, job, r);
                        l.transcripts.pump(&l);
                    }
                }),
            });
            match submitted {
                Ok(id) => {
                    let stop = {
                        let mut g = self.jobs.lock_ok();
                        match g.get_mut(&job) {
                            Some(j) => {
                                j.engine = Some(Handed { to: t.clone(), id });
                                j.cancel && !j.state.ended()
                            }
                            None => false,
                        }
                    };
                    // (Cancelled while it was being handed over.)
                    if stop {
                        t.cancel(id);
                    }
                }
                Err(e) => self.finish(lib, job, Err(e)),
            }
        }
    }

    /// The jobs still in the library's queue (not handed over) failed with `why`.
    pub(crate) fn fail_waiting(&self, lib: &LibraryServer, why: &str) {
        let left: Vec<u64> = self
            .jobs
            .lock_ok()
            .values()
            .filter(|j| !j.handed && !j.state.ended())
            .map(|j| j.job)
            .collect();
        for job in left {
            self.finish(lib, job, Err(why.to_owned()));
        }
    }

    /// Stops subject `s`'s jobs in `language` (none: all of them): those in the library's
    /// queue at once, those with the transcriber through it. How many.
    pub(crate) fn cancel_subject(
        &self,
        lib: Option<&Arc<LibraryServer>>,
        s: &Subject,
        language: Option<&str>,
    ) -> usize {
        self.cancel_where(lib, |j| j.subject == *s && Self::covers(j, language))
    }

    /// Stops every job of recording `id` (its mix's and every track's) in `language`
    /// (none: all of them), as [`cancel_subject`](Self::cancel_subject) does. How many.
    pub(crate) fn cancel_recording(
        &self,
        lib: Option<&Arc<LibraryServer>>,
        id: &str,
        language: Option<&str>,
    ) -> usize {
        self.cancel_where(lib, |j| {
            j.subject.id == id && j.subject.part != Part::Item && Self::covers(j, language)
        })
    }

    /// Stops job `job`: whether it was there, not yet ended.
    pub(crate) fn cancel_job(&self, lib: Option<&Arc<LibraryServer>>, job: u64) -> bool {
        self.cancel_where(lib, |j| j.job == job) > 0
    }

    fn cancel_where(
        &self,
        lib: Option<&Arc<LibraryServer>>,
        which: impl Fn(&Job) -> bool,
    ) -> usize {
        let (mut handed, mut ended, mut n) = (Vec::new(), Vec::new(), 0);
        {
            let mut g = self.jobs.lock_ok();
            for j in g.values_mut().filter(|j| !j.state.ended() && which(j)) {
                n += 1;
                j.cancel = true;
                if !j.handed {
                    self.end(j, JobState::Cancelled, Some(CANCELLED.to_owned()));
                    ended.push(j.clone());
                } else if let Some(h) = &j.engine {
                    handed.push(h.clone());
                }
            }
            Self::prune(&mut g);
        }
        // (Each with the transcriber it was handed to: its number means nothing to another.)
        for h in handed {
            h.to.cancel(h.id);
        }
        if let Some(l) = lib {
            for j in &ended {
                tell(l, j);
            }
        }
        n
    }

    /// A running job's progress.
    fn progressed(&self, lib: &LibraryServer, job: u64, progress: f32, text: &str) {
        let due = {
            let mut g = self.jobs.lock_ok();
            let Some(j) = g.get_mut(&job) else { return };
            if j.state.ended() {
                return;
            }
            let first = j.state == JobState::Queued;
            if first {
                j.state = JobState::Running;
                j.started_ms = Some(now_ms());
            }
            j.progress = progress.clamp(0.0, 1.0);
            j.text = tail(text, TEXT_SHOWN);
            let due = first || j.told.is_none_or(|t| t.elapsed() >= TELL_EVERY);
            if due {
                j.told = Some(Instant::now());
            }
            due.then(|| j.clone())
        };
        if let Some(j) = due {
            tell(lib, &j);
        }
    }

    /// A job ended: its transcript kept with its subject (unless the subject is gone or
    /// its bytes changed meanwhile), its state set, told.
    pub(crate) fn finish(&self, lib: &LibraryServer, job: u64, r: Result<Transcript, String>) {
        let Some((subject, of)) = self
            .jobs
            .lock_ok()
            .get(&job)
            .filter(|j| !j.state.ended())
            .map(|j| (j.subject.clone(), j.of.clone()))
        else {
            return;
        };
        let r = match r {
            Ok(t) => lib.keep_transcript(&subject, of.as_ref(), &t).map(|()| t),
            Err(e) => Err(e),
        };
        let ended = {
            let mut g = self.jobs.lock_ok();
            let Some(j) = g.get_mut(&job) else { return };
            match &r {
                Ok(t) => {
                    j.progress = 1.0;
                    j.language = t.language.clone();
                    j.text = tail(&t.text, TEXT_SHOWN);
                    self.end(j, JobState::Done, None);
                }
                Err(e) if j.cancel || e == CANCELLED => {
                    self.end(j, JobState::Cancelled, Some(CANCELLED.to_owned()));
                }
                Err(e) => {
                    self.end(j, JobState::Failed, Some(e.clone()));
                }
            }
            let out = j.clone();
            Self::prune(&mut g);
            out
        };
        if let Err(e) = &r
            && ended.state == JobState::Failed
        {
            idn_open_protocol::log::log(&format!(
                "library: transcript of {}: {e}",
                subject.label()
            ));
        }
        tell(lib, &ended);
    }
}

impl Drop for Transcripts {
    /// The library let go: its jobs with the transcriber are stopped (nothing would keep
    /// their results).
    fn drop(&mut self) {
        let handed: Vec<Handed> = self
            .jobs
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|j| !j.state.ended())
            .filter_map(|j| j.engine.clone())
            .collect();
        for h in handed {
            h.to.cancel(h.id);
        }
    }
}

/// A job's state told on the changes feed as a `transcript` event about its item:
/// `{"kind": "transcript", "id", "job", "track"?, "language", "model", "state",
/// "progress", "error", "by"}`.
fn tell(lib: &LibraryServer, j: &Job) {
    let mut detail = json!({
        "job": j.job, "language": j.language, "model": j.model,
        "state": j.state.name(), "progress": j.progress, "error": j.error, "by": j.by,
    });
    if let Some(t) = j.subject.part.track_json() {
        detail["track"] = t;
    }
    let mut ix = lib.index.lock_ok();
    ix.tell("transcript", &j.subject.id, Some(detail));
    lib.touched(&ix);
}
