//! The sender's loop: what it sends and removes in turn, how much at once, and when what
//! failed is tried again.

use super::reads::note_places;
use super::removals::{delete, unmark};
use super::uploads::upload;
use super::*;

/// The recordings waiting to be sent, with their files' sizes (read once, when each is
/// first queued), for the status.
#[derive(Default)]
struct Waiting {
    sizes: BTreeMap<u64, u64>,
    bytes: u64,
}

impl Waiting {
    /// `id` counted (once), its file's size read now.
    fn add(&mut self, dir: &std::path::Path, id: u64) {
        if self.sizes.contains_key(&id) {
            return;
        }
        let n = std::fs::metadata(crate::record::path(dir, id)).map_or(0, |m| m.len());
        self.sizes.insert(id, n);
        self.bytes += n;
    }

    /// `id` no longer waiting.
    fn remove(&mut self, id: u64) {
        if let Some(n) = self.sizes.remove(&id) {
            self.bytes -= n;
        }
    }
}

/// The wait after `n` tries (from 1) of one recording's upload or one object's removal
/// failed: the back-off's, `retry_first` doubled each time up to `retry_max`.
fn retry_wait(s: &ClipSettings, n: u32) -> Duration {
    idn_common::backoff::after(s.retry_first, s.retry_max, n)
}

/// What failed and waits for its next try, each by itself.
struct Retries<K> {
    /// Tries that failed so far, and when the next is due (none: queued or running now).
    of: BTreeMap<K, (u32, Option<tokio::time::Instant>)>,
}

impl<K: Ord + Clone> Retries<K> {
    fn new() -> Retries<K> {
        Retries {
            of: BTreeMap::new(),
        }
    }

    fn contains(&self, k: &K) -> bool {
        self.of.contains_key(k)
    }

    fn remove(&mut self, k: &K) {
        self.of.remove(k);
    }

    /// The tries of `k` that failed so far.
    fn failed(&self, k: &K) -> u32 {
        self.of.get(k).map_or(0, |t| t.0)
    }

    /// `k`'s `n`th try failed: the next at `due`.
    fn wait(&mut self, k: K, n: u32, due: tokio::time::Instant) {
        self.of.insert(k, (n, Some(due)));
    }

    /// Those whose wait is over at `now`, each given once.
    fn take_due(&mut self, now: tokio::time::Instant) -> Vec<K> {
        let mut out = Vec::new();
        for (k, (_, due)) in &mut self.of {
            if due.is_some_and(|d| d <= now) {
                *due = None;
                out.push(k.clone());
            }
        }
        out
    }

    /// How many wait for their next try.
    fn waiting(&self) -> usize {
        self.of.values().filter(|(_, due)| due.is_some()).count()
    }

    /// When the next one's wait is over.
    fn next_due(&self) -> Option<tokio::time::Instant> {
        self.of.values().filter_map(|(_, due)| *due).min()
    }
}

/// The sender: recordings and removals in turn, [`ClipSettings::uploads`] at once. After
/// a recording's first try failed everything waits the back-off (the bucket may be out of
/// reach); after that it waits by itself, tried again behind the recordings not tried yet
/// and the removals, so one the bucket refuses holds up none of them. A removal that
/// was refused is tried again alone too, [`ClipSettings::delete_tries`] times at most; one
/// whose place is out of reach waits with all the others of that place, however long. Ends
/// once its queue's senders are gone (the hub dropped) and what runs is done; what is left
/// is marked in the store for the next start.
pub(super) async fn run(sh: Arc<Shared>, mut rx: mpsc::Receiver<Job>) {
    let mut s = Sending::new(sh);
    loop {
        s.begin_turn();
        s.start_work();
        s.publish();
        if !s.open && s.work.is_empty() {
            return;
        }
        let wake = s.wake_at();
        tokio::select! {
            j = rx.recv(), if s.open => s.on_job(j),
            Some(done) = s.work.join_next(), if !s.work.is_empty() => {
                // (Uploads and removals always end with what became of them.)
                if let Ok(done) = done {
                    s.on_done(done);
                }
            }
            _ = tokio::time::sleep_until(wake.unwrap_or_else(tokio::time::Instant::now)),
                if wake.is_some() => {}
        }
    }
}

/// What the sender ([`run`]) keeps from one turn of its loop to the next.
struct Sending {
    sh: Arc<Shared>,
    /// Recordings not tried yet, and those whose upload failed and is due again.
    uploads: BTreeSet<u64>,
    again: BTreeSet<u64>,
    deletes: BTreeSet<ClipAt>,
    /// Those being sent, and being removed, now.
    sending: BTreeSet<u64>,
    removing: BTreeSet<ClipAt>,
    /// Removals with no place noted that aren't in the store in use.
    elsewhere: BTreeSet<ClipAt>,
    /// The places out of reach, with the tries that failed in a row at each.
    away: BTreeMap<Option<ClipPlace>, u32>,
    /// Those not in the host's list with removals owed there (said).
    unlisted: BTreeSet<Option<ClipPlace>>,
    /// Those with no place noted were looked for (once a start).
    looked: bool,
    waiting: Waiting,
    /// Uploads and removals that failed.
    unsent: Retries<u64>,
    tries: Retries<ClipAt>,
    work: tokio::task::JoinSet<Done>,
    backoff: idn_common::backoff::Backoff,
    /// Nothing is started until then.
    paused: Option<tokio::time::Instant>,
    /// How often in a row the marks couldn't be read, and when they are read again.
    marks_failed: u32,
    marks_due: Option<tokio::time::Instant>,
    /// Its queue's senders are there.
    open: bool,
}

impl Sending {
    fn new(sh: Arc<Shared>) -> Sending {
        let backoff =
            idn_common::backoff::Backoff::new(sh.settings.retry_first, sh.settings.retry_max);
        Sending {
            sh,
            uploads: BTreeSet::new(),
            again: BTreeSet::new(),
            deletes: BTreeSet::new(),
            sending: BTreeSet::new(),
            removing: BTreeSet::new(),
            elsewhere: BTreeSet::new(),
            away: BTreeMap::new(),
            unlisted: BTreeSet::new(),
            looked: false,
            waiting: Waiting::default(),
            unsent: Retries::new(),
            tries: Retries::new(),
            work: tokio::task::JoinSet::new(),
            backoff,
            paused: None,
            marks_failed: 0,
            marks_due: None,
            open: true,
        }
    }

    /// The marks read again after a nudge was missed, and what waited long enough queued.
    fn begin_turn(&mut self) {
        let now = tokio::time::Instant::now();
        let due = self.marks_due.take_if(|d| *d <= now).is_some();
        if self.open && (self.sh.missed.swap(false, Ordering::Relaxed) || due) {
            self.work.spawn(load_marks(self.sh.clone()));
        }
        if !self.looked && self.sh.hub().is_some() {
            self.looked = true;
            drop(tokio::spawn(note_places(self.sh.clone())));
        }
        if self.paused.is_some_and(|p| p <= now) {
            self.paused = None;
        }
        // Uploads and removals whose wait is over, queued again.
        self.again.extend(self.unsent.take_due(now));
        self.deletes.extend(
            self.tries
                .take_due(now)
                .into_iter()
                .filter(|k| !self.removing.contains(k)),
        );
    }

    /// As much started as may run at once: recordings not tried yet, then removals, then
    /// the recordings that failed.
    fn start_work(&mut self) {
        if !self.open || self.paused.is_some() {
            return;
        }
        let most = self.sh.settings.uploads.max(1);
        while self.sending.len() + self.removing.len() < most {
            if let Some(id) = self.uploads.pop_first() {
                self.sending.insert(id);
                self.work.spawn(uploading(self.sh.clone(), id));
            } else if let Some(key) = self.deletes.pop_first() {
                self.removing.insert(key.clone());
                self.work.spawn(deleting(self.sh.clone(), key));
            } else if let Some(id) = self.again.pop_first() {
                self.sending.insert(id);
                self.work.spawn(uploading(self.sh.clone(), id));
            } else {
                break;
            }
        }
    }

    /// What waits, for the status.
    fn publish(&self) {
        let sh = &self.sh;
        sh.waiting
            .store(self.waiting.sizes.len() as u64, Ordering::Relaxed);
        sh.waiting_bytes
            .store(self.waiting.bytes, Ordering::Relaxed);
        let owed =
            self.deletes.len() + self.removing.len() + self.tries.waiting() + self.elsewhere.len();
        sh.delete_waiting.store(owed as u64, Ordering::Relaxed);
    }

    /// The next moment something waits for: the pause's end, a failed one's next try.
    fn wake_at(&self) -> Option<tokio::time::Instant> {
        [
            self.unsent.next_due(),
            self.tries.next_due(),
            self.paused,
            self.marks_due,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Asked to do `j`; `None`: nobody is left to ask.
    fn on_job(&mut self, j: Option<Job>) {
        match j {
            Some(Job::Upload(id)) => self.queue_upload(id),
            Some(Job::Delete(key)) => {
                if !self.removing.contains(&key) && !self.tries.contains(&key) {
                    self.deletes.insert(key);
                }
            }
            Some(Job::Marks) => {
                self.work.spawn(load_marks(self.sh.clone()));
            }
            None => self.open = false,
        }
    }

    /// Recording `id` queued, unless it is being sent or waits for its next try.
    fn queue_upload(&mut self, id: u64) {
        if !self.sending.contains(&id) && !self.unsent.contains(&id) {
            self.uploads.insert(id);
            self.waiting.add(&self.sh.dir, id);
        }
    }

    /// A piece of the work ended.
    fn on_done(&mut self, done: Done) {
        match done {
            Done::Uploaded(id) => self.on_uploaded(id),
            Done::UploadedGone(id, key) => {
                self.on_uploaded(id);
                if !self.removing.contains(&key) {
                    self.deletes.insert(key);
                }
            }
            Done::Nothing(id) => self.upload_over(id),
            Done::Later(id, e) => self.on_upload_failed(id, e),
            Done::Unread(id, e) => self.on_unread(id, e),
            Done::Held(id, e) => {
                self.upload_over(id);
                self.sh
                    .log(&format!("recording {id} kept on this machine: {e}"));
            }
            Done::Deleted(key) => self.on_deleted(&key),
            Done::DeleteElsewhere(key, why) => self.on_delete_elsewhere(key, why),
            Done::DeleteLater(key, e) => self.on_delete_failed(key, e),
            Done::Marks(ids, keys, failed) => {
                self.on_marks(ids, keys);
                self.on_marks_read(failed);
            }
        }
    }

    /// Recording `id` needs nothing more.
    fn upload_over(&mut self, id: u64) {
        self.sending.remove(&id);
        self.unsent.remove(&id);
        self.waiting.remove(id);
    }

    /// The bucket took recording `id`.
    fn on_uploaded(&mut self, id: u64) {
        self.upload_over(id);
        self.sh.uploaded.fetch_add(1, Ordering::Relaxed);
        self.backoff.reset();
        *self.sh.last_error.lock_ok() = None;
    }

    /// Recording `id` wasn't sent: tried again after its wait.
    fn on_upload_failed(&mut self, id: u64, e: String) {
        use tokio::time::Instant;
        self.sending.remove(&id);
        let n = self.unsent.failed(&id) + 1;
        let mut wait = retry_wait(&self.sh.settings, n);
        // (Its first failure: the bucket may be out of reach for all.)
        if n == 1 {
            let pause = self.backoff.next();
            wait = wait.max(pause);
            self.paused = Some(Instant::now() + pause);
        }
        self.unsent.wait(id, n, Instant::now() + wait);
        self.sh.log(&format!(
            "the bucket: recording {id}: {e} (tried again in {} s)",
            wait.as_secs_f32().ceil()
        ));
        *self.sh.last_error.lock_ok() = Some(e);
    }

    /// Recording `id`'s file can't be read now: tried again by itself, the bucket has no
    /// part in it.
    fn on_unread(&mut self, id: u64, e: String) {
        self.sending.remove(&id);
        let n = self.unsent.failed(&id) + 1;
        let due = tokio::time::Instant::now() + retry_wait(&self.sh.settings, n);
        self.unsent.wait(id, n, due);
        if n == 1 {
            self.sh
                .log(&format!("recording {id}: {e} (tried again until it can)"));
        }
        *self.sh.last_error.lock_ok() = Some(e);
    }

    /// The object `key` is gone: its place answers.
    fn on_deleted(&mut self, key: &ClipAt) {
        self.removing.remove(key);
        self.tries.remove(key);
        self.away.remove(&key.place);
        self.unlisted.remove(&key.place);
        *self.sh.last_error.lock_ok() = None;
    }

    /// The object `key` isn't where it can be removed: owed until another start.
    fn on_delete_elsewhere(&mut self, key: ClipAt, why: String) {
        self.removing.remove(&key);
        self.tries.remove(&key);
        self.sh
            .log(&format!("{} is still to be removed: {why}", key.key));
        // (Owed with nothing said of why: the status showed no error.)
        *self.sh.last_error.lock_ok() = Some(why);
        self.elsewhere.insert(key);
    }

    /// The object `key` wasn't removed: with its place out of reach it waits with all of
    /// that place; refused, it is tried again by itself, up to the most tries.
    fn on_delete_failed(&mut self, key: ClipAt, e: io::Error) {
        self.removing.remove(&key);
        let n = self.tries.failed(&key) + 1;
        *self.sh.last_error.lock_ok() = Some(match &key.place {
            Some(p) if self.sh.place.as_ref() != Some(p) => format!("{p}: {e}"),
            _ => e.to_string(),
        });
        if !refused(&e) {
            self.place_away(key, &e);
        } else if n >= self.sh.settings.delete_tries.max(1) {
            // Left in the bucket for good (a lock or versioning may keep it): counted,
            // said once, its mark taken off.
            self.tries.remove(&key);
            self.sh.delete_failed.fetch_add(1, Ordering::Relaxed);
            self.sh.log(&format!(
                "{} left in the bucket: removing it failed {n} times ({e})",
                key.key
            ));
            drop(tokio::spawn(unmark(self.sh.clone(), key)));
        } else {
            let due = tokio::time::Instant::now() + retry_wait(&self.sh.settings, n);
            self.tries.wait(key, n, due);
        }
    }

    /// The place of `key` is out of reach: that removal is owed, with all of that place's,
    /// until it is back.
    fn place_away(&mut self, key: ClipAt, e: &io::Error) {
        let failed = self.away.entry(key.place.clone()).or_insert(0);
        *failed = failed.saturating_add(1);
        let due = tokio::time::Instant::now() + retry_wait(&self.sh.settings, *failed);
        let (same, others): (BTreeSet<ClipAt>, BTreeSet<ClipAt>) =
            std::mem::take(&mut self.deletes)
                .into_iter()
                .partition(|k| k.place == key.place);
        self.deletes = others;
        if !not_found(e) {
            self.unlisted.remove(&key.place);
        } else if self.unlisted.insert(key.place.clone()) {
            self.sh.log(&format!(
                "{} still to be removed where they were put, which isn't in the list now: they \
                 wait for it ({e})",
                same.len() + 1
            ));
        }
        for k in same.into_iter().chain([key]) {
            let n = self.tries.failed(&k);
            self.tries.wait(k, n, due);
        }
    }

    /// The marks were read; or not all of them (why): again after the back-off, or what they
    /// name would wait for the next start.
    fn on_marks_read(&mut self, failed: Option<String>) {
        let Some(e) = failed else {
            self.marks_failed = 0;
            self.marks_due = None;
            return;
        };
        self.marks_failed = self.marks_failed.saturating_add(1);
        let wait = retry_wait(&self.sh.settings, self.marks_failed);
        self.marks_due = Some(tokio::time::Instant::now() + wait);
        if self.marks_failed == 1 {
            self.sh.log(&format!("{e} (read again until it can)"));
        }
        *self.sh.last_error.lock_ok() = Some(e);
    }

    /// The store's marks: what isn't known yet is queued.
    fn on_marks(&mut self, ids: Vec<u64>, keys: Vec<ClipAt>) {
        for id in ids {
            self.queue_upload(id);
        }
        self.deletes.extend(
            keys.into_iter()
                .filter(|k| !self.removing.contains(k) && !self.tries.contains(k))
                .filter(|k| !self.elsewhere.contains(k)),
        );
    }
}

/// The store's marks, read off the runtime.
async fn load_marks(sh: Arc<Shared>) -> Done {
    tokio::task::spawn_blocking(move || {
        let Some(hub) = sh.hub() else {
            return Done::Marks(Vec::new(), Vec::new(), None);
        };
        let mut failed = None;
        // (Kept on this machine now: those marked before play from their files, and are
        // sent once there is a bucket again.)
        let ids = if sh.store.is_some() {
            hub.store.clip_uploads().unwrap_or_else(|e| {
                failed = Some(format!("reading those to send: {e}"));
                Vec::new()
            })
        } else {
            Vec::new()
        };
        let keys = hub.store.clip_deletes().unwrap_or_else(|e| {
            failed = Some(format!("reading those to remove: {e}"));
            Vec::new()
        });
        Done::Marks(ids, keys, failed)
    })
    .await
    .unwrap_or_else(|e| {
        let why = format!("reading what waits: {e}");
        Done::Marks(Vec::new(), Vec::new(), Some(why))
    })
}

/// [`upload`], or one that panicked (the host's store is its own code) held until the next
/// start. (Its place among those at once was lost, and after a few nothing was sent.)
async fn uploading(sh: Arc<Shared>, id: u64) -> Done {
    tokio::spawn(upload(sh, id))
        .await
        .unwrap_or_else(|e| Done::Held(id, format!("sending it: {e}")))
}

/// [`delete`], or one that panicked still owed at the next start, as [`uploading`].
async fn deleting(sh: Arc<Shared>, at: ClipAt) -> Done {
    tokio::spawn(delete(sh, at.clone()))
        .await
        .unwrap_or_else(|e| Done::DeleteElsewhere(at, format!("removing it: {e}")))
}

#[cfg(test)]
mod tests;
