//! Recordings kept in an S3-compatible bucket (§V.7). A talk records to its file in
//! `rec/` as always; once its entry is written, the file is made into an Ogg Opus file
//! (what `/sound` serves) and sent to the bucket, and the file on disk is removed only
//! once the bucket has confirmed it. While the bucket can't be reached, recordings wait on
//! disk and are tried again after a back-off, also after a restart (each is marked in the
//! store, in the write that indexes it, until its upload is confirmed). One the bucket
//! refuses waits by itself and holds up none of the others. Removing a
//! recording (the API, the retention) removes its object too: a bucket with versioning or
//! an object lock may refuse that, so a removal refused is tried a few times
//! ([`ClipSettings::delete_tries`]) and then left in the bucket for good (counted and
//! logged), never holding up the entry's removal. While the bucket can't be reached a
//! removal is owed: marked in the store, tried until it is done.
//!
//! Each entry notes where its object was put ([`ClipPlace`]), and it is read and removed
//! there, whatever the setting says now ([`ClipPlaces`]). An entry of a version that didn't
//! note it is looked for in the store in use at each start, and its place noted once found.
//!
//! The bucket is the host program's to give ([`ClipStore`]): Voice holds no S3 client of
//! its own. All of this runs on a thread of its own with a small runtime of its own, fed
//! by a bounded queue: neither the hub's lock nor anyone's sound ever waits for the
//! bucket, or for a file being made into a clip.

use crate::hub::Hub;
use crate::store::{ClipAt, ClipPlace, Transmission};
use idn_common::code::{Code, Refusal, code_of};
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

mod memory;
mod reads;
mod removals;
mod sender;
mod uploads;
pub use memory::MemoryClips;
use reads::read;
use sender::run;

/// What a [`ClipStore`] call gives: a boxed future that may borrow the store alone (a key
/// or body it needs later is copied into it).
pub type ClipFuture<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

/// What a [`ClipStore`] says is at a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipSize {
    /// The store can't say.
    Unknown,
    /// No object.
    Missing,
    /// An object of so many bytes.
    Bytes(u64),
}

/// A bucket recordings are kept in (an S3-compatible service), as the host program gives
/// it. Each call is one request; Voice tries again itself (after a back-off) and bounds
/// each call's time ([`ClipSettings::timeout`]). Its errors are shown in the health and
/// the log: they must never carry a credential. One of kind `PermissionDenied`,
/// `InvalidInput` or `InvalidData` is the bucket's refusal; any other, the bucket out of
/// reach for now (as a sign-in it refuses is best told: what is owed is then tried until the
/// right one is set).
pub trait ClipStore: Send + Sync + 'static {
    /// Puts `body` at `key`, replacing what is there, as `content_type`.
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()>;
    /// The object at `key`; `None` when there is none.
    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>>;
    /// Whether there is an object at `key` (asked, not fetched).
    fn has(&self, key: &str) -> ClipFuture<'_, bool>;
    /// What is at `key` (asked, not fetched). Asked after each [`put`](Self::put), before the
    /// recording's own file, by then its only other copy, is removed. A store that doesn't
    /// have this is believed.
    fn size(&self, key: &str) -> ClipFuture<'_, ClipSize> {
        let _ = key;
        Box::pin(async { Ok(ClipSize::Unknown) })
    }
    /// Up to `len` bytes of the object at `key` from `start`, read back from the store (empty
    /// when there is none); `None`: not without reading all of it. Asked for the object's
    /// last bytes after [`size`](Self::size), before the recording's own file is removed. A
    /// store that doesn't have this is believed.
    fn piece(&self, key: &str, start: u64, len: u64) -> ClipFuture<'_, Option<Vec<u8>>> {
        let _ = (key, start, len);
        Box::pin(async { Ok(None) })
    }
    /// Removes the object at `key`; one already gone is no error.
    fn delete(&self, key: &str) -> ClipFuture<'_, ()>;
}

/// Opens the store of one place.
type OpenPlace = dyn Fn(&ClipPlace) -> Arc<dyn ClipStore> + Send + Sync;

/// How the host opens the place an earlier recording was put in ([`ClipPlace`]). One not in
/// its list any more fails each call with [`no_location`]'s error.
#[derive(Clone)]
pub struct ClipPlaces(Arc<OpenPlace>);

impl ClipPlaces {
    pub fn new(open: impl Fn(&ClipPlace) -> Arc<dyn ClipStore> + Send + Sync + 'static) -> Self {
        ClipPlaces(Arc::new(open))
    }

    /// The bucket `place` is. (Nothing is asked of it yet.)
    pub fn open(&self, place: &ClipPlace) -> Arc<dyn ClipStore> {
        (self.0)(place)
    }
}

impl std::fmt::Debug for ClipPlaces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClipPlaces")
    }
}

/// The error of a [`ClipStore`] whose storage location isn't in the host's list (now): out
/// of reach, with the code `not_found`.
pub fn no_location(why: impl std::fmt::Display) -> io::Error {
    Code::NotFound.io_as(io::ErrorKind::NotConnected, why)
}

/// Whether `e` says that a recording's sound isn't to be had (gone, its place not listed or
/// never noted), rather than that reading it failed.
pub(crate) fn not_found(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<Refusal>()) && code_of(e) == Code::NotFound
}

/// Why the object `at` can't be read: nothing opens its place, or that was never noted.
pub(crate) fn not_open(at: &ClipAt) -> io::Error {
    match &at.place {
        Some(p) => no_location(format!("its sound is in {p}, which can't be opened here")),
        None => Code::NotFound.io(
            "where its sound was put was never noted (an older version made it), and it isn't \
             in the store in use: set the recordings' store to the location and folder it was \
             made in once, and its place is noted then",
        ),
    }
}

/// Whether `e` is the bucket's refusal ([`ClipStore`]), not the bucket out of reach.
fn refused(e: &io::Error) -> bool {
    use io::ErrorKind as K;
    matches!(
        e.kind(),
        K::PermissionDenied | K::InvalidInput | K::InvalidData
    )
}

/// What each object is sent as.
pub const CONTENT_TYPE: &str = "audio/ogg; codecs=opus";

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
    /// Tries of one object's removal the bucket refuses (3, at least 1), each after the
    /// back-off; after the last the object is left in the bucket for good (counted in
    /// [`ClipStatus::delete_failed`], logged). A bucket out of reach counts as none: the
    /// removal is owed until it is done.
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
    /// The place `store` is, noted with each recording put there; `None`: not noted (a host
    /// with one bucket).
    pub place: Option<ClipPlace>,
    pub settings: ClipSettings,
}

impl std::fmt::Debug for ClipsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipsConfig")
            .field("place", &self.place)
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
    /// Objects a removal couldn't take out of the bucket (refused at every try), left
    /// there, since the start.
    pub delete_failed: u64,
    /// Objects of removed recordings still to be taken out of where they were put: tried
    /// again until that place can be reached.
    pub delete_waiting: u64,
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
    Delete(ClipAt),
    /// Read the store's marks again (at the start, after a nudge the queue had no room for).
    Marks,
}

/// What the sender and its tasks share.
struct Shared {
    /// The bucket recordings are sent to; none: they are kept on this machine.
    store: Option<Arc<dyn ClipStore>>,
    /// The place that is.
    place: Option<ClipPlace>,
    /// How any other place is opened, and those opened so far.
    places: Option<ClipPlaces>,
    opened: Mutex<BTreeMap<ClipPlace, Arc<dyn ClipStore>>>,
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
    delete_waiting: AtomicU64,
    last_error: Mutex<Option<String>>,
    /// A nudge the queue had no room for: the marks are read again.
    missed: AtomicBool,
    /// The recordings whose object was read back short (said; [`SHORT_SAID`] at most).
    short: Mutex<BTreeSet<u64>>,
}

impl Shared {
    fn new(
        store: Option<Arc<dyn ClipStore>>,
        place: Option<ClipPlace>,
        places: Option<ClipPlaces>,
        settings: ClipSettings,
        dir: PathBuf,
        log_name: Option<String>,
    ) -> Shared {
        Shared {
            store,
            place,
            places,
            opened: Mutex::default(),
            settings,
            dir,
            log_name,
            hub: OnceLock::new(),
            waiting: AtomicU64::new(0),
            waiting_bytes: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            delete_failed: AtomicU64::new(0),
            delete_waiting: AtomicU64::new(0),
            last_error: Mutex::new(None),
            missed: AtomicBool::new(false),
            short: Mutex::default(),
        }
    }

    fn hub(&self) -> Option<Arc<Hub>> {
        self.hub.get()?.upgrade()
    }

    /// The store the object `at` was put in: its place's, else (none noted) the one in use.
    fn store_of(&self, at: &ClipAt) -> io::Result<Arc<dyn ClipStore>> {
        let of_place = match &at.place {
            Some(p) if self.place.as_ref() != Some(p) => self.places.as_ref().map(|places| {
                let mut opened = self.opened.lock_ok();
                opened
                    .entry(p.clone())
                    .or_insert_with(|| places.open(p))
                    .clone()
            }),
            _ => self.store.clone(),
        };
        of_place.ok_or_else(|| not_open(at))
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
    /// The sender of recordings in `dir`'s `rec/` to the bucket `into` (and the place it is;
    /// none: nothing is sent), reading and removing those put elsewhere through `places`;
    /// it does nothing until [`attach`](Self::attach)ed to its hub.
    pub(crate) fn start(
        into: Option<(Arc<dyn ClipStore>, Option<ClipPlace>)>,
        settings: ClipSettings,
        places: Option<ClipPlaces>,
        dir: PathBuf,
        log_name: Option<String>,
    ) -> io::Result<Clips> {
        let rt = idn_common::runtime::Builder::current_thread()
            .name("idn-voice-clips")
            .build()?;
        let handle = rt.handle().clone();
        let (tx, rx) = mpsc::channel(settings.queue.max(1));
        let (store, place) = into.map_or((None, None), |(s, p)| (Some(s), p));
        let sh = Arc::new(Shared::new(store, place, places, settings, dir, log_name));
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

    /// The object `at` to be removed (its mark is in the store already).
    pub(crate) fn delete(&self, at: ClipAt) {
        self.send(Job::Delete(at));
    }

    pub(crate) fn status(&self) -> ClipStatus {
        ClipStatus {
            store: self.sh.settings.name,
            waiting: self.sh.waiting.load(Ordering::Relaxed),
            waiting_bytes: self.sh.waiting_bytes.load(Ordering::Relaxed),
            last_error: self.sh.last_error.lock_ok().clone(),
            uploaded: self.sh.uploaded.load(Ordering::Relaxed),
            delete_failed: self.sh.delete_failed.load(Ordering::Relaxed),
            delete_waiting: self.sh.delete_waiting.load(Ordering::Relaxed),
        }
    }

    /// Recording `id`'s object `at`, read where it was put, on the sender's runtime. The
    /// error: [`not_found`], or why it can't be read now.
    pub(crate) async fn fetch(&self, id: u64, at: &ClipAt) -> io::Result<Vec<u8>> {
        self.rt
            .spawn(read(self.sh.clone(), id, at.clone()))
            .await
            .map_err(|_| io::Error::other("the bucket's reader stopped"))?
    }

    /// [`fetch`](Self::fetch) for a thread that may wait (never one of a runtime's
    /// workers).
    pub(crate) fn fetch_blocking(&self, id: u64, at: &ClipAt) -> io::Result<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let work = read(self.sh.clone(), id, at.clone());
        drop(self.rt.spawn(async move {
            let _ = tx.send(work.await);
        }));
        rx.recv()
            .unwrap_or_else(|_| Err(io::Error::other("the bucket's reader stopped")))
    }
}

/// Recordings with a short object noted as said, at most: past it, others are not said.
const SHORT_SAID: usize = 1000;

/// `f` with the hub, on a thread that may wait; `None`: Voice is stopping.
async fn with_hub<T: Send + 'static>(
    sh: &Arc<Shared>,
    f: impl FnOnce(&Hub) -> T + Send + 'static,
) -> Option<T> {
    let sh = sh.clone();
    tokio::task::spawn_blocking(move || sh.hub().map(|h| f(&h)))
        .await
        .ok()
        .flatten()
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
    UploadedGone(u64, ClipAt),
    /// Nothing to send (gone, sent already, no file).
    Nothing(u64),
    /// Not sent now (the bucket, the store): tried again after the back-off.
    Later(u64, String),
    /// Its file can't be read now, or isn't there while the recordings' folder shows no
    /// other either (a disk that is away): tried again after a wait of its own.
    Unread(u64, String),
    /// Can't be made into a clip: left on disk as it is (said), tried again at the next
    /// start.
    Held(u64, String),
    Deleted(ClipAt),
    /// Not removed now: tried again after the back-off.
    DeleteLater(ClipAt, io::Error),
    /// To remove, but where it was put was never noted, and it isn't in the store in use, or
    /// that refuses to say (why): its mark stays, for a start with the store it was made in.
    DeleteElsewhere(ClipAt, String),
    /// The store's marks: recordings to send, objects to remove; and why some couldn't be
    /// read (read again after the back-off).
    Marks(Vec<u64>, Vec<ClipAt>, Option<String>),
}

#[cfg(test)]
mod tests;
