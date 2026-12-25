//! Transcripts of recordings, made on request only (§V.7): an administrator or the site's
//! program asks for one recording's (or a range's), Voice queues the job, hands it to the
//! transcriber the host program gave it ([`Transcriber`]: whisper in a low-priority worker
//! process, in IDN's hosts), and keeps the result with the recording, so the next ask is
//! answered at once. A transcript goes with its recording (removed, or past the retention)
//! and stays while it is protected.
//!
//! Voice keeps its own queue ([`crate::model::Settings::transcript_queue`] jobs at most)
//! and hands the transcriber [`crate::model::Settings::transcript_jobs`] of them at a time:
//! those asked one by one before those of a call for many, first come first served among
//! each. A call for many leaves some of the queue free ([`bulk_room`]). A job outlives the
//! request that asked for it. Its progress and end are published as `transcript` events
//! (`idn/site/voice/events`, an endpoint's stream).
//!
//! Without a transcriber (none given, or the host has none) nothing is made: the calls that
//! make one answer 501; transcripts kept before can still be read, searched and removed.

use crate::hub::Hub;
use crate::store::Transmission;
use idn_common::sync::LockOk as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

/// A recording's sound for a transcriber: mono samples at its rate, read a piece at a time.
pub trait Pcm {
    /// Its sample rate (48 kHz for a recording).
    fn rate(&self) -> u32;
    /// The next samples into `out`: how many, fewer than asked only at its end.
    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize>;
}

/// How a job's sound is opened: by the transcriber, on its own thread, when the job's turn
/// comes (a recording in the site's bucket is fetched then).
pub type OpenPcm = Box<dyn FnOnce() -> io::Result<Box<dyn Pcm>> + Send>;

/// A model the host's transcriber has installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TranscriberModel {
    /// Its name (`base.en`, `small`…).
    pub name: String,
    /// It hears English only.
    pub english_only: bool,
}

/// Told how far a job is (0 to 1) and the text so far.
pub type Progress = Box<dyn Fn(f32, &str) + Send + Sync>;

/// What Voice asks of a transcriber: one recording's speech written out.
pub struct TranscribeJob {
    /// The language as [`Transcriber::resolve`] gave it (`en`, `es`, … or `auto`).
    pub language: String,
    /// The model as [`Transcriber::resolve`] gave it.
    pub model: String,
    /// Its name in the transcriber's lists (`voice:ID`).
    pub label: String,
    /// The recording's length, ms, for the progress.
    pub duration_ms: Option<u64>,
    pub source: OpenPcm,
    /// Told while the job runs (first when it starts): how far through, 0 to 1, and the
    /// text so far (its end).
    pub progress: Progress,
    /// Told once when the job ends: the transcript, or why there is none ([`CANCELLED`]
    /// for a job cancelled). On the transcriber's thread: it may write to the store.
    pub done: Box<dyn FnOnce(Result<Transcript, String>) + Send>,
}

/// The transcriber a host program gives Voice ([`crate::Voice::set_transcriber`]): IDN's
/// hosts give it whisper's (`idn_captions::voice::for_voice` of an
/// `idn_captions::Transcriber`, which runs whisper in a worker process at the lowest
/// priority, one job at a time by default). Each call returns at once; jobs run on the
/// transcriber's own threads.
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

/// Why nothing is transcribed: the host program gave Voice no transcriber.
pub const NO_TRANSCRIBER: &str = "this server has no transcriber: transcripts are made by a \
     host program that installs speech-to-text models and hands Voice its transcriber";

/// One part of a transcript: its words and where they are in the recording (ms from its
/// start).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// A recording's speech written out, as kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transcript {
    /// The language it was heard in (`auto` only for one with no speech to tell it by).
    pub language: String,
    /// The model that made it.
    pub model: String,
    /// When it was made (ms since 1970).
    pub made_ms: i64,
    /// The recording's length, ms.
    pub duration_ms: u64,
    /// The whole text, its segments one space apart.
    pub text: String,
    pub segments: Vec<TranscriptSegment>,
}

/// Where a job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    /// Waiting: in Voice's queue, or handed to the transcriber and waiting there.
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn ended(self) -> bool {
        matches!(
            self,
            JobState::Done | JobState::Failed | JobState::Cancelled
        )
    }
}

/// A transcript job as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct TranscriptJob {
    /// Its number (Voice's own; from 1 at each start).
    pub job: u64,
    /// The recording.
    pub clip: u64,
    /// The language asked (`auto` until whisper has heard one; then, once done, the one
    /// heard).
    pub language: String,
    pub model: String,
    pub state: JobState,
    /// How far through, 0 to 1.
    pub progress: f32,
    /// The text so far (its last [`TEXT_SHOWN`] characters).
    pub text: String,
    /// Why it failed, or `cancelled`.
    pub error: Option<String>,
    /// Who asked.
    pub by: String,
    pub queued_ms: i64,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    /// Handed to the transcriber.
    #[serde(skip)]
    handed: bool,
    /// The transcriber it was handed to and its number there, once handed and until it
    /// ends: stopped there (Voice's transcriber may have changed since).
    #[serde(skip)]
    engine: Option<Handed>,
    /// Asked to stop.
    #[serde(skip)]
    cancel: bool,
    /// When its progress was last published.
    #[serde(skip)]
    told: Option<Instant>,
    /// Asked for by itself: its place among those (none: asked in a call for many only).
    #[serde(skip)]
    single: Option<u64>,
}

impl TranscriptJob {
    /// Where it comes among the jobs not ended, the lowest first: those running, those
    /// waiting in the transcriber, those asked one by one, then those of calls for many.
    fn turn(&self) -> (u8, u64) {
        let engine = self.engine.as_ref().map(|h| h.id);
        match (self.state, self.handed, self.single) {
            (JobState::Running, ..) => (0, engine.unwrap_or(0)),
            (_, true, _) => (1, engine.unwrap_or(u64::MAX)),
            (_, _, Some(n)) => (2, n),
            _ => (3, self.job),
        }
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

/// Of a queue of `queue` jobs, how many may wait or run for a call for many to add one
/// more: a tenth of the queue (at least one place) is left for recordings asked one by
/// one. A queue of one job leaves none.
pub fn bulk_room(queue: usize) -> usize {
    if queue <= 1 {
        return queue;
    }
    queue - (queue / 10).max(1)
}

/// The most of a job's text it shows while it runs (its end); the transcript has all.
pub const TEXT_SHOWN: usize = 4000;
/// Jobs ended kept to list (the newest).
const ENDED_KEPT: usize = 200;
/// A running job's progress is published at most this often.
const TELL_EVERY: Duration = Duration::from_secs(2);

/// The last `max` characters of `s`.
fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_owned();
    }
    s.chars().skip(n - max).collect()
}

/// Voice's transcript jobs and the transcriber they go to (one a Voice, in its hub).
pub struct Transcripts {
    transcriber: RwLock<Option<Arc<dyn Transcriber>>>,
    jobs: Mutex<BTreeMap<u64, TranscriptJob>>,
    next: AtomicU64,
    /// The next place among the jobs asked one by one.
    next_single: AtomicU64,
    hub: OnceLock<Weak<Hub>>,
    /// Itself, for the transcriber's callbacks (which never keep it alive).
    me: Weak<Transcripts>,
}

impl Transcripts {
    pub(crate) fn new() -> Arc<Transcripts> {
        Arc::new_cyclic(|me| Transcripts {
            transcriber: RwLock::new(None),
            jobs: Mutex::default(),
            next: AtomicU64::new(1),
            next_single: AtomicU64::new(1),
            hub: OnceLock::new(),
            me: me.clone(),
        })
    }

    /// The hub it keeps transcripts in (once).
    pub(crate) fn attach(&self, hub: Weak<Hub>) {
        let _ = self.hub.set(hub);
    }

    fn hub(&self) -> Option<Arc<Hub>> {
        self.hub.get().and_then(Weak::upgrade)
    }

    /// The transcriber from now on (none: transcripts are no longer made; jobs handed to
    /// the one before run to their end, those still in Voice's queue fail).
    pub fn set(&self, t: Option<Arc<dyn Transcriber>>) {
        let none = t.is_none();
        *self.transcriber.write().unwrap_or_else(|e| e.into_inner()) = t;
        if none {
            let left: Vec<u64> = self
                .jobs
                .lock_ok()
                .values()
                .filter(|j| !j.handed && !j.state.ended())
                .map(|j| j.job)
                .collect();
            for job in left {
                self.finish(job, Err(NO_TRANSCRIBER.to_owned()));
            }
        }
        self.pump();
    }

    /// The transcriber, if there is one.
    pub fn get(&self) -> Option<Arc<dyn Transcriber>> {
        self.transcriber
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Every job: those not ended in the order they run, then those ended, the newest
    /// first.
    pub fn list(&self) -> Vec<TranscriptJob> {
        let g = self.jobs.lock_ok();
        let mut out: Vec<TranscriptJob> =
            g.values().filter(|j| !j.state.ended()).cloned().collect();
        out.sort_by_key(TranscriptJob::turn);
        out.extend(g.values().rev().filter(|j| j.state.ended()).cloned());
        out
    }

    /// Job `job` as it is now.
    pub fn job(&self, job: u64) -> Option<TranscriptJob> {
        self.jobs.lock_ok().get(&job).cloned()
    }

    /// Jobs waiting or under way.
    pub fn waiting(&self) -> usize {
        self.jobs
            .lock_ok()
            .values()
            .filter(|j| !j.state.ended())
            .count()
    }

    /// Whether a job of `language` covers it: the same language, or `auto` (which may turn
    /// out to be it); any job for none.
    fn covers(j: &TranscriptJob, language: Option<&str>) -> bool {
        language.is_none_or(|l| j.language == l || j.language == "auto")
    }

    /// Recording `clip`'s job not yet ended for `language` (none: any).
    pub fn active(&self, clip: u64, language: Option<&str>) -> Option<TranscriptJob> {
        self.jobs
            .lock_ok()
            .values()
            .find(|j| j.clip == clip && !j.state.ended() && Self::covers(j, language))
            .cloned()
    }

    /// As [`active`](Self::active), for a recording asked by itself: a job of a call for
    /// many still in Voice's queue moves up behind those asked one by one.
    pub fn move_up(&self, clip: u64, language: &str) -> Option<TranscriptJob> {
        let mut g = self.jobs.lock_ok();
        let j = g
            .values_mut()
            .find(|j| j.clip == clip && !j.state.ended() && Self::covers(j, Some(language)))?;
        if !j.handed && j.single.is_none() {
            j.single = Some(self.next_single.fetch_add(1, Ordering::Relaxed));
        }
        Some(j.clone())
    }

    /// Recording `clip`'s last job for `language` (none: any) that failed.
    pub fn last_failed(&self, clip: u64, language: Option<&str>) -> Option<TranscriptJob> {
        self.jobs
            .lock_ok()
            .values()
            .rev()
            .find(|j| j.clip == clip && j.state == JobState::Failed && Self::covers(j, language))
            .cloned()
    }

    /// A job for recording `clip` in `language` with `model` (as the transcriber resolved
    /// them), asked by `by`, by itself (`single`: before those that aren't) or in a call
    /// for many: queued (the caller checked the queue's room), handed to the transcriber
    /// by [`pump`](Self::pump).
    pub fn enqueue(
        &self,
        clip: u64,
        language: &str,
        model: &str,
        by: &str,
        single: bool,
    ) -> TranscriptJob {
        let job = self.next.fetch_add(1, Ordering::Relaxed);
        let j = TranscriptJob {
            job,
            clip,
            language: language.to_owned(),
            model: model.to_owned(),
            state: JobState::Queued,
            progress: 0.0,
            text: String::new(),
            error: None,
            by: by.to_owned(),
            queued_ms: crate::hub::now_ms(),
            started_ms: None,
            ended_ms: None,
            handed: false,
            engine: None,
            cancel: false,
            told: None,
            single: single.then(|| self.next_single.fetch_add(1, Ordering::Relaxed)),
        };
        self.jobs.lock_ok().insert(job, j.clone());
        if let Some(h) = self.hub() {
            tell(&h, &j);
        }
        j
    }

    /// Jobs waiting in Voice's queue handed to the transcriber, those asked one by one
    /// first, until the site's `transcript_jobs` are with it. On a thread that may wait
    /// (it reads the store); never under a lock of its own while it asks the transcriber.
    pub fn pump(&self) {
        let (Some(hub), Some(t)) = (self.hub(), self.get()) else {
            return;
        };
        let most = hub.settings().transcript_jobs.max(1) as usize;
        loop {
            let (job, clip, language, model) = {
                let mut g = self.jobs.lock_ok();
                let handed = g.values().filter(|j| j.handed && !j.state.ended()).count();
                if handed >= most {
                    return;
                }
                let Some(j) = g
                    .values_mut()
                    .filter(|j| !j.handed && j.state == JobState::Queued)
                    .min_by_key(|j| j.turn())
                else {
                    return;
                };
                j.handed = true;
                (j.job, j.clip, j.language.clone(), j.model.clone())
            };
            let rec = match hub.store.transmission(clip) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    self.finish(job, Err("the recording is gone".to_owned()));
                    continue;
                }
                Err(e) => {
                    self.finish(job, Err(format!("the recording's entry: {e}")));
                    continue;
                }
            };
            let (on_progress, on_done) = (self.me.clone(), self.me.clone());
            let submitted = t.submit(TranscribeJob {
                language,
                model,
                label: format!("voice:{clip}"),
                duration_ms: Some((rec.end_ms - rec.start_ms).max(0) as u64),
                source: source_of(Arc::downgrade(&hub), rec),
                progress: Box::new(move |p, text| {
                    if let Some(s) = on_progress.upgrade() {
                        s.progressed(job, p, text);
                    }
                }),
                done: Box::new(move |r| {
                    if let Some(s) = on_done.upgrade() {
                        s.finish(job, r);
                        s.pump();
                    }
                }),
            });
            match submitted {
                Ok(id) => {
                    let stop = {
                        let mut g = self.jobs.lock_ok();
                        match g.get_mut(&job) {
                            Some(j) if !j.state.ended() => {
                                j.engine = Some(Handed { to: t.clone(), id });
                                j.cancel
                            }
                            _ => false,
                        }
                    };
                    // (Cancelled while it was being handed over.)
                    if stop {
                        t.cancel(id);
                    }
                }
                Err(e) => self.finish(job, Err(e)),
            }
        }
    }

    /// Stops recording `clip`'s jobs in `language` (none: all of them): those in Voice's
    /// queue at once, those with the transcriber through it. How many.
    pub fn cancel_clip(&self, clip: u64, language: Option<&str>) -> usize {
        self.cancel_where(|j| j.clip == clip && Self::covers(j, language))
    }

    /// Stops job `job`: whether it was there, not yet ended.
    pub fn cancel_job(&self, job: u64) -> bool {
        self.cancel_where(|j| j.job == job) > 0
    }

    fn cancel_where(&self, which: impl Fn(&TranscriptJob) -> bool) -> usize {
        let (mut handed, mut ended, mut n) = (Vec::new(), Vec::new(), 0);
        {
            let mut g = self.jobs.lock_ok();
            for j in g.values_mut().filter(|j| !j.state.ended() && which(j)) {
                n += 1;
                j.cancel = true;
                if !j.handed {
                    j.state = JobState::Cancelled;
                    j.error = Some(CANCELLED.to_owned());
                    j.ended_ms = Some(crate::hub::now_ms());
                    ended.push(j.clone());
                } else if let Some(h) = &j.engine {
                    handed.push(h.clone());
                }
            }
        }
        // (Each with the transcriber it was handed to: its number means nothing to another,
        // or is another job's there.)
        for h in handed {
            h.to.cancel(h.id);
        }
        if let Some(h) = self.hub() {
            for j in &ended {
                tell(&h, j);
            }
        }
        n
    }

    /// A running job's progress.
    fn progressed(&self, job: u64, progress: f32, text: &str) {
        let due = {
            let mut g = self.jobs.lock_ok();
            let Some(j) = g.get_mut(&job) else { return };
            if j.state.ended() {
                return;
            }
            let first = j.state == JobState::Queued;
            if first {
                j.state = JobState::Running;
                j.started_ms = Some(crate::hub::now_ms());
            }
            j.progress = progress.clamp(0.0, 1.0);
            j.text = tail(text, TEXT_SHOWN);
            let due = first || j.told.is_none_or(|t| t.elapsed() >= TELL_EVERY);
            if due {
                j.told = Some(Instant::now());
            }
            due.then(|| j.clone())
        };
        if let Some(j) = due
            && let Some(h) = self.hub()
        {
            tell(&h, &j);
        }
    }

    /// A job ended: its transcript kept with its recording (unless the recording is gone),
    /// its state set, published.
    fn finish(&self, job: u64, r: Result<Transcript, String>) {
        let hub = self.hub();
        let Some(clip) = self.jobs.lock_ok().get(&job).map(|j| j.clip) else {
            return;
        };
        let r = match (r, &hub) {
            (Ok(t), Some(h)) => match h.store.put_transcript(clip, &t) {
                Ok(true) => Ok(t),
                Ok(false) => Err("the recording was removed meanwhile".to_owned()),
                Err(e) => Err(format!("keeping it: {e}")),
            },
            (Ok(_), None) => Err("Voice has stopped".to_owned()),
            (Err(e), _) => Err(e),
        };
        let ended = {
            let mut g = self.jobs.lock_ok();
            let Some(j) = g.get_mut(&job) else { return };
            j.ended_ms = Some(crate::hub::now_ms());
            // (Its transcriber let go: one replaced isn't kept by the jobs it made.)
            j.engine = None;
            match &r {
                Ok(t) => {
                    j.state = JobState::Done;
                    j.progress = 1.0;
                    j.language = t.language.clone();
                    j.text = tail(&t.text, TEXT_SHOWN);
                    j.error = None;
                }
                Err(e) if j.cancel || e == CANCELLED => {
                    j.state = JobState::Cancelled;
                    j.error = Some(CANCELLED.to_owned());
                }
                Err(e) => {
                    j.state = JobState::Failed;
                    j.error = Some(e.clone());
                }
            }
            let out = j.clone();
            // The oldest of those ended let go past what is kept.
            let ended: Vec<u64> = g
                .values()
                .filter(|j| j.state.ended())
                .map(|j| j.job)
                .collect();
            for old in ended.iter().take(ended.len().saturating_sub(ENDED_KEPT)) {
                g.remove(old);
            }
            out
        };
        if let Some(h) = &hub {
            if let Err(e) = &r
                && ended.state == JobState::Failed
            {
                crate::log_as(
                    h.log_name.as_deref(),
                    &format!("voice: transcript of recording {clip}: {e}"),
                );
            }
            tell(h, &ended);
        }
    }
}

impl Drop for Transcripts {
    /// Voice let go: its jobs with the transcriber are stopped (nothing would keep them).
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

/// A job's state published as a `transcript` event (§V.10): `{"event": "transcript",
/// "job", "id" (the recording), "language", "model", "state", "progress", "error",
/// "by", "time_ms"}`.
fn tell(h: &Hub, j: &TranscriptJob) {
    h.host.publish(
        "events",
        &json!({
            "event": "transcript",
            "job": j.job,
            "id": j.clip,
            "language": j.language,
            "model": j.model,
            "state": j.state,
            "progress": j.progress,
            "error": j.error,
            "by": j.by,
            "time_ms": crate::hub::now_ms(),
        }),
        false,
    );
}

#[cfg(feature = "opus")]
impl Pcm for crate::analyse::Decoded {
    fn rate(&self) -> u32 {
        crate::analyse::RATE
    }

    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize> {
        crate::analyse::Decoded::fill(self, out)
    }
}

/// Recording `t`'s sound, decoded (48 kHz mono) when the transcriber opens it: from its file,
/// else from the site's bucket.
#[cfg(feature = "opus")]
fn source_of(hub: Weak<Hub>, t: Transmission) -> OpenPcm {
    Box::new(move || {
        let h = hub
            .upgrade()
            .ok_or_else(|| io::Error::other("Voice has stopped"))?;
        let d = crate::analyse::Decoded::open(&h, &t)?;
        Ok(Box::new(d) as Box<dyn Pcm>)
    })
}

/// Without Opus there is no sound to give (the calls that make transcripts answer 501).
#[cfg(not(feature = "opus"))]
fn source_of(_hub: Weak<Hub>, _t: Transmission) -> OpenPcm {
    Box::new(|| {
        Err(io::Error::other(
            "this server decodes no sound (built without Opus)",
        ))
    })
}

/// What a search looks for: a text, any case, as a whole word or anywhere.
pub struct TextMatch {
    needle: String,
    whole_word: bool,
}

impl TextMatch {
    /// `text` (trimmed; none for an empty one).
    pub fn new(text: &str, whole_word: bool) -> Option<TextMatch> {
        let needle = text.trim().to_lowercase();
        (!needle.is_empty()).then_some(TextMatch { needle, whole_word })
    }

    /// Whether `text` has it: anywhere, or (whole word) with no letter or digit just
    /// before or after.
    pub fn hits(&self, text: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Any case; a whole word only when asked; a phrase across words.
    #[test]
    fn text_is_found_in_any_case_and_as_a_whole_word() {
        let m = TextMatch::new(" Gate ", false).unwrap();
        assert!(m.hits("the GATE is open"));
        assert!(m.hits("the gates are open"));
        let w = TextMatch::new("gate", true).unwrap();
        assert!(w.hits("Gate two, open."));
        assert!(w.hits("by the gate"));
        assert!(!w.hits("the gates are open"));
        assert!(!w.hits("tailgate"));
        // A later match counts when the first isn't a whole word.
        assert!(w.hits("tailgate at the gate"));
        let phrase = TextMatch::new("north gate", true).unwrap();
        assert!(phrase.hits("Truck at the North Gate."));
        assert!(TextMatch::new("  ", false).is_none());
        // Accented letters are letters.
        let es = TextMatch::new("camión", true).unwrap();
        assert!(es.hits("El CAMIÓN llegó"));
        assert!(!TextMatch::new("camión", true).unwrap().hits("camiónes"));
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 3), "ab");
    }

    /// A transcriber that notes the jobs it is asked to stop.
    #[derive(Default)]
    struct Stopped(Mutex<Vec<u64>>);

    impl Stopped {
        fn new() -> Arc<Stopped> {
            Arc::default()
        }
    }

    impl Transcriber for Stopped {
        fn models(&self) -> Vec<TranscriberModel> {
            Vec::new()
        }
        fn resolve(&self, language: &str, _: Option<&str>) -> Result<(String, String), String> {
            Ok((language.to_owned(), "base.en".to_owned()))
        }
        fn submit(&self, _: TranscribeJob) -> Result<u64, String> {
            Err("none taken".to_owned())
        }
        fn cancel(&self, id: u64) -> bool {
            self.0.lock_ok().push(id);
            true
        }
    }

    /// A job is stopped with the transcriber it was handed to, not with the one that
    /// replaced it (where its number is another job's), also when Voice is let go.
    #[test]
    fn a_job_is_stopped_where_it_was_handed() {
        let (first, second) = (Stopped::new(), Stopped::new());
        let t = Transcripts::new();
        t.set(Some(first.clone()));
        for (clip, id) in [(1, 7), (2, 8)] {
            let job = t.enqueue(clip, "en", "base.en", "ann", true).job;
            let to = first.clone();
            let mut g = t.jobs.lock_ok();
            let j = g.get_mut(&job).unwrap();
            (j.handed, j.engine) = (true, Some(Handed { to, id }));
        }
        t.set(Some(second.clone()));
        assert_eq!(t.cancel_clip(1, None), 1);
        assert_eq!(*first.0.lock_ok(), [7]);
        // (Clip 1's hasn't told its end: stopped once more with the other.)
        drop(t);
        assert_eq!(*first.0.lock_ok(), [7, 7, 8]);
        assert!(second.0.lock_ok().is_empty());
    }

    /// Those asked one by one come first, in the order asked; one of a call for many asked
    /// by itself moves up behind them, once.
    #[test]
    fn jobs_asked_one_by_one_go_first() {
        let t = Transcripts::new();
        let order = || t.list().iter().map(|j| j.clip).collect::<Vec<_>>();
        for clip in [1, 2, 3] {
            t.enqueue(clip, "en", "base.en", "ann", false);
        }
        t.enqueue(4, "en", "base.en", "ann", true);
        t.enqueue(5, "en", "base.en", "ann", true);
        assert_eq!(order(), [4, 5, 1, 2, 3]);
        let up = t.move_up(3, "en").unwrap();
        assert_eq!((up.job, up.clip), (3, 3));
        assert_eq!(order(), [4, 5, 3, 1, 2]);
        t.move_up(4, "en").unwrap();
        t.move_up(3, "en").unwrap();
        assert_eq!(order(), [4, 5, 3, 1, 2]);
        assert!(t.move_up(2, "es").is_none());
        assert!(t.move_up(9, "en").is_none());
        // One running stays where it is, whatever is asked after it.
        {
            let mut g = t.jobs.lock_ok();
            let j = g.get_mut(&1).unwrap();
            let to = Stopped::new();
            (j.handed, j.engine) = (true, Some(Handed { to, id: 1 }));
            j.state = JobState::Running;
        }
        assert_eq!(order(), [1, 4, 5, 3, 2]);
    }

    /// A tenth of the queue, at least one place, is kept from calls for many.
    #[test]
    fn a_call_for_many_leaves_room() {
        assert_eq!(bulk_room(200), 180);
        assert_eq!(bulk_room(10), 9);
        assert_eq!(bulk_room(2), 1);
        assert_eq!(bulk_room(1), 1);
    }
}
