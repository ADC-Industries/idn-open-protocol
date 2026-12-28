//! The archive's jobs: their two queues, what may be archived, and the threads that do them
//! ([`worker`]): one for the restores, one for what is sent and for the removals here. One job
//! at a time each. A restore never waits for an upload: the upload rests while there are
//! restores, and goes on after them from where it was.

use super::{
    ArchiveSettings, BUCKET_UNREACHABLE, Busy, no_room, recordings, said, said_waiting, unreachable,
};
use crate::index::{self, Entry};
use crate::server::LibraryServer;
use crate::{CloudFailed, Item};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Trouble, sign_in_refused, trouble};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// The most items whose last failure is kept.
const FAILED_KEPT: usize = 4096;
/// How long what was left half sent in the bucket or half fetched here, with no job that goes
/// on with it, is kept; and how often it is looked for.
pub(super) const LEFT_KEPT: Duration = Duration::from_secs(86_400);

/// The codes a failed job, or an item not taken into the queue, says why with
/// ([`crate::CloudFailed::code`], an `archive_failed` event's `code`): those a program can act
/// on, and [`Code::Failed`] for anything else.
pub const FAILED_CODES: &[Code] = &[
    Code::NoRoom,
    Code::SignInRefused,
    Code::StoreFull,
    Code::StoreUnreachable,
    Code::CopyMissing,
    Code::CopyDiffers,
    Code::CopyUnverified,
    Code::InUse,
    Code::Pinned,
    Code::Busy,
    Code::Cancelled,
    Code::RefusedByStore,
    Code::Failed,
];

/// What a job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum What {
    /// Its bytes sent to the bucket, its file kept.
    Copy,
    /// Its bytes in the bucket only: sent, unless they are there, and its file removed.
    Archive,
    /// A recording's markers, manifest, edit lists and mix versions that changed since they were
    /// sent, sent again; its sound is in the bucket already.
    Small,
    /// Its file brought back; `Some(true)`: its object kept, `Some(false)`: deleted, `None`:
    /// as the settings say ([`ArchiveSettings::keep_copy_on_restore`]).
    Restore(Option<bool>),
}

impl What {
    /// As the status, the item's `failed` and the feed say it.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            What::Copy | What::Small => "copy",
            What::Archive => "archive",
            What::Restore(_) => "restore",
        }
    }

    pub(crate) fn restores(self) -> bool {
        matches!(self, What::Restore(_))
    }

    /// Which way its bytes go: whose thread does it.
    pub(crate) fn way(self) -> Way {
        if self.restores() { Way::Down } else { Way::Up }
    }
}

/// Which way a job's bytes go, each with its own queue and thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// To the bucket.
    Up,
    /// Back from it.
    Down,
}

impl Way {
    /// As an item's `cloud.moving` says it.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Way::Up => "up",
            Way::Down => "down",
        }
    }
}

/// One job of an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) id: String,
    pub(crate) what: What,
}

/// How an item's last job failed.
#[derive(Debug, Clone)]
pub(crate) struct Failed {
    pub(crate) at: Instant,
    pub(crate) what: What,
    pub(crate) why: Refusal,
}

/// The jobs of one [`Way`].
#[derive(Default)]
pub(crate) struct Lane {
    pub(crate) queue: VecDeque<Job>,
    pub(crate) running: Option<Job>,
    /// The job under way: its bytes moved so far, of how many.
    pub(crate) progress: Option<(u64, u64)>,
    /// The job under way stops at its next piece.
    pub(crate) stop: Arc<AtomicBool>,
    /// It was stopped only to make way for another: it goes on later, from where it was where
    /// the bucket can.
    pub(crate) paused: bool,
    /// The job under way sends bytes (not only looks at what is there already).
    pub(crate) sends: bool,
}

impl Lane {
    /// The job under way stopped, to go on later.
    fn pause(&mut self) {
        // (One stopped for good stays so.)
        if self.running.is_some() && !self.stop.swap(true, Ordering::Relaxed) {
            self.paused = true;
        }
    }

    /// The job under way stopped for good.
    pub(super) fn stop_for_good(&mut self) {
        self.paused = false;
        self.stop.store(true, Ordering::Relaxed);
    }

    /// The job under way, unless it was stopped for good.
    fn goes_on(&self) -> Option<&Job> {
        self.running
            .as_ref()
            .filter(|_| self.paused || !self.stop.load(Ordering::Relaxed))
    }
}

/// The jobs and how they went.
#[derive(Default)]
pub(crate) struct Jobs {
    pub(crate) up: Lane,
    pub(crate) down: Lane,
    /// Nothing is sent until they are let go on
    /// ([`LibraryServer::archive_hold_uploads`]; kept in the index).
    pub(crate) uploads_held: bool,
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
    /// The items whose last job failed (not for the bucket not answering), until one works.
    /// An open of one whose restore failed lately says why rather than queueing it again at
    /// once.
    pub(crate) failed: BTreeMap<String, Failed>,
    /// The items whose job someone gave up, and when: the rules leave them for a while.
    pub(super) given_up: BTreeMap<String, Instant>,
    /// When the rules that look each minute last did.
    pub(super) looked_at: Option<Instant>,
    /// When the rule of days, the trash's objects and the fetched copies were last looked at.
    pub(crate) rule_at: Option<Instant>,
    pub(crate) tidy_at: Option<Instant>,
    /// When what was left half sent or half fetched was last cleared.
    pub(crate) cleared_at: Option<Instant>,
}

impl Jobs {
    /// The bucket, in the state `state` now, didn't answer (`why`): jobs wait, a while longer
    /// each time it goes on.
    pub(super) fn wait_for_bucket(&mut self, set: &ArchiveSettings, state: Value, why: String) {
        self.last_error = Some(why);
        // (Both ways found it out: one wait.)
        if self.waiting() {
            return;
        }
        self.backoff = if self.backoff.is_zero() {
            set.retry_min
        } else {
            (self.backoff * 2).min(set.retry_max)
        };
        self.wait_until = Some(Instant::now() + self.backoff);
        self.waits_since = Some((Instant::now(), state));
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

    /// Item `id`'s job `what` failed with `why`.
    pub(super) fn has_failed(&mut self, id: &str, what: What, why: Refusal) {
        if self.failed.len() >= FAILED_KEPT && !self.failed.contains_key(id) {
            // (The one that failed longest ago let go of.)
            let old = self.failed.iter().min_by_key(|(_, f)| f.at);
            if let Some(old) = old.map(|(k, _)| k.clone()) {
                self.failed.remove(&old);
            }
        }
        let at = Instant::now();
        self.failed.insert(id.to_owned(), Failed { at, what, why });
    }

    pub(super) fn lane(&self, way: Way) -> &Lane {
        match way {
            Way::Up => &self.up,
            Way::Down => &self.down,
        }
    }

    pub(super) fn lane_mut(&mut self, way: Way) -> &mut Lane {
        match way {
            Way::Up => &mut self.up,
            Way::Down => &mut self.down,
        }
    }

    /// How many jobs wait, of both ways.
    pub(super) fn queued(&self) -> usize {
        self.up.queue.len() + self.down.queue.len()
    }

    /// Whether an upload rests now: there are restores, or uploads are held.
    pub(super) fn uploads_rest(&self) -> bool {
        self.uploads_held || self.down.running.is_some() || !self.down.queue.is_empty()
    }

    /// The upload under way made to rest. (A job that only looks at what is there and removes
    /// a file here goes on: it sends nothing.)
    pub(super) fn rest_upload(&mut self) {
        if self.up.sends {
            self.up.pause();
        }
    }

    /// The job under way is about to send bytes: whether it may. When uploads rest it doesn't,
    /// and is to go on later.
    pub(super) fn may_send(&mut self) -> bool {
        if self.uploads_rest() {
            self.up.pause();
            return false;
        }
        self.up.sends = true;
        true
    }

    /// The restores in the order `ids` gives, the others behind them as they were; the one
    /// under way makes way when it isn't the first then, and goes on at its turn from what it
    /// has. The restores to come, the next first.
    pub(super) fn order(&mut self, ids: &[String]) -> Vec<String> {
        let mut places: HashMap<&str, usize> = HashMap::new();
        for (i, id) in ids.iter().enumerate() {
            places.entry(id).or_insert(i);
        }
        let lane = &mut self.down;
        let now = lane.goes_on().cloned();
        let waiting = std::mem::take(&mut lane.queue);
        // (One paused before is among them already.)
        let mut all: Vec<Job> = now
            .iter()
            .filter(|n| waiting.iter().all(|q| q.id != n.id))
            .cloned()
            .collect();
        all.extend(waiting);
        all.sort_by_key(|j| places.get(j.id.as_str()).copied().unwrap_or(usize::MAX));
        let order = all.iter().map(|j| j.id.clone()).collect();
        lane.queue = all.into();
        if let Some(now) = now {
            let first = lane.queue.front().is_some_and(|f| f.id == now.id);
            if !first {
                lane.pause();
            } else if !lane.paused {
                lane.queue.pop_front();
            }
        }
        order
    }

    /// The jobs of the items `ids` (`None`: every one) stopped and taken out: the ids of those
    /// under way, and of those that waited.
    pub(super) fn cancel(&mut self, ids: Option<&HashSet<String>>) -> (Vec<String>, Vec<String>) {
        let these = |id: &String| ids.is_none_or(|ids| ids.contains(id));
        let (mut stopped, mut dropped) = (Vec::new(), Vec::new());
        for lane in [&mut self.up, &mut self.down] {
            let running = lane.goes_on().map(|r| r.id.clone()).filter(these);
            lane.queue.retain(|q| {
                let out = these(&q.id);
                if out && running.as_ref() != Some(&q.id) {
                    dropped.push(q.id.clone());
                }
                !out
            });
            if let Some(id) = running {
                lane.stop_for_good();
                stopped.push(id);
            }
        }
        // (Those that waited for the bucket, or rested, won't go on: their keys let go of.)
        for id in &dropped {
            self.sending.remove(id);
        }
        self.given_up.retain(|_, at| at.elapsed() < LEFT_KEPT);
        for id in stopped.iter().chain(&dropped) {
            self.given_up.insert(id.clone(), Instant::now());
        }
        (stopped, dropped)
    }

    /// The items the rules leave alone: those with a job already, and those whose job failed or
    /// was given up less than `lately` ago.
    pub(super) fn left_alone(&self, lately: Duration) -> HashSet<String> {
        let mut left: HashSet<String> = HashSet::new();
        for lane in [&self.up, &self.down] {
            left.extend(lane.running.iter().chain(&lane.queue).map(|q| q.id.clone()));
        }
        let failed = self.failed.iter().filter(|(_, f)| f.at.elapsed() < lately);
        left.extend(failed.map(|(id, _)| id.clone()));
        let given_up = self.given_up.iter().filter(|(_, at)| at.elapsed() < lately);
        left.extend(given_up.map(|(id, _)| id.clone()));
        left
    }

    /// What is under way for the items `items`, said in each one's [`crate::Cloud`].
    fn annotate(&self, items: &mut [Item]) {
        let lanes = [(Way::Up, &self.up), (Way::Down, &self.down)];
        let idle = |l: &Lane| l.queue.is_empty() && l.running.is_none();
        if lanes.iter().all(|(_, l)| idle(l)) && self.failed.is_empty() {
            return;
        }
        let waiting: HashSet<&str> = lanes
            .iter()
            .flat_map(|(_, l)| &l.queue)
            .map(|j| j.id.as_str())
            .collect();
        for it in items {
            let c = &mut it.cloud;
            let moves = lanes
                .iter()
                .find(|(_, l)| l.running.as_ref().is_some_and(|j| j.id == it.id));
            if let Some((way, l)) = moves {
                c.moving = Some(way.as_str().to_owned());
                (c.done, c.total) = l.progress.unwrap_or((0, 0));
            } else if waiting.contains(it.id.as_str()) {
                c.waiting = true;
            } else if let Some(f) = self.failed.get(&it.id) {
                c.failed = Some(CloudFailed {
                    what: f.what.as_str().to_owned(),
                    error: f.why.text.clone(),
                    code: f.why.code.as_str().to_owned(),
                });
            }
        }
    }

    /// Job `job` queued, ahead of the others when `first` (a restore someone waits for):
    /// why not when it can't be.
    pub(super) fn put(&mut self, job: Job, first: bool, max: usize) -> Result<(), Refusal> {
        let way = job.what.way();
        // (Under way and not stopped, for good or to make way: it is done already.)
        let lane = self.lane(way);
        if !lane.stop.load(Ordering::Relaxed) && lane.running.as_ref() == Some(&job) {
            return Ok(());
        }
        let queued = lane.queue.contains(&job);
        if queued && !first {
            return Ok(());
        }
        if !queued && self.queued() >= max {
            return Err(Code::Busy.why(format!("the archive's queue is full ({max})")));
        }
        // (The other way queued before, or this one further back: this one instead.)
        for l in [&mut self.up, &mut self.down] {
            l.queue.retain(|q| q.id != job.id);
        }
        let queue = &mut self.lane_mut(way).queue;
        if first {
            queue.push_front(job);
        } else {
            queue.push_back(job);
        }
        if way == Way::Down {
            self.rest_upload();
        }
        Ok(())
    }

    /// The job `job` ended, `done` or not: put back in its queue when it only made way for
    /// another. Whether it did.
    fn over(&mut self, job: &Job, done: bool) -> bool {
        let lane = self.lane_mut(job.what.way());
        let rested = std::mem::take(&mut lane.paused) && !done;
        lane.running = None;
        lane.progress = None;
        lane.sends = false;
        let there = lane.queue.iter().any(|q| q.id == job.id);
        if rested && !there {
            lane.queue.push_front(job.clone());
        } else if done && there {
            // (Queued again as it was paused, and through all the same.)
            lane.queue.retain(|q| q != job);
        }
        rested
    }
}

/// How a job ended badly: the bucket didn't answer (tried again later), or it can't be
/// done (said and dropped).
#[derive(Debug)]
pub(crate) enum JobError {
    Wait(Refusal),
    Fail(Refusal),
}

impl JobError {
    /// By the error of a call of the bucket.
    pub(crate) fn of(e: &io::Error) -> JobError {
        let why = code_of(e).why(said(e));
        if unreachable(e) {
            JobError::Wait(why)
        } else {
            JobError::Fail(why)
        }
    }

    /// By the error of a fetch from the bucket into a file here: a full disk is this one's.
    pub(crate) fn of_fetch(e: &io::Error) -> JobError {
        if no_room(e) {
            JobError::Fail(Code::NoRoom.why(said(e)))
        } else {
            JobError::of(e)
        }
    }

    /// It can't be done, for `why`, which has no code of its own.
    pub(crate) fn failed(why: impl fmt::Display) -> JobError {
        JobError::Fail(Code::Failed.why(why))
    }
}

/// The one of [`FAILED_CODES`] that says why a call of the bucket failed with `e`.
fn code_of(e: &io::Error) -> Code {
    if sign_in_refused(e) {
        Code::SignInRefused
    } else if store_is_full(e) {
        Code::StoreFull
    } else if unreachable(e) {
        Code::StoreUnreachable
    } else {
        match trouble(e) {
            Trouble::Stopped => Code::Cancelled,
            Trouble::Refused => Code::RefusedByStore,
            _ => Code::Failed,
        }
    }
}

/// Whether `e` is the place itself being full: a folder's disk, a store's own answer, or what
/// a service says of it through rclone.
fn store_is_full(e: &io::Error) -> bool {
    const CODES: [&str; 4] = [
        "InsufficientStorage",
        "QuotaExceeded",
        "StorageFull",
        "XMinioStorageFull",
    ];
    const WORDS: [&str; 5] = [
        "storagequotaexceeded",
        "storage quota",
        "insufficient_space",
        "no space left",
        "disk full",
    ];
    if let Some(r) = idn_s3::refusal(e) {
        return r.status == 507 || r.code.as_deref().is_some_and(|c| CODES.contains(&c));
    }
    if matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    ) {
        return true;
    }
    let text = e.to_string().to_ascii_lowercase();
    WORDS.iter().any(|w| text.contains(w))
}

/// Who asks that an item be sent to the bucket, or its file removed.
#[derive(Clone, Copy)]
pub(super) enum Ask<'a> {
    /// A copy asked for: its file stays.
    Copy,
    /// Archived, asked for.
    Archive,
    /// Archived by the rule of days, now (Unix seconds).
    Rule(&'a ArchiveSettings, u64),
    /// A copy sent by the rule of minutes.
    CopyRule,
    /// Archived to make room on the disk.
    Room(&'a ArchiveSettings),
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JobError::Wait(e) | JobError::Fail(e) => e.fmt(f),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How many items this thread asked [`LibraryServer::archive_refusal`] about.
    pub(super) static ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The refusal of an item an upload is replacing.
fn coming_in() -> Refusal {
    Code::Busy.why("new bytes are coming in for it")
}

impl LibraryServer {
    /// Why item `e` isn't taken as `ask` asks now (`None`: it may be). By the rule one a
    /// program marks as in use, one too small or not read for too few days is left too; a
    /// recording only with its own days set.
    pub(super) fn archive_refusal(
        &self,
        ix: &index::Index,
        e: &Entry,
        busy: &Busy,
        ask: Ask<'_>,
    ) -> Option<Refusal> {
        #[cfg(test)]
        ASKED.set(ASKED.get() + 1);
        let no = |code: Code, why: &str| Some(code.why(why));
        let copy = matches!(ask, Ask::Copy | Ask::CopyRule);
        if e.archived.is_some() {
            return no(Code::Failed, "archived already");
        }
        if copy && e.copy.is_some() {
            return no(Code::Failed, "copied already");
        }
        let rec = e.kind == crate::recording::KIND;
        if e.path.starts_with('@') {
            return no(
                Code::Failed,
                "in an indexed folder (only the library's own folder is archived)",
            );
        }
        if !rec && e.sha256.is_none() {
            return no(
                Code::Busy,
                "its SHA-256 isn't worked out yet: try again shortly",
            );
        }
        if rec {
            let Some(dir) = ix.full(&e.path).filter(|d| d.is_dir()) else {
                return no(Code::Failed, "its folder isn't in the library's folder now");
            };
            // (One being made or fetched isn't whole yet: not sent even as a copy.)
            if copy && let Some(why) = recordings::unfinished(&dir) {
                return Some(Code::InUse.why(why));
            }
            if recordings::sound_files(&dir).is_empty() {
                return no(
                    Code::Failed,
                    "a recording with no sound files in its folder",
                );
            }
        } else if ix.full(&e.path).is_none_or(|p| !p.is_file()) {
            return no(Code::Failed, "its file isn't in the library's folder now");
        }
        if copy && busy.arriving.contains(&e.id) {
            return Some(coming_in());
        }
        // (Without being asked, a recording only once nobody is at it.)
        if matches!(ask, Ask::CopyRule) && rec {
            let dir = ix.full(&e.path)?;
            let idle = self.archive.idle(true);
            let why = self.recording_in_use(&e.id, &dir, busy, idle)?;
            return Some(Code::InUse.why(why));
        }
        if copy {
            return None;
        }
        if let Some(why) = self.keeps_file(ix, e, busy) {
            return Some(why);
        }
        if let Ask::Rule(s, _) | Ask::Room(s) = ask {
            if !ix.holders(&e.id).is_empty() {
                return no(Code::InUse, "held in use");
            }
            if e.size < s.min_bytes {
                return no(Code::InUse, "smaller than the rule's least");
            }
        }
        if let Ask::Rule(s, now) = ask {
            let days = if rec {
                s.recordings_after_days
            } else {
                s.after_days
            };
            if days == 0 && rec {
                return no(
                    Code::Failed,
                    "the rule leaves recordings (recordings_after_days: 0)",
                );
            }
            if days == 0 {
                return no(Code::Failed, "the rule is off (after_days: 0)");
            }
            let last = e.used.max(e.mtime).max(e.added);
            if now.saturating_sub(last) < u64::from(days) * 86_400 {
                return no(Code::InUse, "read or changed lately");
            }
        }
        None
    }

    /// Why the file of `e` has to stay here now (`None`: it may be removed once its bytes are
    /// known to be in the bucket): asked again at the moment it is removed, with `busy` held
    /// still ([`LibraryServer::held_still`]).
    pub(super) fn keeps_file(&self, ix: &index::Index, e: &Entry, busy: &Busy) -> Option<Refusal> {
        if busy.arriving.contains(&e.id) {
            return Some(coming_in());
        }
        if e.pinned {
            return Some(Code::Pinned.why("pinned: its file stays here until it is unpinned"));
        }
        if let Some(why) = self.archive.holds.why(&e.id) {
            return Some(Code::InUse.why(format!("held by a program ({why})")));
        }
        let recording = e.kind == crate::recording::KIND;
        let idle = self.archive.idle(recording);
        if recording {
            let dir = ix.full(&e.path)?;
            let why = self.recording_in_use(&e.id, &dir, busy, idle)?;
            return Some(Code::InUse.why(why));
        }
        let ago = self.archive.read_ago(&e.id).filter(|ago| *ago < idle)?;
        Some(Code::InUse.why(format!(
            "its file was read {} s ago (played or fetched): archived once unread for {} s",
            ago.as_secs(),
            idle.as_secs()
        )))
    }

    /// An archive event on the feed (its entry not changed: `touched`).
    pub(super) fn tell_event(&self, kind: &'static str, id: &str, detail: Value) {
        let mut ix = self.index.lock_ok();
        ix.tell(kind, id, Some(detail));
        self.touched(&ix);
    }

    /// Item `id`'s job `what` failed with `why`: told on the feed.
    pub(super) fn tell_failed(&self, id: &str, what: What, why: &Refusal) {
        self.tell_event(
            "archive_failed",
            id,
            json!({"what": what.as_str(), "error": why.text, "code": why.code}),
        );
    }

    /// What the archive does for `items` now, said in each one's `cloud`, and who holds them.
    pub(crate) fn annotate_cloud(&self, items: &mut [Item]) {
        self.archive.holds.annotate(items);
        self.archive.jobs.lock_ok().annotate(items);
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
}

impl LibraryServer {
    /// The next job of the way `way`, under way from now on, and what stops it (`None`: none to
    /// do now). Not one of an item the other thread is busy with; while uploads rest
    /// ([`Jobs::uploads_rest`]), only the removal of a file whose bytes are in the
    /// bucket already.
    fn next_job(&self, way: Way) -> Option<(Job, Arc<AtomicBool>)> {
        if self.archive.jobs.lock_ok().lane(way).queue.is_empty() {
            return None;
        }
        let ix = self.index.lock_ok();
        let mut j = self.archive.jobs.lock_ok();
        if j.waiting() {
            return None;
        }
        let other = match way {
            Way::Up => &j.down,
            Way::Down => &j.up,
        };
        let other = other.running.as_ref().map(|r| r.id.clone());
        let rest = way == Way::Up && j.uploads_rest();
        let sends_nothing =
            |q: &Job| q.what == What::Archive && ix.get(&q.id).is_some_and(|e| e.copy.is_some());
        let free = |q: &Job| other.as_ref() != Some(&q.id);
        let lane = j.lane_mut(way);
        // (Those that send nothing first: they take a moment, and make room here.)
        let at = lane
            .queue
            .iter()
            .position(|q| free(q) && sends_nothing(q))
            .or_else(|| lane.queue.iter().position(free).filter(|_| !rest))?;
        let job = lane.queue.remove(at)?;
        lane.stop = Arc::new(AtomicBool::new(false));
        lane.running = Some(job.clone());
        lane.progress = None;
        lane.paused = false;
        lane.sends = false;
        Some((job, lane.stop.clone()))
    }

    /// What is tidied now and then, on the uploads' thread: the objects to be deleted, the
    /// fetched copies, and once a day what was left half sent or half fetched.
    fn tidy(&self, set: &ArchiveSettings) {
        let due = |at: Option<Instant>, every: Duration| at.is_none_or(|t| t.elapsed() >= every);
        {
            let mut j = self.archive.jobs.lock_ok();
            if j.waiting() || !due(j.tidy_at, Duration::from_secs(60)) {
                return;
            }
            j.tidy_at = Some(Instant::now());
        }
        self.delete_due();
        self.tidy_stage(set.stage_keep);
        self.archive.listened.prune(&self.dir);
        {
            let mut j = self.archive.jobs.lock_ok();
            // (Not ahead of what someone waits for.)
            if !due(j.cleared_at, LEFT_KEPT) || j.queued() > 0 {
                return;
            }
            j.cleared_at = Some(Instant::now());
        }
        self.clear_left(set);
    }
}

/// One of the archive's two threads, the one for jobs that go the way `way`: the store brought
/// up (its location opened here, not as the library opens), one job at a time; a bucket that
/// doesn't answer waited for. Both look at the rules ([`LibraryServer::look_at_rules`]), the
/// uploads' also at the trash's objects and the fetched copies ([`LibraryServer::tidy`]).
pub(super) fn worker(lib: Weak<LibraryServer>, stop: Arc<AtomicBool>, way: Way) {
    if let Some(s) = lib.upgrade() {
        // (Begun again after a fault of its own: the job it was at is over.)
        let mut j = s.archive.jobs.lock_ok();
        let lane = j.lane_mut(way);
        lane.running = None;
        lane.progress = None;
    }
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
        s.look_at_rules(&set);
        if way == Way::Up {
            s.tidy(&set);
        }
        let Some((job, halt)) = s.next_job(way) else {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };
        let r = match job.what {
            What::Copy => s.copy_one(&job.id, &halt),
            What::Archive => s.archive_one(&job.id, &halt),
            What::Small => s.send_small(&job.id, &halt),
            What::Restore(keep) => s.restore_from_cloud(&job.id, keep, &halt),
        };
        let state = s.bucket_state();
        let mut j = s.archive.jobs.lock_ok();
        let rested = j.over(&job, r.is_ok());
        match r {
            Ok(()) => {
                j.wait_until = None;
                j.backoff = Duration::ZERO;
                j.failed.remove(&job.id);
                // (The bucket answers and the job went through: nothing is wrong now.)
                j.last_error = None;
            }
            // It made way for another: queued still, its key and what it has kept.
            Err(_) if rested => {}
            // Stopped: dropped, not tried again unless asked. What it sent or fetched goes.
            Err(_) if halt.load(Ordering::Relaxed) => {
                j.sending.remove(&job.id);
                j.tidy_at = None;
                drop(j);
                // (The library closing says nothing, and what was fetched is gone on from.)
                if !stop.load(Ordering::Relaxed) {
                    if job.what.restores() {
                        s.forget_fetched(&job.id);
                    }
                    let why = Code::Cancelled.why("stopped");
                    s.tell_failed(&job.id, job.what, &why);
                }
            }
            Err(JobError::Wait(e)) => {
                // (Tried again first once the bucket answers.)
                let queue = &mut j.lane_mut(way).queue;
                if queue.iter().all(|q| q.id != job.id) {
                    queue.push_front(job);
                }
                j.wait_for_bucket(&set, state, e.text);
            }
            Err(JobError::Fail(e)) => {
                j.last_error = Some(format!("{}: {e}", job.id));
                j.has_failed(&job.id, job.what, e.clone());
                drop(j);
                s.tell_failed(&job.id, job.what, &e);
            }
        }
    }
}
