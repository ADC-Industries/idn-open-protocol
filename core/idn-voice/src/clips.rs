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
use crate::store::{ClipAt, ClipPlace, PutTo, Transmission};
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

    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            Ok(self.objects.lock_ok().contains_key(&key))
        })
    }

    fn size(&self, key: &str) -> ClipFuture<'_, ClipSize> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            let objects = self.objects.lock_ok();
            Ok(objects
                .get(&key)
                .map_or(ClipSize::Missing, |o| ClipSize::Bytes(o.0.len() as u64)))
        })
    }

    fn piece(&self, key: &str, start: u64, len: u64) -> ClipFuture<'_, Option<Vec<u8>>> {
        let key = key.to_owned();
        Box::pin(async move {
            self.reached()?;
            let objects = self.objects.lock_ok();
            let all = objects.get(&key).map_or(&[][..], |o| o.0.as_slice());
            let from = all.len().min(start as usize);
            let to = all.len().min(from.saturating_add(len as usize));
            Ok(Some(all[from..to].to_vec()))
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

/// An error when `file`, recording `id`'s object `at` as `from` gave it, is empty or shorter
/// than its entry says; said in the log once a recording. (A store that kept its size and
/// none of its content was answered as a sound of no bytes.)
async fn whole(sh: &Arc<Shared>, id: u64, at: &ClipAt, from: &str, file: &[u8]) -> io::Result<()> {
    let key = at.key.clone();
    // (The entry not read now: only an empty one is told.)
    let bytes = with_hub(sh, move |h| h.store.transmission(id))
        .await
        .and_then(Result::ok)
        .flatten()
        .filter(|t| t.object.as_ref() == Some(&key))
        .and_then(|t| t.object_bytes);
    if !file.is_empty() && bytes.is_none_or(|n| file.len() as u64 >= n) {
        sh.short.lock_ok().remove(&id);
        return Ok(());
    }
    let why = match bytes {
        Some(n) => format!("{from} gave {} of its sound's {n} bytes", file.len()),
        None => format!("{from} gave none of its sound"),
    };
    let first = {
        let mut said = sh.short.lock_ok();
        said.len() < SHORT_SAID && said.insert(id)
    };
    if first {
        sh.log(&format!("recording {id}: {why}"));
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, why))
}

/// Recording `id`'s object `at`, read where it was put ([`Clips::fetch`]), an error when that
/// isn't all of it ([`whole`]); found in the store in use with no place noted, that place is
/// noted.
async fn read(sh: Arc<Shared>, id: u64, at: ClipAt) -> io::Result<Vec<u8>> {
    let store = sh.store_of(&at)?;
    let from = at.place.as_ref().or(sh.place.as_ref());
    let from = from.map_or_else(|| "the site's bucket".to_owned(), ToString::to_string);
    let got = bounded(sh.settings.timeout, store.get(&at.key)).await;
    match got {
        Ok(Some(file)) => {
            whole(&sh, id, &at, &from, &file).await?;
            if at.place.is_none()
                && let Some(place) = sh.place.clone()
            {
                drop(tokio::task::spawn_blocking(move || {
                    if let Some(hub) = sh.hub() {
                        // (Not noted now: at the next read, or the next start.)
                        let _ = hub.store.note_place(&[(id, at.key)], &place);
                    }
                }));
            }
            Ok(file)
        }
        // (No place known to the host at all: one bucket, never another.)
        Ok(None) if at.place.is_none() && sh.place.is_some() => Err(not_open(&at)),
        Ok(None) => Err(Code::NotFound.io(format!("its sound is gone from {from}"))),
        Err(e) if not_found(&e) => Err(no_location(format!(
            "its sound was put in {from}, and that isn't in the list now ({e}): add it again \
             under the same id"
        ))),
        Err(e) => Err(io::Error::new(e.kind(), format!("{from}: {e}"))),
    }
}

/// Recordings with no place noted looked at in one go.
const UNPLACED_AT_ONCE: usize = 100;

/// Looks for the recordings with no place noted in the store in use (asked, not fetched),
/// and notes that place in the entries of those found there. Once a start, beside the
/// sending; waits while the store can't be reached. Nothing without such recordings.
async fn note_places(sh: Arc<Shared>) {
    let (Some(store), Some(place)) = (sh.store.clone(), sh.place.clone()) else {
        return;
    };
    let at_once = sh.settings.uploads.max(1);
    let mut wait =
        idn_common::backoff::Backoff::new(sh.settings.retry_first, sh.settings.retry_max);
    let (mut after, mut noted, mut left) = (0u64, 0usize, 0usize);
    loop {
        // (The hub gone: the next start goes on.)
        let next = with_hub(&sh, move |h| h.store.unplaced(after, UNPLACED_AT_ONCE)).await;
        let mut rest = match next {
            Some(Ok(l)) => l,
            Some(Err(e)) => return sh.log(&format!("those with no place noted: {e}")),
            None => return,
        };
        let Some(last) = rest.last().map(|r| r.0) else {
            break;
        };
        let mut here: Vec<(u64, String)> = Vec::new();
        while !rest.is_empty() {
            let n = at_once.min(rest.len());
            let mut asked = tokio::task::JoinSet::new();
            for (id, key) in rest.drain(..n) {
                let (store, limit) = (store.clone(), sh.settings.timeout);
                asked.spawn(async move {
                    let r = bounded(limit, store.has(&key)).await;
                    (id, key, r)
                });
            }
            let mut away = false;
            while let Some(r) = asked.join_next().await {
                match r {
                    Ok((id, key, Ok(true))) => here.push((id, key)),
                    Ok((id, key, Err(e))) if !refused(&e) => {
                        rest.push((id, key));
                        away = true;
                    }
                    _ => left += 1,
                }
            }
            if away {
                if sh.hub().is_none() {
                    return;
                }
                tokio::time::sleep(wait.next()).await;
            } else {
                wait.reset();
            }
        }
        let at = place.clone();
        match with_hub(&sh, move |h| h.store.note_place(&here, &at)).await {
            Some(Ok(n)) => noted += n,
            Some(Err(e)) => return sh.log(&format!("their places not noted: {e}")),
            None => return,
        }
        after = last;
    }
    if noted + left > 0 {
        sh.log(&format!(
            "of those with no place noted, {noted} found in {place} and noted, {left} still \
             without one"
        ));
    }
}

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
async fn run(sh: Arc<Shared>, mut rx: mpsc::Receiver<Job>) {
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
            // (What an earlier try may have put is marked to be removed since then.)
            sh.missed.store(true, Ordering::Relaxed);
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
        Err(e) if e.kind() == io::ErrorKind::NotFound && crate::record::is_gone(&sh.dir, id) => {
            sh.log(&format!("recording {id}: no file to send"));
            let _ = hub.store.clip_upload_done(id);
            return Prepared::Done(Done::Nothing(id));
        }
        Err(e) => return Prepared::Done(Done::Unread(id, format!("its file: {e}"))),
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

/// The last bytes of a recording's object read back once it was sent: its last sound.
const TAIL: usize = 4096;

/// Sends recording `id`: its entry marked with its object once the bucket confirmed it, says
/// it holds all of it and gives its last bytes back, and only then its file removed. (An
/// address that answers yes to everything, a proxy or a web page, took each recording and
/// kept none; so did a store that remembered only the sizes.)
async fn upload(sh: Arc<Shared>, id: u64) -> Done {
    let Some(store) = sh.store.clone() else {
        return Done::Nothing(id);
    };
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
    let tail = body[body.len().saturating_sub(TAIL)..].to_vec();
    let place = sh.place.clone();
    let at = ClipAt { key, place };
    let to = at.clone();
    match with_hub(&sh, move |h| h.store.clip_upload_to(id, &to)).await {
        Some(Ok(PutTo::Go)) => {}
        Some(Ok(PutTo::Moved)) => sh.missed.store(true, Ordering::Relaxed),
        Some(Ok(PutTo::Wait)) => {
            return Done::Later(id, "an earlier one at its place is removed first".into());
        }
        Some(Err(e)) => return Done::Later(id, format!("the store: {e}")),
        // (Voice is stopping: its mark stays for the next start.)
        None => return Done::Nothing(id),
    }
    if let Err(e) = bounded(sh.settings.timeout, store.put(&at.key, body, CONTENT_TYPE)).await {
        return Done::Later(id, e.to_string());
    }
    // (What isn't right there is sent again to the same key; its mark stays till then.)
    match bounded(sh.settings.timeout, store.size(&at.key)).await {
        Ok(ClipSize::Bytes(n)) if n == bytes => {}
        Ok(ClipSize::Unknown) => {}
        Ok(there) => {
            let holds = match there {
                ClipSize::Bytes(n) => format!("{n} of its {bytes} bytes"),
                _ => "nothing".into(),
            };
            let why = format!("the bucket said it took it and holds {holds}");
            return Done::Later(id, why);
        }
        Err(e) => return Done::Later(id, format!("asking what the bucket holds: {e}")),
    }
    let (from, len) = (bytes - tail.len() as u64, tail.len() as u64);
    match bounded(sh.settings.timeout, store.piece(&at.key, from, len)).await {
        Ok(Some(there)) if there != tail => {
            let why = "the bucket said it took it and gives back other bytes than were sent";
            return Done::Later(id, why.into());
        }
        Ok(_) => {}
        Err(e) => return Done::Later(id, format!("reading back what the bucket holds: {e}")),
    }
    let confirmed = {
        let sh = sh.clone();
        tokio::task::spawn_blocking(move || {
            let Some(hub) = sh.hub() else {
                // (Marked still: sent again, to the same key, at the next start.)
                return Done::Nothing(id);
            };
            match hub.store.set_object(id, &at, bytes) {
                Ok(true) => {
                    crate::record::remove(&sh.dir, id);
                    Done::Uploaded(id)
                }
                Ok(false) => Done::UploadedGone(id, at),
                Err(e) => Done::Later(id, format!("the store: {e}")),
            }
        })
        .await
    };
    confirmed.unwrap_or_else(|e| Done::Later(id, e.to_string()))
}

/// `at` as its mark has it once it was found in the store in use with no place noted.
fn found_here(sh: &Shared, at: &ClipAt) -> Option<ClipAt> {
    let place = sh.place.clone().filter(|_| at.place.is_none())?;
    Some(ClipAt {
        key: at.key.clone(),
        place: Some(place),
    })
}

/// The mark of the removal `at` taken off, with its place noted since or not.
async fn unmark(sh: Arc<Shared>, at: ClipAt) {
    let marks = [found_here(&sh, &at), Some(at)];
    let done = with_hub(&sh, move |h| {
        marks
            .iter()
            .flatten()
            .try_for_each(|m| h.store.clip_delete_done(m))
    });
    if let Some(Err(e)) = done.await {
        // (Removed again later, which does no harm.)
        sh.log(&format!("a removal's mark not taken off: {e}"));
    }
}

/// Removes the object `at` where it was put; its mark taken off once that place confirmed
/// it. With no place noted it must be in the store in use: a removal says the same of one
/// that isn't there, and its sound would stay where it is. A store that refuses to say (an
/// S3 one does for a missing object when the key may not list) hasn't refused the removal,
/// which stays owed. (It counted as a try, and after the last the removal was given up.)
async fn delete(sh: Arc<Shared>, at: ClipAt) -> Done {
    let limit = sh.settings.timeout;
    let store = match sh.store_of(&at) {
        Ok(s) => s,
        Err(e) if at.place.is_none() => return Done::DeleteElsewhere(at, e.to_string()),
        Err(e) => return Done::DeleteLater(at, e),
    };
    let here = found_here(&sh, &at);
    // Whether it is still marked, and whether as found here before. (One done meanwhile isn't
    // removed twice: a recording may have been put there since.)
    let marks = (at.clone(), here.clone());
    let marked = with_hub(&sh, move |h| {
        let noted = match &marks.1 {
            Some(m) => h.store.clip_delete_owed(m)?,
            None => false,
        };
        io::Result::Ok((noted, noted || h.store.clip_delete_owed(&marks.0)?))
    });
    let noted = match marked.await {
        Some(Ok((noted, true))) => noted,
        Some(Ok((_, false))) => return Done::Deleted(at),
        Some(Err(e)) => return Done::DeleteLater(at, not_marked(&e)),
        None => return Done::DeleteLater(at, io::Error::other("Voice is stopping")),
    };
    if let Some(here) = here.filter(|_| !noted) {
        match bounded(limit, store.has(&at.key)).await {
            Ok(true) => {}
            Ok(false) => {
                let why = not_open(&at).to_string();
                return Done::DeleteElsewhere(at, why);
            }
            Err(e) if refused(&e) => {
                let why = format!(
                    "where it was put was never noted, and the store in use refuses to say \
                     whether it is there ({e})"
                );
                return Done::DeleteElsewhere(at, why);
            }
            Err(e) => return Done::DeleteLater(at, e),
        }
        if let Some(Err(e)) = with_hub(&sh, move |h| h.store.clip_delete_in(&here)).await {
            return Done::DeleteLater(at, not_marked(&e));
        }
    }
    if let Err(e) = bounded(limit, store.delete(&at.key)).await {
        return Done::DeleteLater(at, e);
    }
    unmark(sh, at.clone()).await;
    Done::Deleted(at)
}

/// The store's own failure `e` over a removal's mark: no refusal of the bucket's, whatever
/// its kind.
fn not_marked(e: &io::Error) -> io::Error {
    io::Error::other(format!("the store: {e}"))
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

    /// A sender with nothing to do, and no hub.
    fn idle(d: &std::path::Path) -> Sending {
        Sending::new(Arc::new(Shared::new(
            Some(Arc::new(MemoryClips::default())),
            None,
            None,
            quick(),
            d.to_owned(),
            None,
        )))
    }

    #[test]
    fn only_a_recordings_first_failure_holds_up_the_others() {
        let d = idn_common::testing::TempDir::new("voice-clips-first-failure");
        let mut s = idle(d.path());
        s.on_job(Some(Job::Upload(1)));
        assert_eq!(s.uploads.pop_first(), Some(1));
        s.sending.insert(1);
        s.on_done(Done::Later(1, "out of reach".into()));
        assert!(s.paused.is_some() && s.sending.is_empty());
        assert!(s.wake_at().is_some());
        // Waiting for its next try: not queued a second time, and still counted.
        s.on_job(Some(Job::Upload(1)));
        s.on_done(Done::Marks(vec![1], Vec::new(), None));
        assert!(s.uploads.is_empty());
        s.publish();
        assert_eq!(s.sh.waiting.load(Ordering::Relaxed), 1);
        s.paused = None;
        s.on_done(Done::Later(1, "out of reach".into()));
        assert!(s.paused.is_none());
        assert_eq!(s.unsent.failed(&1), 2);
        s.on_done(Done::Uploaded(1));
        s.publish();
        assert_eq!(s.sh.waiting.load(Ordering::Relaxed), 0);
        assert_eq!(s.wake_at(), None);
        assert!(s.sh.last_error.lock_ok().is_none());
    }

    /// A file that can't be read now waits by itself, the marks too; neither for the next
    /// start.
    #[test]
    fn what_cant_be_read_now_is_tried_again() {
        let d = idn_common::testing::TempDir::new("voice-clips-unread");
        let mut s = idle(d.path());
        s.sending.insert(1);
        s.on_done(Done::Unread(1, "its file: too many open files".into()));
        assert!(s.paused.is_none(), "the others go on");
        assert_eq!((s.unsent.failed(&1), s.unsent.waiting()), (1, 1));
        s.on_done(Done::Uploaded(1));
        assert_eq!(s.wake_at(), None);
        let failed = Some("reading those to send: busy".to_owned());
        s.on_done(Done::Marks(Vec::new(), Vec::new(), failed));
        assert!(s.wake_at().is_some());
        assert!(s.sh.last_error.lock_ok().is_some());
        s.on_done(Done::Marks(vec![2], Vec::new(), None));
        assert_eq!(s.wake_at(), None);
        assert!(s.uploads.contains(&2));
    }

    /// A recording's file that isn't there while its folder is empty (a disk of its own not
    /// there yet) keeps its mark, and is sent once the file is back.
    #[test]
    fn a_file_whose_disk_is_away_is_sent_once_it_is_back() {
        let d = idn_common::testing::TempDir::new("voice-clips-disk-away");
        let mem = Arc::new(MemoryClips::default());
        let id = {
            let hub = hub_on(&d, &Arc::new(MemoryClips::default()));
            hub.store.next_transmission().unwrap()
        };
        let file = crate::record::path(d.path(), id);
        let hub = hub_on(&d, &mem);
        hub.store
            .put_transmission_when_recorded(move || Some(transmission(id, Some(1), "ann")));
        idn_common::testing::wait_for("it was tried", Duration::from_secs(10), || {
            hub.status()["recordings"]["last_error"].is_string()
                || !hub.store.clip_uploads().unwrap().is_empty()
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(hub.store.clip_uploads().unwrap(), [id]);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut sound = Vec::new();
        for (n, p) in PACKETS.iter().enumerate() {
            sound.extend((n as u32 * 20).to_le_bytes());
            sound.extend((p.len() as u16).to_le_bytes());
            sound.extend_from_slice(p);
        }
        std::fs::write(&file, sound).unwrap();
        idn_common::testing::wait_for("it is sent", Duration::from_secs(10), || {
            hub.store.clip_uploads().unwrap().is_empty()
        });
        assert!(
            hub.store
                .transmission(id)
                .unwrap()
                .unwrap()
                .object
                .is_some()
        );
    }

    #[test]
    fn a_place_out_of_reach_holds_up_its_own_removals_alone() {
        let d = idn_common::testing::TempDir::new("voice-clips-place-away");
        let mut s = idle(d.path());
        let at = |key: &str, location: &str| ClipAt {
            key: key.into(),
            place: Some(ClipPlace {
                location: location.into(),
                folder: String::new(),
            }),
        };
        s.removing.insert(at("a", "one"));
        s.on_done(Done::Marks(
            Vec::new(),
            vec![at("a", "one"), at("b", "one"), at("c", "two")],
            None,
        ));
        // (The one being removed isn't queued again.)
        assert_eq!(s.deletes, BTreeSet::from([at("b", "one"), at("c", "two")]));
        s.on_done(Done::DeleteLater(
            at("a", "one"),
            io::Error::new(io::ErrorKind::TimedOut, "no answer"),
        ));
        assert_eq!(s.deletes, BTreeSet::from([at("c", "two")]));
        assert_eq!(s.tries.waiting(), 2);
        // (Not a try of theirs that failed: none is given up for it.)
        assert_eq!(s.tries.failed(&at("a", "one")), 0);
        s.publish();
        assert_eq!(s.sh.delete_waiting.load(Ordering::Relaxed), 3);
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
                place: None,
                settings: quick(),
            }),
            None,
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
                voice: true,
                messaging: true,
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
            crate::hub::Sound::Bucket(at) => assert_eq!(at.key, keys[0]),
            crate::hub::Sound::Disk(_) => panic!("its file is gone"),
        }
        let nowhere = transmission(id + 1000, None, "ann");
        let e = hub.sound_of(&nowhere).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        // Read back from the bucket: the packets, timed 20 ms apart.
        let frames = hub.bucket_frames(id, &t.clip().unwrap()).unwrap();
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
        fn has(&self, key: &str) -> ClipFuture<'_, bool> {
            self.bucket.has(key)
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
                place: None,
                settings: quick(),
            }),
            None,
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

    /// A bucket that says yes to a recording and keeps only its first bytes, or none of it
    /// (`keeps`), until `whole`.
    struct Loses {
        bucket: Arc<MemoryClips>,
        keeps: Option<usize>,
        whole: AtomicBool,
        puts: AtomicU64,
    }

    impl ClipStore for Loses {
        fn put(&self, key: &str, mut body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
            self.puts.fetch_add(1, Ordering::SeqCst);
            if !self.whole.load(Ordering::SeqCst) {
                let Some(n) = self.keeps else {
                    return Box::pin(async { Ok(()) });
                };
                body.truncate(n);
            }
            self.bucket.put(key, body, content_type)
        }
        fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
            self.bucket.get(key)
        }
        fn has(&self, key: &str) -> ClipFuture<'_, bool> {
            self.bucket.has(key)
        }
        fn size(&self, key: &str) -> ClipFuture<'_, ClipSize> {
            self.bucket.size(key)
        }
        fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
            self.bucket.delete(key)
        }
    }

    /// A recording's file stays, waiting, until the bucket holds all of it, whatever the
    /// bucket said to its sending.
    #[test]
    fn a_recording_the_bucket_doesnt_hold_keeps_its_file() {
        for keeps in [Some(5), None] {
            let d = idn_common::testing::TempDir::new("voice-clips-lost");
            let store = Arc::new(Loses {
                bucket: MemoryClips::new(),
                keeps,
                whole: AtomicBool::new(false),
                puts: AtomicU64::new(0),
            });
            let hub = Hub::with_recordings(
                store_in(&d),
                d.to_path_buf(),
                Arc::new(NoHost),
                None,
                Recordings::Bucket(ClipsConfig {
                    store: store.clone(),
                    place: None,
                    settings: quick(),
                }),
                None,
            )
            .unwrap();
            let id = record(&hub, None, "ann");
            wait_until("sent more than once", || {
                store.puts.load(Ordering::SeqCst) >= 2
            });
            let s = hub.recordings_status();
            assert_eq!((s.uploaded, s.waiting), (0, 1));
            assert!(crate::record::path(&d, id).exists());
            store.whole.store(true, Ordering::SeqCst);
            wait_until("sent whole", || hub.recordings_status().uploaded == 1);
            assert!(!crate::record::path(&d, id).exists());
            assert_eq!(store.bucket.keys().len(), 1);
        }
    }

    /// A bucket that remembers what it is sent by its size and gives none of it back, until
    /// `whole`; `ranges`: it can be asked for a piece.
    struct Hollow {
        bucket: Arc<MemoryClips>,
        ranges: bool,
        whole: AtomicBool,
        puts: AtomicU64,
    }

    impl ClipStore for Hollow {
        fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
            self.puts.fetch_add(1, Ordering::SeqCst);
            self.bucket.put(key, body, content_type)
        }
        fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
            if self.whole.load(Ordering::SeqCst) {
                return self.bucket.get(key);
            }
            Box::pin(async { Ok(Some(Vec::new())) })
        }
        fn has(&self, key: &str) -> ClipFuture<'_, bool> {
            self.bucket.has(key)
        }
        fn size(&self, key: &str) -> ClipFuture<'_, ClipSize> {
            self.bucket.size(key)
        }
        fn piece(&self, key: &str, start: u64, len: u64) -> ClipFuture<'_, Option<Vec<u8>>> {
            if !self.ranges {
                return Box::pin(async { Ok(None) });
            }
            if self.whole.load(Ordering::SeqCst) {
                return self.bucket.piece(key, start, len);
            }
            Box::pin(async { Ok(Some(Vec::new())) })
        }
        fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
            self.bucket.delete(key)
        }
    }

    fn hub_hollow(d: &std::path::Path, ranges: bool) -> (Arc<Hub>, Arc<Hollow>) {
        let store = Arc::new(Hollow {
            bucket: MemoryClips::new(),
            ranges,
            whole: AtomicBool::new(false),
            puts: AtomicU64::new(0),
        });
        let hub = Hub::with_recordings(
            store_in(d),
            d.to_path_buf(),
            Arc::new(NoHost),
            None,
            Recordings::Bucket(ClipsConfig {
                store: store.clone(),
                place: None,
                settings: quick(),
            }),
            None,
        )
        .unwrap();
        (hub, store)
    }

    /// A bucket that has a recording's size and not its content isn't believed: the file
    /// stays, waiting, until its last bytes come back as they were sent.
    #[test]
    fn a_recording_the_bucket_doesnt_give_back_keeps_its_file() {
        let d = idn_common::testing::TempDir::new("voice-clips-hollow");
        let (hub, store) = hub_hollow(&d, true);
        let id = record(&hub, None, "ann");
        wait_until("sent more than once", || {
            store.puts.load(Ordering::SeqCst) >= 2
        });
        let s = hub.recordings_status();
        assert_eq!((s.uploaded, s.waiting), (0, 1));
        assert!(crate::record::path(&d, id).exists());
        store.whole.store(true, Ordering::SeqCst);
        wait_until("sent whole", || hub.recordings_status().uploaded == 1);
        assert!(!crate::record::path(&d, id).exists());
    }

    /// An object that comes back empty or cut short is an error to whoever reads the
    /// recording, not a sound without sound, and is noted once.
    #[test]
    fn an_object_shorter_than_its_entry_is_an_error() {
        let d = idn_common::testing::TempDir::new("voice-clips-short");
        let (hub, store) = hub_hollow(&d, false);
        let id = record(&hub, None, "ann");
        wait_until("sent", || hub.recordings_status().uploaded == 1);
        let short = || hub.clips().unwrap().sh.short.lock_ok().clone();
        for _ in 0..2 {
            let e = heard(&hub, id).unwrap_err();
            assert!(!not_found(&e), "{e}");
            assert!(e.to_string().contains("gave 0 of"), "{e}");
            assert_eq!(short(), BTreeSet::from([id]));
        }
        store.whole.store(true, Ordering::SeqCst);
        assert_eq!(heard(&hub, id).unwrap(), PACKETS);
        assert!(short().is_empty());
        // Its last byte missing.
        let key = store.bucket.keys().remove(0);
        store
            .bucket
            .objects
            .lock_ok()
            .get_mut(&key)
            .unwrap()
            .0
            .pop();
        let e = heard(&hub, id).unwrap_err();
        assert!(e.to_string().contains("gave"), "{e}");
    }

    /// A bucket whose code panics for the recordings of `mallory`, and at every removal.
    struct Panics(Arc<MemoryClips>);

    impl ClipStore for Panics {
        fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
            assert!(!key.contains("mallory"), "a test's panic");
            self.0.put(key, body, content_type)
        }
        fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
            self.0.get(key)
        }
        fn has(&self, key: &str) -> ClipFuture<'_, bool> {
            self.0.has(key)
        }
        fn delete(&self, _: &str) -> ClipFuture<'_, ()> {
            panic!("a test's panic")
        }
    }

    /// Uploads and removals that panic, more than there are at once, take no place from the
    /// next: a newer recording is sent, and what they held stays marked for the next start.
    #[test]
    fn a_panic_holds_up_no_others() {
        let d = idn_common::testing::TempDir::new("voice-clips-panic");
        let hub = Hub::with_recordings(
            store_in(&d),
            d.to_path_buf(),
            Arc::new(NoHost),
            None,
            Recordings::Bucket(ClipsConfig {
                store: Arc::new(Panics(MemoryClips::new())),
                place: None,
                settings: quick(),
            }),
            None,
        )
        .unwrap();
        assert_eq!(quick().uploads, 2);
        let held: Vec<u64> = (0..3).map(|_| record(&hub, None, "mallory")).collect();
        let sent: Vec<u64> = (0..2).map(|_| record(&hub, None, "ann")).collect();
        wait_until("those after them sent", || {
            hub.recordings_status().uploaded == 2
        });
        assert_eq!(hub.store.clip_uploads().unwrap(), held);
        for id in sent {
            let gone = hub.store.remove_transmission(id).unwrap().unwrap();
            hub.clips().unwrap().delete(gone.clip().unwrap());
        }
        wait_until("both removals owed, with why", || {
            let s = hub.recordings_status();
            s.delete_waiting == 2 && s.last_error.is_some()
        });
        record(&hub, None, "bob");
        wait_until("a newer one sent", || hub.recordings_status().uploaded == 3);
        assert_eq!(hub.store.clip_deletes().unwrap().len(), 2);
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
                place: None,
                settings: ClipSettings {
                    delete_tries: tries,
                    ..quick()
                },
            }),
            None,
        )
        .unwrap()
    }

    /// Removing a recording, or the retention forgetting it, removes its object; a removal
    /// that failed as the bucket is out of reach is owed until it is back.
    #[test]
    fn removal_and_retention_remove_the_object() {
        let d = idn_common::testing::TempDir::new("voice-clips-remove");
        let mem = MemoryClips::new();
        // (One try alone: a bucket out of reach counts as none.)
        let hub = hub_tries(&d, &mem, 1);
        let a = record(&hub, None, "ann");
        let b = record(&hub, None, "bob");
        wait_until("both sent", || hub.recordings_status().uploaded == 2);
        assert_eq!(mem.keys().len(), 2);
        // Removed while the bucket can't be reached: the entry goes at once, the object
        // once the bucket is back.
        mem.set_down(true);
        let gone = hub.store.remove_transmission(a).unwrap().unwrap();
        let at = gone.clip().unwrap();
        assert_eq!(hub.store.clip_deletes().unwrap(), std::slice::from_ref(&at));
        let key = at.key.clone();
        hub.clips().unwrap().delete(at);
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
        hub.prune_before(i64::MAX, &|| true).unwrap();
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
        let gone = hub.store.remove_transmission(a).unwrap().unwrap();
        let at = gone.clip().unwrap();
        let key = at.key.clone();
        hub.clips().unwrap().delete(at);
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

    /// Two storage locations a host has, by their ids; a folder in one is the first part of
    /// its objects' keys. One taken off the list can't be opened.
    #[derive(Clone)]
    struct Sites {
        locations: Arc<Mutex<BTreeMap<String, Arc<MemoryClips>>>>,
    }

    /// A folder of a location of [`Sites`], looked up at each call.
    struct Folder(Sites, ClipPlace);

    impl Folder {
        fn call<T: Send + 'static>(
            &self,
            key: &str,
            f: impl FnOnce(Arc<MemoryClips>, String) -> ClipFuture<'static, T> + Send + 'static,
        ) -> ClipFuture<'_, T> {
            let there = self.0.locations.lock_ok().get(&self.1.location).cloned();
            let key = format!("{}/{key}", self.1.folder);
            let id = self.1.location.clone();
            Box::pin(async move {
                match there {
                    Some(m) => f(m, key).await,
                    None => Err(no_location(format!("no storage location {id:?}"))),
                }
            })
        }
    }

    impl ClipStore for Folder {
        fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
            let ctype = content_type.to_owned();
            self.call(key, move |m, k| {
                Box::pin(async move { m.put(&k, body, &ctype).await })
            })
        }
        fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
            self.call(key, |m, k| Box::pin(async move { m.get(&k).await }))
        }
        fn has(&self, key: &str) -> ClipFuture<'_, bool> {
            self.call(key, |m, k| Box::pin(async move { m.has(&k).await }))
        }
        fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
            self.call(key, |m, k| Box::pin(async move { m.delete(&k).await }))
        }
    }

    impl Sites {
        fn new() -> (Sites, Arc<MemoryClips>, Arc<MemoryClips>) {
            let (a, b) = (MemoryClips::new(), MemoryClips::new());
            let both = [
                ("loc-a".to_owned(), a.clone()),
                ("loc-b".to_owned(), b.clone()),
            ];
            let locations = Arc::new(Mutex::new(BTreeMap::from(both)));
            (Sites { locations }, a, b)
        }

        fn list(&self, id: &str, there: Option<&Arc<MemoryClips>>) {
            let mut l = self.locations.lock_ok();
            match there {
                Some(m) => l.insert(id.to_owned(), m.clone()),
                None => l.remove(id),
            };
        }

        /// A hub on `d` started with the recordings' store `to` (a location and a folder;
        /// none: this machine).
        fn start(&self, d: &std::path::Path, to: Option<(&str, &str)>) -> Arc<Hub> {
            let recordings = match to {
                None => Recordings::Database,
                Some((location, folder)) => {
                    let place = place(location, folder);
                    Recordings::Bucket(ClipsConfig {
                        store: Arc::new(Folder(self.clone(), place.clone())),
                        place: Some(place),
                        settings: quick(),
                    })
                }
            };
            let me = self.clone();
            let places = ClipPlaces::new(move |p| Arc::new(Folder(me.clone(), p.clone())));
            let (store, host) = (store_in(d), Arc::new(NoHost));
            Hub::with_recordings(store, d.to_path_buf(), host, None, recordings, Some(places))
                .unwrap()
        }
    }

    fn place(location: &str, folder: &str) -> ClipPlace {
        ClipPlace {
            location: location.into(),
            folder: folder.into(),
        }
    }

    /// Recording `id`'s packets as a replay, an export or a transcript reads them.
    fn heard(hub: &Hub, id: u64) -> io::Result<Vec<Vec<u8>>> {
        let t = hub.store.transmission(id)?.unwrap();
        let frames = match hub.sound_of(&t)? {
            crate::hub::Sound::Bucket(at) => hub.bucket_frames(id, &at)?,
            crate::hub::Sound::Disk(f) => f.collect::<io::Result<Vec<_>>>()?,
        };
        Ok(frames.into_iter().map(|f| f.1).collect())
    }

    /// `id`'s entry as a version that noted no place left it.
    fn forget_place(hub: &Hub, id: u64) {
        let t = hub.store.transmission(id).unwrap().unwrap();
        let old = Transmission { place: None, ..t };
        hub.store.put_transmission(&old).unwrap();
        hub.store.flush().unwrap();
    }

    fn sent(hub: &Hub, n: u64) {
        wait_until("sent", || hub.recordings_status().uploaded == n);
    }

    /// Every recording plays from where it was put, whatever the store is now: one in a
    /// location, one in another, one kept on this machine; with the store either location,
    /// this machine, or another folder. A location taken off the list is said to be.
    #[test]
    fn a_recording_plays_from_where_it_was_put() {
        let d = idn_common::testing::TempDir::new("voice-clips-places");
        let (sites, a, b) = Sites::new();
        let hub = sites.start(&d, None);
        let here = record(&hub, None, "ann");
        drop(hub);
        let hub = sites.start(&d, Some(("loc-a", "vit")));
        let first = record(&hub, None, "ann");
        sent(&hub, 1);
        drop(hub);
        let hub = sites.start(&d, Some(("loc-b", "vit")));
        let second = record(&hub, None, "bob");
        sent(&hub, 1);
        drop(hub);
        assert_eq!((a.keys().len(), b.keys().len()), (1, 1));
        for to in [
            Some(("loc-b", "vit")),
            None,
            Some(("loc-a", "vit")),
            Some(("loc-a", "other")),
        ] {
            let hub = sites.start(&d, to);
            for id in [here, first, second] {
                assert_eq!(heard(&hub, id).unwrap(), PACKETS, "{id} with {to:?}");
            }
            let t = hub.store.transmission(first).unwrap().unwrap();
            assert_eq!(t.place, Some(place("loc-a", "vit")));
            assert_eq!(hub.store.transmission(here).unwrap().unwrap().place, None);
        }
        let hub = sites.start(&d, None);
        sites.list("loc-a", None);
        let e = heard(&hub, first).unwrap_err();
        assert!(not_found(&e), "{e}");
        assert!(e.to_string().contains("isn't in the list"), "{e}");
        assert_eq!(heard(&hub, second).unwrap(), PACKETS);
        // Out of reach is another thing, and gone is another again.
        b.set_down(true);
        assert!(!not_found(&heard(&hub, second).unwrap_err()));
        b.set_down(false);
        b.objects.lock_ok().clear();
        let e = heard(&hub, second).unwrap_err();
        assert!(not_found(&e) && e.to_string().contains("gone from"), "{e}");
    }

    /// A removal and the retention take the object out of the place it was put in, with
    /// another store in use or none; while that place isn't in the list the removal is
    /// owed, over a restart too.
    #[test]
    fn a_removal_is_made_where_the_recording_was_put() {
        let d = idn_common::testing::TempDir::new("voice-clips-places-remove");
        let (sites, a, b) = Sites::new();
        let hub = sites.start(&d, Some(("loc-a", "vit")));
        let ids = [
            record(&hub, None, "ann"),
            record(&hub, None, "bob"),
            record(&hub, None, "cy"),
        ];
        sent(&hub, 3);
        drop(hub);
        // Another location in use: removed by hand.
        let hub = sites.start(&d, Some(("loc-b", "vit")));
        let gone = hub.store.remove_transmission(ids[0]).unwrap().unwrap();
        hub.clips().unwrap().delete(gone.clip().unwrap());
        wait_until("removed there", || a.keys().len() == 2);
        // Its location off the list: owed, however often it is tried.
        sites.list("loc-a", None);
        let gone = hub.store.remove_transmission(ids[1]).unwrap().unwrap();
        hub.clips().unwrap().delete(gone.clip().unwrap());
        wait_until("owed", || {
            let s = hub.recordings_status();
            s.delete_waiting == 1 && s.last_error.is_some()
        });
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(hub.recordings_status().delete_failed, 0);
        assert_eq!(hub.store.clip_deletes().unwrap().len(), 1);
        drop(hub);
        // None in use now, the location back: what is owed goes, and so does what the
        // retention forgets.
        sites.list("loc-a", Some(&a));
        let hub = sites.start(&d, None);
        wait_until("the owed one removed", || a.keys().len() == 1);
        hub.prune_before(i64::MAX, &|| true).unwrap();
        wait_until("the retention's", || a.keys().is_empty());
        wait_until("nothing owed", || {
            hub.store.clip_deletes().unwrap().is_empty()
                && hub.recordings_status().delete_waiting == 0
        });
        assert!(b.keys().is_empty());
    }

    /// Recordings of a version that noted no place, in two locations: a start with each
    /// notes those it finds there, and all play from then on. One not noted yet says so,
    /// and its removal waits for a start with its location.
    #[test]
    fn places_never_noted_are_noted_once_their_store_is_in_use() {
        let d = idn_common::testing::TempDir::new("voice-clips-unplaced");
        let (sites, a, b) = Sites::new();
        let hub = sites.start(&d, Some(("loc-a", "vit")));
        let (first, removed) = (record(&hub, None, "ann"), record(&hub, None, "ann"));
        sent(&hub, 2);
        drop(hub);
        let hub = sites.start(&d, Some(("loc-b", "vit")));
        let second = record(&hub, None, "bob");
        sent(&hub, 1);
        for id in [first, removed, second] {
            forget_place(&hub, id);
        }
        drop(hub);

        let noted = |hub: &Hub, id: u64| hub.store.transmission(id).unwrap().unwrap().place;
        let hub = sites.start(&d, Some(("loc-b", "vit")));
        wait_until("the second noted", || {
            noted(&hub, second) == Some(place("loc-b", "vit"))
        });
        let e = heard(&hub, first).unwrap_err();
        assert!(
            not_found(&e) && e.to_string().contains("never noted"),
            "{e}"
        );
        assert_eq!(noted(&hub, first), None);
        // Removed: its object isn't here, so the removal is still owed.
        let gone = hub.store.remove_transmission(removed).unwrap().unwrap();
        hub.clips().unwrap().delete(gone.clip().unwrap());
        wait_until("owed", || hub.recordings_status().delete_waiting == 1);
        drop(hub);
        assert_eq!(a.keys().len(), 2);

        let hub = sites.start(&d, Some(("loc-a", "vit")));
        wait_until("the first noted", || {
            noted(&hub, first) == Some(place("loc-a", "vit"))
        });
        wait_until("the owed removal made", || a.keys().len() == 1);
        drop(hub);
        let hub = sites.start(&d, None);
        for id in [first, second] {
            assert_eq!(heard(&hub, id).unwrap(), PACKETS);
        }
        assert_eq!(b.keys().len(), 1);
    }

    /// The program ended after an unplaced removal's object was removed, before its mark was
    /// taken off: the mark says where it was, so the next start ends it, whatever the store.
    #[test]
    fn a_removal_found_somewhere_ends_after_a_stop() {
        let d = idn_common::testing::TempDir::new("voice-clips-found");
        let (sites, a, _b) = Sites::new();
        let hub = sites.start(&d, Some(("loc-a", "vit")));
        let id = record(&hub, None, "ann");
        sent(&hub, 1);
        forget_place(&hub, id);
        let gone = hub.store.remove_transmission(id).unwrap().unwrap();
        let here = ClipAt {
            place: Some(place("loc-a", "vit")),
            ..gone.clip().unwrap()
        };
        // (As the removal does it, up to the stop.)
        hub.store.clip_delete_in(&here).unwrap();
        a.objects.lock_ok().clear();
        assert_eq!(hub.store.clip_deletes().unwrap(), [here]);
        drop(hub);
        let hub = sites.start(&d, Some(("loc-b", "vit")));
        wait_until("nothing owed", || {
            hub.store.clip_deletes().unwrap().is_empty()
                && hub.recordings_status().delete_waiting == 0
        });
        assert_eq!(hub.recordings_status().delete_failed, 0);
    }

    /// The object an upload left, its end not noted before a stop, is removed once the
    /// recording went elsewhere, or was removed before it was sent again.
    #[test]
    fn an_upload_cut_off_leaves_no_object_behind() {
        let d = idn_common::testing::TempDir::new("voice-clips-cut-off");
        let (sites, a, b) = Sites::new();
        a.set_down(true);
        // A recording tried in the first location, and its object there after all.
        let tried = |hub: &Hub| {
            let id = record(hub, None, "ann");
            wait_until("tried", || hub.recordings_status().last_error.is_some());
            let t = transmission(id, None, "ann");
            let key = object_key(&quick().prefix, &quick().site, &t, None);
            let object = (b"sound".to_vec(), CONTENT_TYPE.to_owned());
            a.objects.lock_ok().insert(format!("vit/{key}"), object);
            id
        };
        let hub = sites.start(&d, Some(("loc-a", "vit")));
        tried(&hub);
        drop(hub);
        a.set_down(false);
        let hub = sites.start(&d, Some(("loc-b", "vit")));
        sent(&hub, 1);
        wait_until("the first one removed", || a.keys().is_empty());
        assert_eq!(b.keys().len(), 1);
        drop(hub);
        // Removed before it was sent again.
        a.set_down(true);
        let hub = sites.start(&d, Some(("loc-a", "vit")));
        let id = tried(&hub);
        hub.store.remove_transmission(id).unwrap().unwrap();
        assert_eq!(hub.store.clip_deletes().unwrap().len(), 1);
        a.set_down(false);
        wait_until("its object removed", || a.keys().is_empty());
        wait_until("nothing owed", || {
            hub.store.clip_deletes().unwrap().is_empty()
        });
        assert_eq!(b.keys().len(), 1);
    }

    /// A bucket whose key may not list: asked about an object that isn't there, it refuses.
    struct NoList(Arc<MemoryClips>);

    impl ClipStore for NoList {
        fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
            self.0.put(key, body, content_type)
        }
        fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
            self.0.get(key)
        }
        fn has(&self, key: &str) -> ClipFuture<'_, bool> {
            if self.0.object(key).is_some() {
                return Box::pin(async { Ok(true) });
            }
            Box::pin(async { Err(io::Error::new(io::ErrorKind::PermissionDenied, "403")) })
        }
        fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
            self.0.delete(key)
        }
    }

    /// A removal with no place noted stays owed when the store in use refuses to say whether
    /// the object is there; only the removal itself refused counts as a try.
    #[test]
    fn a_refused_question_is_no_refused_removal() {
        let d = idn_common::testing::TempDir::new("voice-clips-no-list");
        let mem = MemoryClips::new();
        let start = || {
            Hub::with_recordings(
                store_in(&d),
                d.to_path_buf(),
                Arc::new(NoHost),
                None,
                Recordings::Bucket(ClipsConfig {
                    store: Arc::new(NoList(mem.clone())),
                    place: Some(place("loc-b", "vit")),
                    settings: quick(),
                }),
                None,
            )
            .unwrap()
        };
        let hub = start();
        let id = record(&hub, None, "ann");
        sent(&hub, 1);
        forget_place(&hub, id);
        // (As if it had been put in another bucket.)
        let away = std::mem::take(&mut *mem.objects.lock_ok());
        assert_eq!(away.len(), 1);
        let gone = hub.store.remove_transmission(id).unwrap().unwrap();
        hub.clips().unwrap().delete(gone.clip().unwrap());
        wait_until("owed", || hub.recordings_status().delete_waiting == 1);
        std::thread::sleep(Duration::from_millis(500));
        let s = hub.recordings_status();
        assert_eq!((s.delete_waiting, s.delete_failed), (1, 0));
        assert_eq!(hub.store.clip_deletes().unwrap().len(), 1);
        drop(hub);
        // In the store in use, but locked: that is a removal refused, given up in the end.
        *mem.objects.lock_ok() = away;
        mem.set_locked(true);
        let hub = start();
        wait_until("given up", || hub.recordings_status().delete_failed == 1);
        wait_until("its mark taken off", || {
            hub.store.clip_deletes().unwrap().is_empty()
        });
        assert_eq!(mem.keys().len(), 1);
    }

    /// One read before the look at the start came to it has its place noted by the read.
    #[test]
    fn a_read_notes_the_place() {
        let d = idn_common::testing::TempDir::new("voice-clips-read-notes");
        let (sites, _a, _b) = Sites::new();
        let hub = sites.start(&d, Some(("loc-a", "vit")));
        let id = record(&hub, None, "ann");
        sent(&hub, 1);
        // (The start's look is over by then: there was nothing to look for.)
        forget_place(&hub, id);
        assert_eq!(heard(&hub, id).unwrap(), PACKETS);
        wait_until("noted", || {
            let t = hub.store.transmission(id).unwrap().unwrap();
            t.place == Some(place("loc-a", "vit"))
        });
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
                delete_waiting: 0,
            }
        );
        assert!(hub.clips().is_none());
    }
}
