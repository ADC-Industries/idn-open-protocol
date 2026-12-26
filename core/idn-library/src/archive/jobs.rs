//! The archive's jobs: their queue, what may be archived, the rule that queues items by
//! itself, and the thread that does one job at a time ([`worker`]).

use super::{
    ArchiveSettings, BUCKET_UNREACHABLE, Busy, recordings, said, said_waiting, unreachable,
};
use crate::index::{self, Entry};
use crate::server::LibraryServer;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// One job: an item archived, or brought back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) id: String,
    pub(crate) restore: bool,
}

/// The jobs and how they went.
#[derive(Default)]
pub(crate) struct Jobs {
    pub(crate) queue: VecDeque<Job>,
    pub(crate) running: Option<Job>,
    /// The job under way: its bytes moved so far, of how many.
    pub(crate) progress: Option<(u64, u64)>,
    /// The job under way stops at its next piece.
    pub(crate) stop_running: Arc<AtomicBool>,
    pub(crate) last_error: Option<String>,
    /// The bucket didn't answer: jobs wait until then, the wait doubling each time.
    pub(crate) wait_until: Option<Instant>,
    pub(crate) backoff: Duration,
    /// When that wait began, and the bucket's state then ([`super::Bucket::state`]).
    waits_since: Option<(Instant, Value)>,
    /// Deletes the bucket refused that were left, and the tries of those still tried.
    pub(crate) delete_failed: u64,
    pub(crate) delete_tries: BTreeMap<String, u32>,
    /// The key each item is being sent under, by item: from just before its first byte is
    /// sent (nothing was there then, so what is there now is this library's own) until its
    /// job ends. Kept past that only while the job waits for the bucket.
    pub(crate) sending: BTreeMap<String, String>,
    /// Restores that failed lately (not for the bucket not answering), by item: when and
    /// why. An open of such an item says why rather than queueing it again at once.
    pub(crate) restore_failed: BTreeMap<String, (Instant, String)>,
    /// When the rule, the trash's objects and the fetched copies were last looked at.
    pub(crate) rule_at: Option<Instant>,
    pub(crate) tidy_at: Option<Instant>,
}

impl Jobs {
    /// The bucket, in the state `state` now, didn't answer (`why`): jobs wait, a while longer
    /// each time it goes on.
    pub(super) fn wait_for_bucket(&mut self, set: &ArchiveSettings, state: Value, why: String) {
        self.backoff = if self.backoff.is_zero() {
            set.retry_min
        } else {
            (self.backoff * 2).min(set.retry_max)
        };
        self.wait_until = Some(Instant::now() + self.backoff);
        self.waits_since = Some((Instant::now(), state));
        self.last_error = Some(why);
    }

    /// The bucket's location is past what went wrong, `state` (`ok` or `never_used`) now: a
    /// wait for it ends. At once where it was given another address or sign-in, or came to
    /// this machine, since the wait began; else once `least` has passed: another use of the
    /// location may work while the archive's own fails, and it isn't asked without a rest then.
    pub(super) fn location_is_past_it(&mut self, state: &Value, least: Duration) {
        if !self.waiting() {
            return;
        }
        let Some((since, was)) = &self.waits_since else {
            return;
        };
        let changed = state == "never_used" && was != "never_used";
        if !changed && since.elapsed() < least {
            return;
        }
        self.wait_until = None;
        if changed {
            self.backoff = Duration::ZERO;
        }
    }

    /// Whether what went wrong last is the bucket not answering.
    pub(super) fn outage(&self) -> bool {
        self.last_error
            .as_ref()
            .is_some_and(|e| e.starts_with(BUCKET_UNREACHABLE))
    }

    /// Whether jobs wait for the bucket now.
    pub(super) fn waiting(&self) -> bool {
        self.wait_until.is_some_and(|t| t > Instant::now())
    }

    /// Job `job` queued, ahead of the others when `first` (a restore someone waits for):
    /// why not when it can't be.
    pub(super) fn put(&mut self, job: Job, first: bool, max: usize) -> Result<(), String> {
        if self.running.as_ref() == Some(&job) {
            return Ok(());
        }
        let queued = self.queue.contains(&job);
        if queued && !first {
            return Ok(());
        }
        if !queued && self.queue.len() >= max {
            return Err(format!("the archive's queue is full ({max})"));
        }
        // (The other way queued before, or this one further back: this one instead.)
        self.queue.retain(|q| q.id != job.id);
        if first {
            self.queue.push_front(job);
        } else {
            self.queue.push_back(job);
        }
        Ok(())
    }
}

/// How a job ended badly: the bucket didn't answer (tried again later), or it can't be
/// done (said and dropped).
#[derive(Debug)]
pub(crate) enum JobError {
    Wait(String),
    Fail(String),
}

impl JobError {
    pub(crate) fn of(e: &io::Error) -> JobError {
        if unreachable(e) {
            JobError::Wait(said(e))
        } else {
            JobError::Fail(said(e))
        }
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JobError::Wait(e) | JobError::Fail(e) => f.write_str(e),
        }
    }
}

impl LibraryServer {
    /// Why item `e` isn't archived now (`None`: it may be). `rule`: by the rule (a pinned
    /// item, one held in use, one too small or read lately is left too; a recording only
    /// with its own days set).
    pub(super) fn archive_refusal(
        &self,
        ix: &index::Index,
        e: &Entry,
        busy: &Busy,
        rule: Option<(&ArchiveSettings, u64)>,
    ) -> Option<String> {
        if e.archived.is_some() {
            return Some("archived already".into());
        }
        let rec = e.kind == crate::recording::KIND;
        if e.path.starts_with('@') {
            return Some("in an indexed folder (only the library's own folder is archived)".into());
        }
        if !rec && e.sha256.is_none() {
            return Some("its SHA-256 isn't worked out yet: try again shortly".into());
        }
        if busy.arriving.contains(&e.id) {
            return Some("new bytes are coming in for it".into());
        }
        if rec {
            let Some(dir) = ix.full(&e.path).filter(|d| d.is_dir()) else {
                return Some("its folder isn't in the library's folder now".into());
            };
            let idle = self
                .archive
                .set
                .lock_ok()
                .as_ref()
                .map_or(Duration::from_secs(600), |s| s.recording_idle);
            if let Some(why) = self.recording_in_use(&e.id, &dir, busy, idle) {
                return Some(why);
            }
            if recordings::sound_files(&dir).is_empty() {
                return Some("a recording with no sound files in its folder".into());
            }
        } else if ix.full(&e.path).is_none_or(|p| !p.is_file()) {
            return Some("its file isn't in the library's folder now".into());
        }
        if let Some((s, now)) = rule {
            let days = if rec {
                s.recordings_after_days
            } else {
                s.after_days
            };
            if days == 0 && rec {
                return Some("the rule leaves recordings (recordings_after_days: 0)".into());
            }
            if days == 0 {
                return Some("the rule is off (after_days: 0)".into());
            }
            if e.pinned {
                return Some("pinned".into());
            }
            if !ix.holders(&e.id).is_empty() {
                return Some("held in use".into());
            }
            if e.size < s.min_bytes {
                return Some("smaller than the rule's least".into());
            }
            let last = e.used.max(e.mtime).max(e.added);
            if now.saturating_sub(last) < u64::from(days) * 86_400 {
                return Some("read or changed lately".into());
            }
        }
        None
    }

    /// An archive event on the feed (its entry not changed: `touched`).
    pub(super) fn tell_event(&self, kind: &'static str, id: &str, detail: Value) {
        let mut ix = self.index.lock_ok();
        ix.tell(kind, id, Some(detail));
        self.touched(&ix);
    }

    /// The bucket's outage no longer said, nor waited out ([`Jobs::location_is_past_it`]), once
    /// its location is known to be past it: seen working since by whatever uses it on this
    /// machine (`ok`), or given another address or sign-in (`never_used`: a failure of the one
    /// before is forgotten). Nothing is asked of the bucket.
    fn forget_outage(&self, set: &ArchiveSettings) {
        {
            let j = self.archive.jobs.lock_ok();
            if !j.outage() && !j.waiting() {
                return;
            }
        }
        let state = self.bucket_state();
        if state == "ok" || state == "never_used" {
            let mut j = self.archive.jobs.lock_ok();
            if j.outage() {
                j.last_error = None;
            }
            j.location_is_past_it(&state, set.retry_min);
        }
    }

    /// The rule's items queued now (none while it is off for both items and recordings, or
    /// with no archive): their ids. Refused while the library's disk is away.
    pub fn archive_rule_now(&self) -> Result<Vec<String>, String> {
        self.may_change()?;
        let Some(set) = self.archive.set.lock_ok().clone() else {
            return Ok(Vec::new());
        };
        if set.after_days == 0 && set.recordings_after_days == 0 {
            return Ok(Vec::new());
        }
        let busy = self.busy();
        let now = idn_common::epoch::secs();
        let ids: Vec<(String, Option<String>)> = {
            let ix = self.index.lock_ok();
            ix.items()
                .filter(|e| {
                    self.archive_refusal(&ix, e, &busy, Some((&set, now)))
                        .is_none()
                })
                .map(|e| (e.id.clone(), None))
                .collect()
        };
        let v = self.enqueue(ids, false)?;
        Ok(v["queued"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| i.as_str().map(str::to_owned))
            .collect())
    }
}

/// The archive's thread: the store brought up (its location opened here, not as the library
/// opens), one job at a time; the rule, the trash's objects and
/// the fetched copies looked at now and then; a bucket that doesn't answer waited for.
pub(super) fn worker(lib: Weak<LibraryServer>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let Some(s) = lib.upgrade() else { return };
        let set = s.archive.set.lock_ok().clone();
        let Some(set) = set else {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        // (The library's disk away: its jobs wait, nothing is put into the empty folder.)
        if s.away() {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        s.forget_outage(&set);
        // The store first: while it doesn't answer, everything waits as for a bucket that
        // doesn't (the wait said in the status).
        let waiting = s.archive.jobs.lock_ok().waiting();
        if !waiting
            && let Some(b) = s.archive.reader.bucket()
            && let Err(e) = b.start()
        {
            let state = b.state();
            s.archive
                .jobs
                .lock_ok()
                .wait_for_bucket(&set, state, said_waiting(&e));
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        // The rule and the trash's objects, now and then.
        let (rule_due, tidy_due) = {
            let j = s.archive.jobs.lock_ok();
            let waiting = j.waiting();
            (
                !waiting && j.rule_at.is_none_or(|t| t.elapsed() >= set.rule_every),
                !waiting
                    && j.tidy_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(60)),
            )
        };
        if rule_due {
            s.archive.jobs.lock_ok().rule_at = Some(Instant::now());
            // (Refused: looked at again at the rule's next turn.)
            let _ = s.archive_rule_now();
        }
        if tidy_due {
            s.archive.jobs.lock_ok().tidy_at = Some(Instant::now());
            s.delete_due();
            s.tidy_stage(set.stage_keep);
            s.archive.listened.prune(&s.dir);
        }
        // The next job, unless the bucket is waited for.
        let next = {
            let mut j = s.archive.jobs.lock_ok();
            if j.waiting() {
                None
            } else {
                let job = j.queue.pop_front();
                if job.is_some() {
                    j.stop_running = Arc::new(AtomicBool::new(false));
                    j.running = job.clone();
                    j.progress = None;
                }
                job.map(|job| (job, j.stop_running.clone()))
            }
        };
        let Some((job, halt)) = next else {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let r = if job.restore {
            s.restore_one(&job.id, &halt)
        } else {
            s.archive_one(&job.id, &halt)
        };
        let what = if job.restore { "restore" } else { "archive" };
        let state = s.bucket_state();
        let mut j = s.archive.jobs.lock_ok();
        j.running = None;
        j.progress = None;
        match r {
            Ok(()) => {
                j.wait_until = None;
                j.backoff = Duration::ZERO;
                j.restore_failed.remove(&job.id);
                // (The bucket answers and the job went through: nothing is wrong now.)
                j.last_error = None;
            }
            // Stopped: dropped, not tried again unless asked.
            Err(_) if halt.load(Ordering::Relaxed) => {
                j.sending.remove(&job.id);
            }
            Err(JobError::Wait(e)) => {
                // (Tried again first once the bucket answers.)
                j.queue.push_front(job);
                j.wait_for_bucket(&set, state, e);
            }
            Err(JobError::Fail(e)) => {
                j.last_error = Some(format!("{}: {e}", job.id));
                if job.restore {
                    j.restore_failed
                        .insert(job.id.clone(), (Instant::now(), e.clone()));
                }
                drop(j);
                s.tell_event("archive_failed", &job.id, json!({"what": what, "error": e}));
            }
        }
    }
}
