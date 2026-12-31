//! An asker's queue of transcript jobs ([`Queue`]): IDN Voice has one for its recordings,
//! the media library one for its sound. Jobs wait here and are handed to the host's
//! [`Transcriber`] a few at a time; one asked to stop is stopped where it was handed to; a
//! job outlives the request that asked for it. What the jobs are of, how their sound is
//! opened, where a transcript is kept and who is told are the asker's ([`Keeper`]). Jobs
//! are not kept across a restart; the transcripts made are.

use super::{AUTO, CANCELLED, OpenPcm, TEXT_SHOWN, TranscribeJob, Transcriber, Transcript, tail};
use idn_common::sync::{LockOk as _, RwLockOk as _};
use idn_common::text::without_paths;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

pub use super::JobState;

/// Jobs ended kept to list.
pub const ENDED_KEPT: usize = 200;
/// A running job's progress is told at most this often.
pub const TELL_EVERY: Duration = Duration::from_secs(2);

/// The order an asker's jobs run and are listed in, and which of those ended are let go
/// past [`ENDED_KEPT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// Those asked one by one before those of a call for many, first come first served
    /// among each; listed as they run (under way, with the transcriber, waiting). Those
    /// ended: by their numbers, the newest listed first; the oldest let go as the next job
    /// that was handed over ends.
    Turns,
    /// As asked, whatever their state. Those ended: the one that ended last listed first;
    /// those that ended first let go, at once.
    Asked,
}

/// A job's sound: its name in the transcriber's lists, its length when known (ms), and how
/// it is opened.
pub struct Sound {
    pub label: String,
    pub duration_ms: Option<u64>,
    pub source: OpenPcm,
}

/// Whose jobs a [`Queue`] holds. None of these is called under a lock of the queue's.
pub trait Keeper: Send + Sync + 'static {
    /// What a job is of.
    type Subject: Clone + Send + 'static;
    const ORDER: Order;
    /// What the jobs waiting fail with once there is no transcriber.
    const NO_TRANSCRIBER: &'static str;
    /// How many jobs may be with the transcriber at once (at least one is); none: the
    /// asker has closed, and nothing more is handed over.
    fn at_once(&self) -> Option<usize>;
    /// `subject`'s sound, asked as its job's turn comes; why there is none, else: the job
    /// fails with that.
    fn sound(&self, subject: &Self::Subject) -> Result<Sound, String>;
    /// Keeps the transcript made of `subject`; why not, else: the job fails with that.
    fn keep(&self, subject: &Self::Subject, t: &Transcript) -> Result<(), String>;
    /// Told a job as it is queued, starts, goes on (at most every [`TELL_EVERY`]) and ends.
    fn tell(&self, job: &Job<Self::Subject>);
    /// Told why a job of `subject` failed, before [`tell`](Self::tell): for the log, with
    /// any paths the job's own `error` leaves out.
    fn failed(&self, subject: &Self::Subject, why: &str);
}

/// A transcript job.
#[derive(Debug, Clone)]
pub struct Job<S> {
    /// Its number (the queue's own; from 1 at each start).
    pub job: u64,
    pub subject: S,
    /// The language asked (`auto` until one is heard; then, once done, the one heard).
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
    handed: bool,
    /// The transcriber it was handed to and its number there, once handed and until it
    /// ends: stopped there (the queue's transcriber may have changed since).
    engine: Option<Handed>,
    /// Asked to stop.
    cancel: bool,
    /// When its progress was last told.
    told: Option<Instant>,
    /// Asked for by itself: its place among those (none: asked in a call for many only).
    single: Option<u64>,
    /// Its place among the jobs ended (from 1), once ended.
    ended_seq: u64,
}

impl<S> Job<S> {
    /// As the requests give it, but for what it is of (each asker's own fields):
    /// `{"job", "language", "model", "state", "progress", "text", "error", "by",
    /// "queued_ms", "started_ms", "ended_ms"}`.
    pub fn to_json(&self) -> Value {
        json!({
            "job": self.job,
            "language": self.language,
            "model": self.model,
            "state": self.state.name(),
            "progress": self.progress,
            "text": self.text,
            "error": self.error,
            "by": self.by,
            "queued_ms": self.queued_ms,
            "started_ms": self.started_ms,
            "ended_ms": self.ended_ms,
        })
    }

    /// Where it comes among the jobs not ended, the lowest first.
    fn turn(&self, order: Order) -> (u8, u64) {
        if order == Order::Asked {
            return (0, self.job);
        }
        let engine = self.engine.as_ref().map(|h| h.id);
        match (self.state, self.handed, self.single) {
            (JobState::Running, ..) => (0, engine.unwrap_or(0)),
            (_, true, _) => (1, engine.unwrap_or(u64::MAX)),
            (_, _, Some(n)) => (2, n),
            _ => (3, self.job),
        }
    }

    /// Its place among those ended, the oldest first.
    fn ended_place(&self, order: Order) -> u64 {
        match order {
            Order::Turns => self.job,
            Order::Asked => self.ended_seq,
        }
    }

    /// Whether it covers `language`: the same language, or `auto` (which may turn out to
    /// be it); any job for none.
    fn covers(&self, language: Option<&str>) -> bool {
        language.is_none_or(|l| self.language == l || self.language == AUTO)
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

fn now_ms() -> i64 {
    idn_common::epoch::millis() as i64
}

/// An asker's jobs and the transcriber they go to.
pub struct Queue<K: Keeper> {
    keeper: K,
    transcriber: RwLock<Option<Arc<dyn Transcriber>>>,
    jobs: Mutex<BTreeMap<u64, Job<K::Subject>>>,
    next: AtomicU64,
    /// The next place among the jobs asked one by one.
    next_single: AtomicU64,
    /// The next job ended's place.
    next_ended: AtomicU64,
    /// Itself, for the transcriber's callbacks (which never keep it alive).
    me: Weak<Queue<K>>,
}

impl<K: Keeper> Queue<K> {
    pub fn new(keeper: K) -> Arc<Queue<K>> {
        Arc::new_cyclic(|me| Queue {
            keeper,
            transcriber: RwLock::new(None),
            jobs: Mutex::default(),
            next: AtomicU64::new(1),
            next_single: AtomicU64::new(1),
            next_ended: AtomicU64::new(1),
            me: me.clone(),
        })
    }

    /// Whose jobs these are.
    pub fn keeper(&self) -> &K {
        &self.keeper
    }

    /// The transcriber from now on (none: transcripts are no longer made; jobs handed to
    /// the one before run to their end, those still waiting here fail).
    pub fn set(&self, t: Option<Arc<dyn Transcriber>>) {
        let none = t.is_none();
        *self.transcriber.write_ok() = t;
        if none {
            let left: Vec<u64> = self
                .jobs
                .lock_ok()
                .values()
                .filter(|j| !j.handed && !j.state.ended())
                .map(|j| j.job)
                .collect();
            for job in left {
                self.finish(job, Err(K::NO_TRANSCRIBER.to_owned()));
            }
        }
        self.pump();
    }

    /// The transcriber, if there is one.
    pub fn get(&self) -> Option<Arc<dyn Transcriber>> {
        self.transcriber.read_ok().clone()
    }

    /// Every job: those not ended, then those ended, each as [`Order`] says.
    pub fn list(&self) -> Vec<Job<K::Subject>> {
        let (mut ended, mut out): (Vec<_>, Vec<_>) = self
            .jobs
            .lock_ok()
            .values()
            .cloned()
            .partition(|j| j.state.ended());
        out.sort_by_key(|j| j.turn(K::ORDER));
        ended.sort_by_key(|j| std::cmp::Reverse(j.ended_place(K::ORDER)));
        out.extend(ended);
        out
    }

    /// Job `job` as it is now.
    pub fn job(&self, job: u64) -> Option<Job<K::Subject>> {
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

    /// The job not yet ended of a subject `of` takes, for `language` (none: any).
    pub fn active(
        &self,
        of: impl Fn(&K::Subject) -> bool,
        language: Option<&str>,
    ) -> Option<Job<K::Subject>> {
        self.jobs
            .lock_ok()
            .values()
            .find(|j| of(&j.subject) && !j.state.ended() && j.covers(language))
            .cloned()
    }

    /// As [`active`](Self::active), for a subject asked by itself: a job of a call for
    /// many still waiting here moves up behind those asked one by one
    /// ([`Order::Turns`]).
    pub fn move_up(
        &self,
        of: impl Fn(&K::Subject) -> bool,
        language: &str,
    ) -> Option<Job<K::Subject>> {
        let mut g = self.jobs.lock_ok();
        let j = g
            .values_mut()
            .find(|j| of(&j.subject) && !j.state.ended() && j.covers(Some(language)))?;
        if !j.handed && j.single.is_none() {
            j.single = Some(self.next_single.fetch_add(1, Ordering::Relaxed));
        }
        Some(j.clone())
    }

    /// The last job that failed of a subject `of` takes, for `language` (none: any).
    pub fn last_failed(
        &self,
        of: impl Fn(&K::Subject) -> bool,
        language: Option<&str>,
    ) -> Option<Job<K::Subject>> {
        self.jobs
            .lock_ok()
            .values()
            .rev()
            .find(|j| of(&j.subject) && j.state == JobState::Failed && j.covers(language))
            .cloned()
    }

    /// A job for `subject` in `language` with `model` (as the transcriber resolved them),
    /// asked by `by`, by itself (`single`: with [`Order::Turns`] before those that aren't)
    /// or in a call for many: queued (the caller checked the queue's room), handed to the
    /// transcriber by [`pump`](Self::pump).
    pub fn enqueue(
        &self,
        subject: K::Subject,
        language: &str,
        model: &str,
        by: &str,
        single: bool,
    ) -> Job<K::Subject> {
        let job = self.next.fetch_add(1, Ordering::Relaxed);
        let j = Job {
            job,
            subject,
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
            handed: false,
            engine: None,
            cancel: false,
            told: None,
            single: single.then(|| self.next_single.fetch_add(1, Ordering::Relaxed)),
            ended_seq: 0,
        };
        self.jobs.lock_ok().insert(job, j.clone());
        self.keeper.tell(&j);
        j
    }

    /// Jobs waiting here handed to the transcriber, in their order, until as many as the
    /// asker allows ([`Keeper::at_once`]) are with it. On a thread that may wait (the
    /// asker may read its store); never under a lock of its own while it asks the
    /// transcriber.
    pub fn pump(&self) {
        let (Some(most), Some(t)) = (self.keeper.at_once(), self.get()) else {
            return;
        };
        let most = most.max(1);
        loop {
            let (job, subject, language, model) = {
                let mut g = self.jobs.lock_ok();
                let handed = g.values().filter(|j| j.handed && !j.state.ended()).count();
                if handed >= most {
                    return;
                }
                let Some(j) = g
                    .values_mut()
                    .filter(|j| !j.handed && j.state == JobState::Queued)
                    .min_by_key(|j| j.turn(K::ORDER))
                else {
                    return;
                };
                j.handed = true;
                (
                    j.job,
                    j.subject.clone(),
                    j.language.clone(),
                    j.model.clone(),
                )
            };
            let sound = match self.keeper.sound(&subject) {
                Ok(s) => s,
                Err(e) => {
                    self.finish(job, Err(e));
                    continue;
                }
            };
            let (on_progress, on_done) = (self.me.clone(), self.me.clone());
            let submitted = t.submit(TranscribeJob {
                language,
                model,
                label: sound.label,
                duration_ms: sound.duration_ms,
                source: sound.source,
                progress: Box::new(move |p, text| {
                    if let Some(q) = on_progress.upgrade() {
                        q.progressed(job, p, text);
                    }
                }),
                done: Box::new(move |r| {
                    if let Some(q) = on_done.upgrade() {
                        q.finish(job, r);
                        q.pump();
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

    /// Stops the jobs of the subjects `of` takes in `language` (none: all of them): those
    /// waiting here at once, those with the transcriber through it. How many.
    pub fn cancel(&self, of: impl Fn(&K::Subject) -> bool, language: Option<&str>) -> usize {
        self.cancel_where(|j| of(&j.subject) && j.covers(language))
    }

    /// Stops job `job`: whether it was there, not yet ended.
    pub fn cancel_job(&self, job: u64) -> bool {
        self.cancel_where(|j| j.job == job) > 0
    }

    fn cancel_where(&self, which: impl Fn(&Job<K::Subject>) -> bool) -> usize {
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
            if K::ORDER == Order::Asked {
                Self::prune(&mut g);
            }
        }
        // (Each with the transcriber it was handed to: its number means nothing to another,
        // or is another job's there.)
        for h in handed {
            h.to.cancel(h.id);
        }
        for j in &ended {
            self.keeper.tell(j);
        }
        n
    }

    /// Job `j` ended now, in `state` (`error` why, for one that didn't end done).
    fn end(&self, j: &mut Job<K::Subject>, state: JobState, error: Option<String>) {
        j.state = state;
        // (Read by whoever asks, here or elsewhere: no paths of this machine in it.)
        j.error = error.map(|e| without_paths(&e));
        j.ended_ms = Some(now_ms());
        j.ended_seq = self.next_ended.fetch_add(1, Ordering::Relaxed);
        // (Its transcriber let go: one replaced isn't kept by the jobs it made.)
        j.engine = None;
    }

    /// The oldest of the jobs ended let go past [`ENDED_KEPT`].
    fn prune(jobs: &mut BTreeMap<u64, Job<K::Subject>>) {
        let mut ended: Vec<(u64, u64)> = jobs
            .values()
            .filter(|j| j.state.ended())
            .map(|j| (j.ended_place(K::ORDER), j.job))
            .collect();
        ended.sort_unstable();
        let past = ended.len().saturating_sub(ENDED_KEPT);
        for (_, job) in &ended[..past] {
            jobs.remove(job);
        }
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
            self.keeper.tell(&j);
        }
    }

    /// A job ended: its transcript kept (unless its subject is gone), its state set, told.
    fn finish(&self, job: u64, r: Result<Transcript, String>) {
        let Some(subject) = self
            .jobs
            .lock_ok()
            .get(&job)
            .filter(|j| !j.state.ended())
            .map(|j| j.subject.clone())
        else {
            return;
        };
        let r = r.and_then(|t| self.keeper.keep(&subject, &t).map(|()| t));
        let ended = {
            let mut g = self.jobs.lock_ok();
            let Some(j) = g.get_mut(&job) else { return };
            if j.state.ended() {
                return;
            }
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
                Err(e) => self.end(j, JobState::Failed, Some(e.clone())),
            }
            let out = j.clone();
            Self::prune(&mut g);
            out
        };
        if ended.state == JobState::Failed
            && let Err(why) = &r
        {
            self.keeper.failed(&subject, why);
        }
        self.keeper.tell(&ended);
    }
}

impl<K: Keeper> Drop for Queue<K> {
    /// The asker let go: its jobs with the transcriber are stopped (nothing would keep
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

#[cfg(test)]
mod tests {
    use super::super::TranscriberModel;
    use super::*;

    /// A transcriber that keeps its jobs for the test to run by hand, and notes those it is
    /// asked to stop (its numbers go on from 101, 201…: one's are not another's).
    struct ByHand {
        from: u64,
        jobs: Mutex<Vec<Option<TranscribeJob>>>,
        stopped: Mutex<Vec<u64>>,
    }

    impl ByHand {
        fn new(from: u64) -> Arc<ByHand> {
            Arc::new(ByHand {
                from,
                jobs: Mutex::default(),
                stopped: Mutex::default(),
            })
        }

        /// The jobs it has not run yet, by their names.
        fn labels(&self) -> Vec<String> {
            let g = self.jobs.lock_ok();
            g.iter().flatten().map(|j| j.label.clone()).collect()
        }

        /// Its `n`th job, to be run.
        fn take(&self, n: usize) -> TranscribeJob {
            self.jobs.lock_ok()[n].take().unwrap()
        }
    }

    impl Transcriber for ByHand {
        fn models(&self) -> Vec<TranscriberModel> {
            Vec::new()
        }
        fn resolve(&self, language: &str, _: Option<&str>) -> Result<(String, String), String> {
            Ok((language.to_owned(), "small".to_owned()))
        }
        fn submit(&self, job: TranscribeJob) -> Result<u64, String> {
            if job.label == "refused" {
                return Err("not taken".to_owned());
            }
            let mut g = self.jobs.lock_ok();
            g.push(Some(job));
            Ok(self.from + g.len() as u64)
        }
        fn cancel(&self, id: u64) -> bool {
            self.stopped.lock_ok().push(id);
            true
        }
    }

    /// An asker of either order: what it kept and what it was told.
    #[derive(Default)]
    struct Asker<const TURNS: bool> {
        at_once: usize,
        kept: Mutex<Vec<String>>,
        told: Mutex<Vec<(u64, JobState, f32)>>,
        failed: Mutex<Vec<String>>,
    }

    impl<const TURNS: bool> Keeper for Asker<TURNS> {
        type Subject = String;
        const ORDER: Order = if TURNS { Order::Turns } else { Order::Asked };
        const NO_TRANSCRIBER: &'static str = "no transcriber";
        fn at_once(&self) -> Option<usize> {
            Some(self.at_once)
        }
        fn sound(&self, subject: &String) -> Result<Sound, String> {
            if subject == "gone" {
                return Err("it is gone".to_owned());
            }
            Ok(Sound {
                label: subject.clone(),
                duration_ms: None,
                source: Box::new(|| Err(std::io::Error::other("not read here"))),
            })
        }
        fn keep(&self, subject: &String, _: &Transcript) -> Result<(), String> {
            if subject == "removed" {
                return Err("it was removed meanwhile".to_owned());
            }
            self.kept.lock_ok().push(subject.clone());
            Ok(())
        }
        fn tell(&self, job: &Job<String>) {
            self.told.lock_ok().push((job.job, job.state, job.progress));
        }
        fn failed(&self, subject: &String, why: &str) {
            self.failed.lock_ok().push(format!("{subject}: {why}"));
        }
    }

    type Rig<const TURNS: bool> = (Arc<Queue<Asker<TURNS>>>, Arc<ByHand>);

    /// A queue handing over `at_once` jobs at a time, and its transcriber.
    fn rig<const TURNS: bool>(at_once: usize) -> Rig<TURNS> {
        let q = Queue::new(Asker {
            at_once,
            ..Default::default()
        });
        let t = ByHand::new(0);
        q.set(Some(t.clone()));
        (q, t)
    }

    fn put<const TURNS: bool>(q: &Queue<Asker<TURNS>>, subject: &str, single: bool) -> u64 {
        let job = q
            .enqueue(subject.to_owned(), "en", "small", "ann", single)
            .job;
        q.pump();
        job
    }

    fn said(text: &str) -> Transcript {
        Transcript {
            language: "en".into(),
            model: "small".into(),
            made_ms: 1,
            duration_ms: 1000,
            text: text.into(),
            segments: Vec::new(),
        }
    }

    fn subjects<const TURNS: bool>(q: &Queue<Asker<TURNS>>) -> Vec<String> {
        q.list().into_iter().map(|j| j.subject).collect()
    }

    /// Jobs go to the transcriber as many at a time as the asker allows, the next one as
    /// one ends; a transcript is kept, and a job without one says why; the same for both
    /// orders.
    fn runs<const TURNS: bool>() {
        let (q, t) = rig::<TURNS>(2);
        for s in ["a", "removed", "gone", "refused", "e", "f"] {
            put(&q, s, false);
        }
        assert_eq!(t.labels(), ["a", "removed"], "two at a time");
        assert_eq!(q.waiting(), 6);
        (t.take(0).done)(Ok(said("so")));
        // (The next two had no sound or weren't taken: the one after them went.)
        assert_eq!(t.labels(), ["removed", "e"]);
        (t.take(1).done)(Ok(said("lost")));
        (t.take(2).done)(Err("the worker ended".into()));
        assert_eq!(t.labels(), ["f"]);
        assert_eq!(*q.keeper().kept.lock_ok(), ["a"]);
        assert_eq!(
            *q.keeper().failed.lock_ok(),
            [
                "gone: it is gone",
                "refused: not taken",
                "removed: it was removed meanwhile",
                "e: the worker ended",
            ]
        );
        let a = q.job(1).unwrap();
        assert_eq!((a.state, a.text.as_str()), (JobState::Done, "so"));
        assert!(a.engine.is_none(), "its transcriber let go");
        assert_eq!(q.last_failed(|s| s == "e", Some("en")).unwrap().job, 5);
        assert!(q.last_failed(|s| s == "e", Some("es")).is_none());
        // No transcriber: those waiting fail; the one handed over runs on.
        put(&q, "g", false);
        let h = put(&q, "h", false);
        q.set(None);
        assert_eq!(
            q.job(h).unwrap().error.as_deref(),
            Some("no transcriber"),
            "two were with it"
        );
        (t.take(3).done)(Ok(said("on")));
        assert_eq!(*q.keeper().kept.lock_ok(), ["a", "f"]);
    }

    #[test]
    fn jobs_run_a_few_at_a_time_and_end_with_why() {
        runs::<true>();
        runs::<false>();
    }

    /// A job waiting is cancelled at once; one handed over is stopped where it was handed
    /// to, after another transcriber took its place and as the queue goes too; asked for
    /// a language, only the jobs that cover it. The same for both orders.
    fn cancels<const TURNS: bool>() {
        let (q, first) = rig::<TURNS>(1);
        put(&q, "a", false);
        let b = put(&q, "b", false);
        assert_eq!(q.cancel(|s| s == "b", Some("es")), 0, "another language's");
        assert_eq!(q.cancel(|s| s == "b", Some("en")), 1);
        let j = q.job(b).unwrap();
        assert_eq!(
            (j.state, j.error.as_deref()),
            (JobState::Cancelled, Some(CANCELLED))
        );
        assert!(!q.cancel_job(b), "ended already");
        assert!(first.stopped.lock_ok().is_empty(), "it never had it");
        let second = ByHand::new(100);
        q.set(Some(second.clone()));
        assert!(q.cancel_job(1));
        assert_eq!(*first.stopped.lock_ok(), [1]);
        assert_eq!(
            q.job(1).unwrap().state,
            JobState::Queued,
            "until it says so"
        );
        // (Whatever a job asked to stop ends with but a transcript, it was cancelled.)
        (first.take(0).done)(Err("the worker ended".into()));
        assert_eq!(q.job(1).unwrap().state, JobState::Cancelled);
        assert!(q.keeper().failed.lock_ok().is_empty());
        put(&q, "c", false);
        assert_eq!(second.labels(), ["c"]);
        drop(q);
        assert_eq!(*second.stopped.lock_ok(), [101]);
        assert_eq!(*first.stopped.lock_ok(), [1]);
        // Told after the queue is gone: nothing to tell.
        (second.take(0).done)(Ok(said("late")));
    }

    #[test]
    fn a_job_is_stopped_where_it_was_handed() {
        cancels::<true>();
        cancels::<false>();
    }

    /// A job's start is told at once, its progress at most every [`TELL_EVERY`], its end at
    /// once; what it shows is up to date all the same.
    fn tells<const TURNS: bool>() {
        let (q, t) = rig::<TURNS>(1);
        put(&q, "a", false);
        let job = t.take(0);
        (job.progress)(0.0, "");
        for i in 1..=8 {
            (job.progress)(i as f32 / 16.0, "so far");
        }
        let j = q.job(1).unwrap();
        assert_eq!((j.progress, j.text.as_str()), (0.5, "so far"));
        let told = q.keeper().told.lock_ok().clone();
        assert_eq!(
            told,
            [(1, JobState::Queued, 0.0), (1, JobState::Running, 0.0)]
        );
        // (Told long enough ago: told again.)
        if let Some(j) = q.jobs.lock_ok().get_mut(&1) {
            j.told = Instant::now().checked_sub(TELL_EVERY);
        }
        (job.progress)(2.0, &"x".repeat(TEXT_SHOWN + 5));
        assert_eq!(q.job(1).unwrap().text.len(), TEXT_SHOWN);
        (job.done)(Ok(said("so it is")));
        let told = q.keeper().told.lock_ok().clone();
        assert_eq!(
            told[2..],
            [(1, JobState::Running, 1.0), (1, JobState::Done, 1.0)]
        );
    }

    #[test]
    fn progress_is_told_now_and_then() {
        tells::<true>();
        tells::<false>();
    }

    /// Those asked one by one come first, in the order asked; one of a call for many asked
    /// by itself moves up behind them, once.
    #[test]
    fn jobs_asked_one_by_one_go_first() {
        let q = Queue::new(Asker::<true>::default());
        for s in ["1", "2", "3"] {
            put(&q, s, false);
        }
        put(&q, "4", true);
        put(&q, "5", true);
        assert_eq!(subjects(&q), ["4", "5", "1", "2", "3"]);
        let up = q.move_up(|s| s == "3", "en").unwrap();
        assert_eq!((up.job, up.subject.as_str()), (3, "3"));
        assert_eq!(subjects(&q), ["4", "5", "3", "1", "2"]);
        q.move_up(|s| s == "4", "en").unwrap();
        q.move_up(|s| s == "3", "en").unwrap();
        assert_eq!(subjects(&q), ["4", "5", "3", "1", "2"]);
        assert!(q.move_up(|s| s == "2", "es").is_none());
        assert!(q.move_up(|s| s == "9", "en").is_none());
        // One running stays where it is, whatever is asked after it.
        {
            let mut g = q.jobs.lock_ok();
            let j = g.get_mut(&1).unwrap();
            let to = ByHand::new(0);
            (j.handed, j.engine) = (true, Some(Handed { to, id: 1 }));
            j.state = JobState::Running;
        }
        assert_eq!(subjects(&q), ["1", "4", "5", "3", "2"]);
        // They are handed over in that order.
        let t = ByHand::new(0);
        q.jobs.lock_ok().remove(&1);
        q.set(Some(t.clone()));
        for n in 0..4 {
            (t.take(n).done)(Ok(said("")));
        }
        assert_eq!(*q.keeper().kept.lock_ok(), ["4", "5", "3", "2"]);
    }

    /// As asked, whoever asked by itself and whatever is under way.
    #[test]
    fn jobs_run_and_are_listed_as_asked() {
        let (q, t) = rig::<false>(2);
        for (s, single) in [("1", false), ("2", false), ("3", false), ("4", true)] {
            put(&q, s, single);
        }
        (t.jobs.lock_ok()[1].as_ref().unwrap().progress)(0.1, "");
        assert_eq!(q.job(2).unwrap().state, JobState::Running);
        assert_eq!(subjects(&q), ["1", "2", "3", "4"]);
        assert_eq!(t.labels(), ["1", "2"]);
    }

    /// Past [`ENDED_KEPT`] the jobs ended go: by their numbers (and only as the next one
    /// handed over ends) or by when they ended, at once, as the order says.
    #[test]
    fn the_jobs_ended_are_kept_up_to_a_number() {
        let n = ENDED_KEPT as u64 + 2;
        // Cancelled from the newest to the oldest.
        let q = Queue::new(Asker::<false>::default());
        for i in 1..=n {
            put(&q, &i.to_string(), false);
        }
        for i in (1..=n).rev() {
            assert!(q.cancel_job(i));
        }
        let list = q.list();
        assert_eq!((list.len(), list[0].job), (ENDED_KEPT, 1));
        assert!(q.job(n).is_none() && q.job(n - 1).is_none() && q.job(n - 2).is_some());

        let q = Queue::new(Asker::<true>::default());
        for i in 1..=n {
            put(&q, &i.to_string(), false);
        }
        for i in (1..=n).rev() {
            assert!(q.cancel_job(i));
        }
        let list = q.list();
        assert_eq!((list.len(), list[0].job), (n as usize, n));
        let t = ByHand::new(0);
        q.set(Some(t.clone()));
        put(&q, "next", true);
        (t.take(0).done)(Ok(said("")));
        let list = q.list();
        assert_eq!((list.len(), list[0].job), (ENDED_KEPT, n + 1));
        assert!(q.job(3).is_none() && q.job(4).is_some());
    }
}
