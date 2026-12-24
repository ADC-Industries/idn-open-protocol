//! Recordings kept in an S3-compatible bucket (§V.7). A talk records to its file in
//! `rec/` as always; once its entry is written, the file is made into an Ogg Opus file
//! (what `/sound` serves) and sent to the bucket, and the file on disk is removed only
//! once the bucket has confirmed it. While the bucket can't be reached, recordings wait on
//! disk and are tried again after a back-off, also after a restart (each is marked in the
//! store, in the write that indexes it, until its upload is confirmed). One the bucket
//! refuses waits by itself and holds up none of the others. Removing a
//! recording (the API, the retention) removes its object too: a bucket with versioning or
//! an object lock may refuse that, so a removal that fails is tried a few times
//! ([`ClipSettings::delete_tries`]) and then left in the bucket for good (counted and
//! logged), never holding up the entry's removal.
//!
//! The bucket is the host program's to give ([`ClipStore`]): Voice holds no S3 client of
//! its own. All of this runs on a thread of its own with a small runtime of its own, fed
//! by a bounded queue: neither the hub's lock nor anyone's sound ever waits for the
//! bucket, or for a file being made into a clip.

use crate::hub::Hub;
use crate::store::Transmission;
use idn_common::sync::LockOk as _;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::mpsc;

/// What a [`ClipStore`] call gives: a boxed future that may borrow the store alone (a key
/// or body it needs later is copied into it).
pub type ClipFuture<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

/// A bucket recordings are kept in (an S3-compatible service), as the host program gives
/// it. Each call is one request; Voice tries again itself (after a back-off) and bounds
/// each call's time ([`ClipSettings::timeout`]). Its errors are shown in the health and
/// the log: they must never carry a credential.
pub trait ClipStore: Send + Sync + 'static {
    /// Puts `body` at `key`, replacing what is there, as `content_type`.
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()>;
    /// The object at `key`; `None` when there is none.
    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>>;
    /// Removes the object at `key`; one already gone is no error.
    fn delete(&self, key: &str) -> ClipFuture<'_, ()>;
}

/// What each object is sent as.
pub const CONTENT_TYPE: &str = "audio/ogg; codecs=opus";

/// A bucket in memory, for tests and trials: told to fail ([`MemoryClips::set_down`]),
/// each call fails as a bucket that can't be reached does.
#[derive(Default)]
pub struct MemoryClips {
    /// Each object: its bytes and its content type.
    objects: Mutex<BTreeMap<String, (Vec<u8>, String)>>,
    down: AtomicBool,
    /// Removals refused, as a bucket with an object lock refuses them.
    locked: AtomicBool,
}

impl MemoryClips {
    pub fn new() -> Arc<MemoryClips> {
        Arc::new(MemoryClips::default())
    }

    /// Every call fails from now on (`true`), or works again.
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// Every removal refused from now on (`true`), as a bucket with an object lock
    /// refuses it, or taken again.
    pub fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::SeqCst);
    }

    /// The keys there, in order.
    pub fn keys(&self) -> Vec<String> {
        self.objects.lock_ok().keys().cloned().collect()
    }

    /// The object at `key`: its bytes and content type.
    pub fn object(&self, key: &str) -> Option<(Vec<u8>, String)> {
        self.objects.lock_ok().get(key).cloned()
    }

    fn reached(&self) -> io::Result<()> {
        if self.down.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "the bucket can't be reached",
            ));
        }
        Ok(())
    }
}

impl ClipStore for MemoryClips {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        let (key, content_type) = (key.to_owned(), content_type.to_owned());
        Box::pin(async move {
            self.reached()?;
            self.objects.lock_ok().insert(key, (body, content_type));
            Ok(())
        })
    }

    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            Ok(self.objects.lock_ok().get(&key).map(|o| o.0.clone()))
        })
    }

    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            if self.locked.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the object is locked",
                ));
            }
            self.objects.lock_ok().remove(&key);
            Ok(())
        })
    }
}

/// How recordings are sent to the bucket, and where.
#[derive(Debug, Clone)]
pub struct ClipSettings {
    /// The keys' first parts (`voice` or `voice/recordings`; empty: none), each made safe
    /// as every part is ([`safe_part`]).
    pub prefix: String,
    /// The site's part of the keys.
    pub site: String,
    /// The first wait after the bucket failed, or refused one recording or removal (5 s);
    /// each next one twice the last, up to [`retry_max`](Self::retry_max) (5 min).
    pub retry_first: Duration,
    pub retry_max: Duration,
    /// Uploads and removals at once (2).
    pub uploads: usize,
    /// Recordings and removals the queue to the sender holds (1024); past it, the marks
    /// in the store are read again.
    pub queue: usize,
    /// The longest one call to the bucket may take (60 s): one that hangs is a failure.
    pub timeout: Duration,
    /// Tries of one object's removal (3, at least 1), each after the back-off; after the
    /// last the object is left in the bucket for good (counted in
    /// [`ClipStatus::delete_failed`], logged).
    pub delete_tries: u32,
    /// What the host calls this store, as the status says it ([`ClipStatus::store`]):
    /// `s3` unless set.
    pub name: &'static str,
}

impl Default for ClipSettings {
    fn default() -> Self {
        ClipSettings {
            name: "s3",
            prefix: String::new(),
            site: "site".into(),
            retry_first: Duration::from_secs(5),
            retry_max: Duration::from_secs(300),
            uploads: 2,
            queue: 1024,
            timeout: Duration::from_secs(60),
            delete_tries: 3,
        }
    }
}

/// A bucket and how recordings go there.
#[derive(Clone)]
pub struct ClipsConfig {
    pub store: Arc<dyn ClipStore>,
    pub settings: ClipSettings,
}

impl std::fmt::Debug for ClipsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipsConfig")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

/// Where recorded sound is kept. Voice itself keeps every recording in `rec/` until it is
/// sent to a bucket; what the host program does with that folder (copied into its
/// database with its other files, or left on disk alone) is its own, named here for the
/// status.
#[derive(Debug, Clone, Default)]
pub enum Recordings {
    /// In `rec/`; the host copies the folder into its database.
    #[default]
    Database,
    /// In `rec/` only.
    Folder,
    /// Sent to a bucket once each talk has ended; `rec/` holds those waiting.
    Bucket(ClipsConfig),
}

impl Recordings {
    /// `database`, `folder` or `s3`.
    pub fn name(&self) -> &'static str {
        match self {
            Recordings::Database => "database",
            Recordings::Folder => "folder",
            Recordings::Bucket(c) => c.settings.name,
        }
    }
}

/// How the recordings' store is doing (the hub's status, the host's health).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClipStatus {
    /// `database`, `folder` or `s3` ([`Recordings::name`]), or the host's own name for
    /// its bucket ([`ClipSettings::name`]).
    pub store: &'static str,
    /// Recordings on disk waiting to be sent (those being sent too).
    pub waiting: u64,
    /// Their files' bytes.
    pub waiting_bytes: u64,
    /// The bucket's last failure, until a call to it works again.
    pub last_error: Option<String>,
    /// Recordings sent since the start.
    pub uploaded: u64,
    /// Objects a removal couldn't take out of the bucket (refused or failing at every
    /// try), left there, since the start.
    pub delete_failed: u64,
}

/// One part of an object's key made safe: lower-case ASCII letters, digits, `-`, `_` and
/// `.` kept (upper case lowered), anything else `-`, at most 64 characters; nothing, or
/// dots alone, never a part.
pub fn safe_part(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if out.chars().all(|c| c == '.') {
        out = "-".repeat(out.len().max(1));
    }
    out
}

/// The key of transmission `t`'s object: `<prefix>/<site>/<yyyy-mm-dd>/<channel or
/// "direct">/<HHMMSS>-<who>-<id>.opus`, the date and time its start's (UTC), `channel` its
/// channel's name as it is now, `who` the talker's stable id (its `from_id`: `person:…`,
/// `driver:…`, a handset's key; a site user's name where it has none), never a display
/// name; every part made safe ([`safe_part`]; the last part at most 64 characters too,
/// `who` cut to fit).
pub fn object_key(prefix: &str, site: &str, t: &Transmission, channel: Option<&str>) -> String {
    let secs = t.start_ms.div_euclid(1000);
    let (y, m, d) = idn_common::epoch::civil_from_days(secs.div_euclid(86_400));
    let day = secs.rem_euclid(86_400);
    let time = format!("{:02}{:02}{:02}", day / 3600, day % 3600 / 60, day % 60);
    let mut parts: Vec<String> = prefix
        .split('/')
        .filter(|p| !p.trim().is_empty())
        .map(safe_part)
        .collect();
    parts.push(safe_part(site));
    parts.push(format!("{y:04}-{m:02}-{d:02}"));
    parts.push(safe_part(channel.unwrap_or("direct")));
    let tail = format!("-{}.opus", t.id);
    let room = 64usize.saturating_sub(time.len() + 1 + tail.len()).max(1);
    let who: String = safe_part(t.from_key()).chars().take(room).collect();
    parts.push(format!("{time}-{who}{tail}"));
    parts.join("/")
}

/// A bucket call held to `limit`: one that takes longer fails as timed out.
async fn bounded<T>(limit: Duration, f: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(limit, f).await.unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the bucket didn't answer in time",
        ))
    })
}

/// What the sender is asked to do.
enum Job {
    /// Send this recording (its entry just written).
    Upload(u64),
    /// Remove this object.
    Delete(String),
    /// Read the store's marks again (at the start, after a nudge the queue had no room for).
    Marks,
}

/// What the sender and its tasks share.
struct Shared {
    store: Arc<dyn ClipStore>,
    settings: ClipSettings,
    /// Voice's folder (`rec/` in it).
    dir: PathBuf,
    log_name: Option<String>,
    /// The hub, once made ([`Clips::attach`]): its store. Held weakly, so the sender ends
    /// with it.
    hub: OnceLock<Weak<Hub>>,
    waiting: AtomicU64,
    waiting_bytes: AtomicU64,
    uploaded: AtomicU64,
    delete_failed: AtomicU64,
    last_error: Mutex<Option<String>>,
    /// A nudge the queue had no room for: the marks are read again.
    missed: AtomicBool,
}

impl Shared {
    fn hub(&self) -> Option<Arc<Hub>> {
        self.hub.get()?.upgrade()
    }

    fn log(&self, msg: &str) {
        crate::log_as(
            self.log_name.as_deref(),
            &format!("voice: recordings: {msg}"),
        );
    }
}

/// The hub's sender of recordings to the bucket: a thread with a runtime of its own (the
/// bucket's calls run there, the reads of `/sound` and replays too), fed by a bounded
/// queue that never waits.
pub(crate) struct Clips {
    sh: Arc<Shared>,
    tx: mpsc::Sender<Job>,
    rt: tokio::runtime::Handle,
}

impl Clips {
    /// The sender of recordings in `dir`'s `rec/` to `cfg`'s bucket; it does nothing until
    /// [`attach`](Self::attach)ed to its hub.
    pub(crate) fn start(
        cfg: ClipsConfig,
        dir: PathBuf,
        log_name: Option<String>,
    ) -> io::Result<Clips> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_name("idn-voice-clips")
            .build()?;
        let handle = rt.handle().clone();
        let (tx, rx) = mpsc::channel(cfg.settings.queue.max(1));
        let sh = Arc::new(Shared {
            store: cfg.store,
            settings: cfg.settings,
            dir,
            log_name,
            hub: OnceLock::new(),
            waiting: AtomicU64::new(0),
            waiting_bytes: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            delete_failed: AtomicU64::new(0),
            last_error: Mutex::new(None),
            missed: AtomicBool::new(false),
        });
        let run_sh = sh.clone();
        std::thread::Builder::new()
            .name("idn-voice-clips".into())
            .spawn(move || rt.block_on(run(run_sh, rx)))?;
        Ok(Clips { sh, tx, rt: handle })
    }

    /// Its hub, made: what the store has marked (to send, to remove) is taken up now.
    pub(crate) fn attach(&self, hub: Weak<Hub>) {
        let _ = self.sh.hub.set(hub);
        self.send(Job::Marks);
    }

    fn send(&self, j: Job) {
        nudge(&self.tx, &self.sh, j);
    }

    /// What the store's writer tells of each recording indexed ([`crate::store::Store::on_recorded`]):
    /// queued to be sent, never waiting.
    pub(crate) fn uploader(&self) -> impl Fn(u64) + Send + Sync + 'static {
        let (tx, sh) = (self.tx.clone(), self.sh.clone());
        move |id| nudge(&tx, &sh, Job::Upload(id))
    }

    /// The object at `key` to be removed (its mark is in the store already).
    pub(crate) fn delete(&self, key: String) {
        self.send(Job::Delete(key));
    }

    pub(crate) fn status(&self) -> ClipStatus {
        ClipStatus {
            store: self.sh.settings.name,
            waiting: self.sh.waiting.load(Ordering::Relaxed),
            waiting_bytes: self.sh.waiting_bytes.load(Ordering::Relaxed),
            last_error: self.sh.last_error.lock_ok().clone(),
            uploaded: self.sh.uploaded.load(Ordering::Relaxed),
            delete_failed: self.sh.delete_failed.load(Ordering::Relaxed),
        }
    }

    /// The object at `key`, read on the sender's runtime.
    pub(crate) async fn fetch(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        let (store, key, limit) = (
            self.sh.store.clone(),
            key.to_owned(),
            self.sh.settings.timeout,
        );
        self.rt
            .spawn(async move { bounded(limit, store.get(&key)).await })
            .await
            .map_err(|_| io::Error::other("the bucket's reader stopped"))?
    }

    /// [`fetch`](Self::fetch) for a thread that may wait (never one of a runtime's
    /// workers).
    pub(crate) fn fetch_blocking(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        let (store, key, limit) = (
            self.sh.store.clone(),
            key.to_owned(),
            self.sh.settings.timeout,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        drop(self.rt.spawn(async move {
            let _ = tx.send(bounded(limit, store.get(&key)).await);
        }));
        rx.recv()
            .unwrap_or_else(|_| Err(io::Error::other("the bucket's reader stopped")))
    }
}

/// `j` into the sender's queue, never waiting: with no room, the marks are read again
/// instead (each recording and removal is marked in the store already).
fn nudge(tx: &mpsc::Sender<Job>, sh: &Shared, j: Job) {
    if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(j) {
        sh.missed.store(true, Ordering::Relaxed);
    }
}

/// What a piece of the sender's work came to.
enum Done {
    /// Sent, and its entry says where.
    Uploaded(u64),
    /// Sent, but the recording was removed meanwhile: its object to remove.
    UploadedGone(u64, String),
    /// Nothing to send (gone, sent already, no file).
    Nothing(u64),
    /// Not sent now (the bucket, the store): tried again after the back-off.
    Later(u64, String),
    /// Can't be made into a clip: left on disk as it is (said), tried again at the next
    /// start.
    Held(u64, String),
    Deleted(String),
    /// Not removed now: tried again after the back-off.
    DeleteLater(String, String),
    /// The store's marks: recordings to send, objects to remove.
    Marks(Vec<u64>, Vec<String>),
}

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
    let doubled = s
        .retry_first
        .saturating_mul(1u32 << n.saturating_sub(1).min(20));
    doubled.min(s.retry_max)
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

    /// When the next one's wait is over.
    fn next_due(&self) -> Option<tokio::time::Instant> {
        self.of.values().filter_map(|(_, due)| *due).min()
    }
}

/// The sender: recordings and removals in turn, [`ClipSettings::uploads`] at once. After
/// a recording's first try failed everything waits the back-off (the bucket may be out of
/// reach); after that it waits by itself, tried again behind the recordings not tried yet
/// and the removals, so one the bucket refuses holds up none of them. A removal that
/// failed is tried again alone too, [`ClipSettings::delete_tries`] times at most. Ends
/// once its queue's senders are gone (the hub dropped) and what runs is done; what is left
/// is marked in the store for the next start.
async fn run(sh: Arc<Shared>, mut rx: mpsc::Receiver<Job>) {
    use tokio::time::Instant;
    // Recordings not tried yet, and those whose upload failed and is due again.
    let mut uploads: BTreeSet<u64> = BTreeSet::new();
    let mut again: BTreeSet<u64> = BTreeSet::new();
    let mut deletes: BTreeSet<String> = BTreeSet::new();
    let mut sending: BTreeSet<u64> = BTreeSet::new();
    let mut removing: BTreeSet<String> = BTreeSet::new();
    let mut waiting = Waiting::default();
    // Uploads and removals that failed.
    let mut unsent: Retries<u64> = Retries::new();
    let mut tries: Retries<String> = Retries::new();
    let mut work: tokio::task::JoinSet<Done> = tokio::task::JoinSet::new();
    let mut backoff =
        idn_common::backoff::Backoff::new(sh.settings.retry_first, sh.settings.retry_max);
    let mut paused: Option<Instant> = None;
    let mut open = true;
    let most = sh.settings.uploads.max(1);
    let most_tries = sh.settings.delete_tries.max(1);
    loop {
        let now = Instant::now();
        if open && sh.missed.swap(false, Ordering::Relaxed) {
            work.spawn(load_marks(sh.clone()));
        }
        if paused.is_some_and(|p| p <= now) {
            paused = None;
        }
        // Uploads and removals whose wait is over, queued again.
        again.extend(unsent.take_due(now));
        deletes.extend(
            tries
                .take_due(now)
                .into_iter()
                .filter(|k| !removing.contains(k)),
        );
        if open && paused.is_none() {
            while sending.len() + removing.len() < most {
                if let Some(id) = uploads.pop_first() {
                    sending.insert(id);
                    work.spawn(upload(sh.clone(), id));
                } else if let Some(key) = deletes.pop_first() {
                    removing.insert(key.clone());
                    work.spawn(delete(sh.clone(), key));
                } else if let Some(id) = again.pop_first() {
                    sending.insert(id);
                    work.spawn(upload(sh.clone(), id));
                } else {
                    break;
                }
            }
        }
        sh.waiting
            .store(waiting.sizes.len() as u64, Ordering::Relaxed);
        sh.waiting_bytes.store(waiting.bytes, Ordering::Relaxed);
        if !open && work.is_empty() {
            return;
        }
        // The next moment something waits for: the pause's end, a failed one's next try.
        let wake = [unsent.next_due(), tries.next_due(), paused]
            .into_iter()
            .flatten()
            .min();
        tokio::select! {
            j = rx.recv(), if open => match j {
                Some(Job::Upload(id)) => {
                    if !sending.contains(&id) && !unsent.contains(&id) {
                        uploads.insert(id);
                        waiting.add(&sh.dir, id);
                    }
                }
                Some(Job::Delete(key)) => {
                    if !removing.contains(&key) && !tries.contains(&key) {
                        deletes.insert(key);
                    }
                }
                Some(Job::Marks) => {
                    work.spawn(load_marks(sh.clone()));
                }
                None => open = false,
            },
            Some(done) = work.join_next(), if !work.is_empty() => {
                // (A task that panicked: what it held is marked, sent at the next start.)
                let Ok(done) = done else { continue };
                match done {
                    Done::Uploaded(id) => {
                        sending.remove(&id);
                        unsent.remove(&id);
                        waiting.remove(id);
                        sh.uploaded.fetch_add(1, Ordering::Relaxed);
                        backoff.reset();
                        *sh.last_error.lock_ok() = None;
                    }
                    Done::UploadedGone(id, key) => {
                        sending.remove(&id);
                        unsent.remove(&id);
                        waiting.remove(id);
                        sh.uploaded.fetch_add(1, Ordering::Relaxed);
                        backoff.reset();
                        *sh.last_error.lock_ok() = None;
                        if !removing.contains(&key) {
                            deletes.insert(key);
                        }
                    }
                    Done::Nothing(id) => {
                        sending.remove(&id);
                        unsent.remove(&id);
                        waiting.remove(id);
                    }
                    Done::Later(id, e) => {
                        sending.remove(&id);
                        let n = unsent.failed(&id) + 1;
                        let mut wait = retry_wait(&sh.settings, n);
                        // (Its first failure: the bucket may be out of reach for all.)
                        if n == 1 {
                            let pause = backoff.next();
                            wait = wait.max(pause);
                            paused = Some(Instant::now() + pause);
                        }
                        unsent.wait(id, n, Instant::now() + wait);
                        sh.log(&format!(
                            "the bucket: recording {id}: {e} (tried again in {} s)",
                            wait.as_secs_f32().ceil()
                        ));
                        *sh.last_error.lock_ok() = Some(e);
                    }
                    Done::Held(id, e) => {
                        sending.remove(&id);
                        unsent.remove(&id);
                        waiting.remove(id);
                        sh.log(&format!("recording {id} kept on this machine: {e}"));
                    }
                    Done::Deleted(key) => {
                        removing.remove(&key);
                        tries.remove(&key);
                        *sh.last_error.lock_ok() = None;
                    }
                    Done::DeleteLater(key, e) => {
                        removing.remove(&key);
                        let n = tries.failed(&key) + 1;
                        *sh.last_error.lock_ok() = Some(e.clone());
                        if n >= most_tries {
                            // Left in the bucket for good (a lock or versioning may keep
                            // it): counted, said once, its mark taken off.
                            tries.remove(&key);
                            sh.delete_failed.fetch_add(1, Ordering::Relaxed);
                            sh.log(&format!(
                                "{key} left in the bucket: removing it failed {n} times ({e})"
                            ));
                            let sh = sh.clone();
                            drop(tokio::task::spawn_blocking(move || {
                                if let Some(hub) = sh.hub()
                                    && let Err(e) = hub.store.clip_delete_done(&key)
                                {
                                    sh.log(&format!("{key}: its mark not taken off: {e}"));
                                }
                            }));
                        } else {
                            let due = Instant::now() + retry_wait(&sh.settings, n);
                            tries.wait(key, n, due);
                        }
                    }
                    Done::Marks(ids, keys) => {
                        for id in ids {
                            if !sending.contains(&id) && !unsent.contains(&id) {
                                uploads.insert(id);
                                waiting.add(&sh.dir, id);
                            }
                        }
                        deletes.extend(
                            keys.into_iter()
                                .filter(|k| !removing.contains(k) && !tries.contains(k)),
                        );
                    }
                }
            }
            _ = tokio::time::sleep_until(wake.unwrap_or_else(Instant::now)),
                if wake.is_some() => {}
        }
    }
}

/// The store's marks, read off the runtime.
async fn load_marks(sh: Arc<Shared>) -> Done {
    tokio::task::spawn_blocking(move || {
        let Some(hub) = sh.hub() else {
            return Done::Marks(Vec::new(), Vec::new());
        };
        let ids = hub.store.clip_uploads().unwrap_or_else(|e| {
            sh.log(&format!("reading those to send: {e}"));
            Vec::new()
        });
        let keys = hub.store.clip_deletes().unwrap_or_else(|e| {
            sh.log(&format!("reading those to remove: {e}"));
            Vec::new()
        });
        Done::Marks(ids, keys)
    })
    .await
    .unwrap_or(Done::Marks(Vec::new(), Vec::new()))
}

/// A recording made ready to send, or what became of it.
enum Prepared {
    /// Its key and its Ogg Opus file.
    Send(String, Vec<u8>),
    Done(Done),
}

/// Recording `id` made into its clip and key (on a thread that may wait: the store, the
/// file).
fn prepare(sh: &Shared, id: u64) -> Prepared {
    // (The hub gone: Voice is stopping; its mark stays for the next start.)
    let Some(hub) = sh.hub() else {
        return Prepared::Done(Done::Nothing(id));
    };
    let t = match hub.store.transmission(id) {
        Ok(Some(t)) => t,
        // Removed meanwhile, with its file.
        Ok(None) => {
            let _ = hub.store.clip_upload_done(id);
            return Prepared::Done(Done::Nothing(id));
        }
        Err(e) => return Prepared::Done(Done::Later(id, format!("the store: {e}"))),
    };
    if t.object.is_some() {
        // Sent before; its file left by a stop between the two.
        crate::record::remove(&sh.dir, id);
        let _ = hub.store.clip_upload_done(id);
        return Prepared::Done(Done::Nothing(id));
    }
    let frames = match crate::record::read(&sh.dir, id) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            sh.log(&format!("recording {id}: no file to send"));
            let _ = hub.store.clip_upload_done(id);
            return Prepared::Done(Done::Nothing(id));
        }
        Err(e) => return Prepared::Done(Done::Held(id, format!("its file: {e}"))),
    };
    // Stereo when its first packet is (an IEM channel's), else mono: as `/sound` makes it.
    let stereo = frames
        .first()
        .is_some_and(|(_, p)| crate::ogg::packet_stereo(p));
    let (body, n) = crate::ogg::encode(
        id as u32,
        if stereo { 2 } else { 1 },
        frames.iter().map(|(_, p)| p.as_slice()),
    );
    if n == 0 {
        return Prepared::Done(Done::Held(id, "no Opus packet in it".into()));
    }
    let channel = t.channel.map(|c| {
        hub.store
            .channels()
            .ok()
            .and_then(|l| l.into_iter().find(|x| x.id == c))
            .map_or_else(|| format!("channel-{c}"), |x| x.name)
    });
    let key = object_key(
        &sh.settings.prefix,
        &sh.settings.site,
        &t,
        channel.as_deref(),
    );
    Prepared::Send(key, body)
}

/// Sends recording `id`: its entry marked with its object once the bucket confirmed it,
/// and only then its file removed.
async fn upload(sh: Arc<Shared>, id: u64) -> Done {
    let made = {
        let sh = sh.clone();
        tokio::task::spawn_blocking(move || prepare(&sh, id)).await
    };
    let (key, body) = match made {
        Ok(Prepared::Send(key, body)) => (key, body),
        Ok(Prepared::Done(d)) => return d,
        Err(e) => return Done::Held(id, format!("making its clip: {e}")),
    };
    let bytes = body.len() as u64;
    if let Err(e) = bounded(sh.settings.timeout, sh.store.put(&key, body, CONTENT_TYPE)).await {
        return Done::Later(id, e.to_string());
    }
    let confirmed = {
        let sh = sh.clone();
        tokio::task::spawn_blocking(move || {
            let Some(hub) = sh.hub() else {
                // (Marked still: sent again, to the same key, at the next start.)
                return Done::Nothing(id);
            };
            match hub.store.set_object(id, &key, bytes) {
                Ok(true) => {
                    crate::record::remove(&sh.dir, id);
                    Done::Uploaded(id)
                }
                Ok(false) => Done::UploadedGone(id, key),
                Err(e) => Done::Later(id, format!("the store: {e}")),
            }
        })
        .await
    };
    confirmed.unwrap_or_else(|e| Done::Later(id, e.to_string()))
}

/// Removes the object at `key`; its mark taken off once the bucket confirmed it.
async fn delete(sh: Arc<Shared>, key: String) -> Done {
    if let Err(e) = bounded(sh.settings.timeout, sh.store.delete(&key)).await {
        return Done::DeleteLater(key, e.to_string());
    }
    let done = {
        let (sh, key) = (sh.clone(), key.clone());
        tokio::task::spawn_blocking(move || {
            if let Some(hub) = sh.hub()
                && let Err(e) = hub.store.clip_delete_done(&key)
            {
                // (Its mark left: removed again later, which does no harm.)
                sh.log(&format!("{key} removed, its mark not: {e}"));
            }
        })
        .await
    };
    let _ = done;
    Done::Deleted(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::{Host, LoginRefused, User};
    use std::time::Instant;

    struct NoHost;

    impl Host for NoHost {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            Vec::new()
        }
        fn audit(&self, _: &str, _: &str, _: serde_json::Value) {}
    }

    /// 2026-12-20 14:03:09 UTC.
    const START: i64 = 1_797_775_389_000;

    /// Three 20 ms CELT packets, mono.
    const PACKETS: [&[u8]; 3] = [&[0xF8, 1, 1], &[0xF8, 2, 2], &[0xF8, 3, 3]];

    fn quick() -> ClipSettings {
        ClipSettings {
            prefix: "voice".into(),
            site: "0123456789ABCDEF".into(),
            retry_first: Duration::from_millis(20),
            retry_max: Duration::from_millis(100),
            timeout: Duration::from_secs(5),
            ..ClipSettings::default()
        }
    }

    fn transmission(id: u64, channel: Option<u32>, from: &str) -> Transmission {
        Transmission {
            id,
            channel,
            to: Vec::new(),
            from: from.into(),
            start_ms: START,
            end_ms: START + 1000,
            frames: 0,
            handset: None,
            from_id: None,
            object: None,
            object_bytes: None,
            ..Default::default()
        }
    }

    /// A store in `d`, opened again as soon as the last one has let it go.
    fn store_in(d: &std::path::Path) -> Store {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            match Store::open(d, None) {
                Ok(s) => return s,
                Err(e) if Instant::now() < until => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("the store: {e}"),
            }
        }
    }

    fn hub_on(d: &std::path::Path, mem: &Arc<MemoryClips>) -> Arc<Hub> {
        Hub::with_recordings(
            store_in(d),
            d.to_path_buf(),
            Arc::new(NoHost),
            None,
            Recordings::Bucket(ClipsConfig {
                store: mem.clone(),
                settings: quick(),
            }),
        )
        .unwrap()
    }

    /// A talk recorded as the hub's end of a talk does it: its file written, its entry
    /// handed to the store to write once the file is.
    fn record(hub: &Hub, channel: Option<u32>, from: &str) -> u64 {
        let id = hub.store.next_transmission().unwrap();
        let w = crate::record::Writer::start(&hub.dir).unwrap();
        let t = transmission(id, channel, from);
        let mut r = w.begin(std::slice::from_ref(&t)).unwrap();
        for p in PACKETS {
            r.frame(&Arc::from(p));
        }
        let file = r.finish().pop().unwrap();
        hub.store.put_transmission_when_recorded(move || {
            let frames = file.wait().frames;
            (frames > 0).then_some(Transmission { frames, ..t })
        });
        hub.store.flush().unwrap();
        id
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < until, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn key_parts_are_made_safe() {
        assert_eq!(safe_part("Gate 2/North"), "gate-2-north");
        assert_eq!(safe_part("Équipe_A.b-c"), "-quipe_a.b-c");
        assert_eq!(safe_part(".."), "--");
        assert_eq!(safe_part(""), "-");
        assert_eq!(safe_part(&"x".repeat(100)).len(), 64);
        let t = transmission(42, Some(3), "Ann Smith");
        assert_eq!(
            object_key("Voice//Recs/", "0123456789ABCDEF", &t, Some("Gate 2")),
            "voice/recs/0123456789abcdef/2026-12-20/gate-2/140309-ann-smith-42.opus"
        );
        assert_eq!(
            object_key("", "site", &t, None),
            "site/2026-12-20/direct/140309-ann-smith-42.opus"
        );
        // The talker's stable id, never the name shown, where there is one.
        let t = Transmission {
            from_id: Some("person:AB12".into()),
            ..transmission(43, Some(3), "Ann Smith")
        };
        assert_eq!(
            object_key("", "site", &t, Some("Gate 2")),
            "site/2026-12-20/gate-2/140309-person-ab12-43.opus"
        );
        // A long name is cut so the last part stays 64 characters at most.
        let long = transmission(7, None, &"z".repeat(200));
        let key = object_key("", "s", &long, None);
        let last = key.rsplit('/').next().unwrap();
        assert_eq!(last.len(), 64);
        assert!(last.starts_with("140309-zzz") && last.ends_with("-7.opus"));
    }

    /// A talk's recording is sent once its entry is written: the object is the Ogg Opus
    /// file `/sound` serves, the entry says where, and the file on disk is gone. Read back
    /// from the bucket, it is the same packets.
    #[test]
    fn a_recording_goes_to_the_bucket_and_its_file_goes() {
        let d = idn_common::testing::TempDir::new("voice-clips-up");
        let mem = MemoryClips::new();
        let hub = hub_on(&d, &mem);
        let crew = hub
            .store
            .put_channel(crate::model::Channel {
                id: 0,
                name: "Crew One".into(),
                description: String::new(),
                kind: crate::model::Kind::Walkie {
                    half_duplex: false,
                    limit_s: 60,
                },
                access: crate::model::Access::Open,
                record: true,
                talk_source: None,
                as_source: false,
                store_forward_s: None,
                jitter_start_ms: None,
                jitter_max_ms: None,
                latency: None,
                talkback: false,
                dispatch_line: false,
            })
            .unwrap();
        let id = record(&hub, Some(crew.id), "ann");
        wait_until("uploaded", || hub.recordings_status().uploaded == 1);
        let keys = mem.keys();
        assert_eq!(
            keys,
            [format!(
                "voice/0123456789abcdef/2026-12-20/crew-one/140309-ann-{id}.opus"
            )]
        );
        let (body, ctype) = mem.object(&keys[0]).unwrap();
        assert_eq!(ctype, CONTENT_TYPE);
        let (expected, _) = crate::ogg::encode(id as u32, 1, PACKETS);
        assert_eq!(body, expected);
        let t = hub.store.transmission(id).unwrap().unwrap();
        assert_eq!(t.object.as_deref(), Some(keys[0].as_str()));
        assert_eq!(t.object_bytes, Some(body.len() as u64));
        assert!(!crate::record::path(&d, id).exists(), "the file is gone");
        assert!(hub.store.clip_uploads().unwrap().is_empty());
        let s = hub.recordings_status();
        assert_eq!((s.store, s.waiting, s.last_error), ("s3", 0, None));
        // An entry read just before it was sent names no object, and its file is gone: the
        // sound is found all the same (played, replayed, exported).
        let before = Transmission {
            object: None,
            object_bytes: None,
            ..t.clone()
        };
        match hub.sound_of(&before).unwrap() {
            crate::hub::Sound::Bucket(key) => assert_eq!(key, keys[0]),
            crate::hub::Sound::Disk(_) => panic!("its file is gone"),
        }
        let nowhere = transmission(id + 1000, None, "ann");
        let e = hub.sound_of(&nowhere).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        // Read back from the bucket: the packets, timed 20 ms apart.
        let frames = hub.bucket_frames(&keys[0]).unwrap();
        let packets: Vec<&[u8]> = frames.iter().map(|f| f.1.as_slice()).collect();
        assert_eq!(packets, PACKETS);
        assert_eq!(frames.iter().map(|f| f.0).collect::<Vec<_>>(), [0, 20, 40]);
    }

    /// While the bucket can't be reached, a recording waits on disk (counted, the error
    /// shown); once it can, the recording is sent.
    #[test]
    fn a_recording_waits_while_the_bucket_is_down() {
        let d = idn_common::testing::TempDir::new("voice-clips-down");
        let mem = MemoryClips::new();
        mem.set_down(true);
        let hub = hub_on(&d, &mem);
        let id = record(&hub, None, "bob");
        wait_until("the failure shown", || {
            let s = hub.recordings_status();
            s.last_error.is_some() && s.waiting == 1
        });
        assert!(crate::record::path(&d, id).exists(), "kept on disk");
        let file = std::fs::metadata(crate::record::path(&d, id))
            .unwrap()
            .len();
        assert_eq!(hub.recordings_status().waiting_bytes, file);
        assert!(mem.keys().is_empty());
        assert_eq!(hub.store.clip_uploads().unwrap(), [id]);
        mem.set_down(false);
        wait_until("sent once the bucket is back", || {
            hub.recordings_status().uploaded == 1
        });
        let s = hub.recordings_status();
        assert_eq!((s.waiting, s.waiting_bytes, s.last_error), (0, 0, None));
        assert_eq!(mem.keys().len(), 1);
        assert!(mem.keys()[0].contains("/direct/"));
        assert!(!crate::record::path(&d, id).exists());
    }

    /// A bucket that refuses the recordings of one talker, at every try.
    struct Refuses {
        bucket: Arc<MemoryClips>,
        talker: &'static str,
        refused: AtomicU64,
    }

    impl ClipStore for Refuses {
        fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
            if key.contains(self.talker) {
                self.refused.fetch_add(1, Ordering::SeqCst);
                return Box::pin(async { Err(io::Error::other("refused")) });
            }
            self.bucket.put(key, body, content_type)
        }
        fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
            self.bucket.get(key)
        }
        fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
            self.bucket.delete(key)
        }
    }

    /// Recordings the bucket always refuses, as many as there are uploads at once, hold up
    /// no newer one; they stay on disk, counted as waiting, and are tried again.
    #[test]
    fn refused_recordings_hold_up_no_others() {
        let d = idn_common::testing::TempDir::new("voice-clips-refused");
        let store = Arc::new(Refuses {
            bucket: MemoryClips::new(),
            talker: "mallory",
            refused: AtomicU64::new(0),
        });
        let hub = Hub::with_recordings(
            store_in(&d),
            d.to_path_buf(),
            Arc::new(NoHost),
            None,
            Recordings::Bucket(ClipsConfig {
                store: store.clone(),
                settings: quick(),
            }),
        )
        .unwrap();
        assert_eq!(quick().uploads, 2);
        let refused = [record(&hub, None, "mallory"), record(&hub, None, "mallory")];
        wait_until("both refused, more than once", || {
            store.refused.load(Ordering::SeqCst) >= 4
        });
        for n in 1..=3 {
            record(&hub, None, "ann");
            wait_until("a newer one sent", || hub.recordings_status().uploaded == n);
        }
        let before = store.refused.load(Ordering::SeqCst);
        wait_until("the refused ones tried again", || {
            store.refused.load(Ordering::SeqCst) > before
        });
        assert_eq!(hub.recordings_status().waiting, 2);
        assert_eq!(hub.store.clip_uploads().unwrap(), refused);
        for id in refused {
            assert!(crate::record::path(&d, id).exists(), "kept on disk");
        }
    }

    /// A recording not sent before a stop is sent after the next start.
    #[test]
    fn a_restart_sends_what_was_left() {
        let d = idn_common::testing::TempDir::new("voice-clips-restart");
        let mem = MemoryClips::new();
        mem.set_down(true);
        let id = {
            let hub = hub_on(&d, &mem);
            let id = record(&hub, None, "ann");
            wait_until("tried", || hub.recordings_status().last_error.is_some());
            id
        };
        assert!(crate::record::path(&d, id).exists());
        mem.set_down(false);
        let hub = hub_on(&d, &mem);
        wait_until("sent after the restart", || {
            hub.recordings_status().uploaded == 1
        });
        assert_eq!(mem.keys().len(), 1);
        assert!(!crate::record::path(&d, id).exists());
        let t = hub.store.transmission(id).unwrap().unwrap();
        assert_eq!(t.object.as_deref(), Some(mem.keys()[0].as_str()));
    }

    /// A hub on `d` whose removals are tried `tries` times.
    fn hub_tries(d: &std::path::Path, mem: &Arc<MemoryClips>, tries: u32) -> Arc<Hub> {
        Hub::with_recordings(
            store_in(d),
            d.to_path_buf(),
            Arc::new(NoHost),
            None,
            Recordings::Bucket(ClipsConfig {
                store: mem.clone(),
                settings: ClipSettings {
                    delete_tries: tries,
                    ..quick()
                },
            }),
        )
        .unwrap()
    }

    /// Removing a recording, or the retention forgetting it, removes its object; a removal
    /// that failed is tried again (here, enough times for the bucket to come back).
    #[test]
    fn removal_and_retention_remove_the_object() {
        let d = idn_common::testing::TempDir::new("voice-clips-remove");
        let mem = MemoryClips::new();
        let hub = hub_tries(&d, &mem, 1000);
        let a = record(&hub, None, "ann");
        let b = record(&hub, None, "bob");
        wait_until("both sent", || hub.recordings_status().uploaded == 2);
        assert_eq!(mem.keys().len(), 2);
        // Removed while the bucket can't be reached: the entry goes at once, the object
        // once the bucket is back.
        mem.set_down(true);
        let gone = hub.store.remove_transmission(a).unwrap().unwrap();
        let key = gone.object.unwrap();
        assert_eq!(
            hub.store.clip_deletes().unwrap(),
            std::slice::from_ref(&key)
        );
        hub.clips().unwrap().delete(key.clone());
        assert!(hub.store.transmission(a).unwrap().is_none());
        wait_until("the failure shown", || {
            hub.recordings_status().last_error.is_some()
        });
        assert!(mem.object(&key).is_some());
        mem.set_down(false);
        wait_until("removed once the bucket is back", || {
            mem.object(&key).is_none()
        });
        wait_until("its mark taken off", || {
            hub.store.clip_deletes().unwrap().is_empty()
        });
        assert_eq!(hub.recordings_status().delete_failed, 0);
        // The bucket works again, and the status says so.
        wait_until("the failure over", || {
            hub.recordings_status().last_error.is_none()
        });
        // The retention: the entry and the object.
        crate::prune_before(&hub, i64::MAX);
        assert!(hub.store.transmission(b).unwrap().is_none());
        wait_until("the retention's removal", || mem.keys().is_empty());
    }

    /// A removal the bucket keeps refusing (an object lock) is tried its few times, then
    /// the object is left there for good: counted, its mark taken off, the entry gone at
    /// once all the same, and uploads go on meanwhile.
    #[test]
    fn a_refused_removal_is_given_up_after_its_tries() {
        let d = idn_common::testing::TempDir::new("voice-clips-locked");
        let mem = MemoryClips::new();
        let hub = hub_tries(&d, &mem, 3);
        let a = record(&hub, None, "ann");
        wait_until("sent", || hub.recordings_status().uploaded == 1);
        mem.set_locked(true);
        let key = hub
            .store
            .remove_transmission(a)
            .unwrap()
            .unwrap()
            .object
            .unwrap();
        hub.clips().unwrap().delete(key.clone());
        assert!(
            hub.store.transmission(a).unwrap().is_none(),
            "the entry at once"
        );
        // An upload meanwhile isn't held up by it.
        record(&hub, None, "bob");
        wait_until("given up", || hub.recordings_status().delete_failed == 1);
        wait_until("its mark taken off", || {
            hub.store.clip_deletes().unwrap().is_empty()
        });
        wait_until("the other sent", || hub.recordings_status().uploaded == 2);
        assert!(mem.object(&key).is_some(), "left in the bucket");
        // Not tried again after that.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(hub.recordings_status().delete_failed, 1);
    }

    /// With the recordings kept on this machine, nothing is sent and the status says so.
    #[test]
    fn the_status_names_the_store() {
        let d = idn_common::testing::TempDir::new("voice-clips-none");
        let hub = Hub::new(store_in(&d), d.to_path_buf(), Arc::new(NoHost), None).unwrap();
        assert_eq!(
            hub.recordings_status(),
            ClipStatus {
                store: "database",
                waiting: 0,
                waiting_bytes: 0,
                last_error: None,
                uploaded: 0,
                delete_failed: 0,
            }
        );
        assert!(hub.clips().is_none());
    }
}
