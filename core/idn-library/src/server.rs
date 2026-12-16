//! The library's machine side (media library v2, idn-extensions.md §E.12.11, 2026-11-22):
//! the index ([`super::index`]) kept current in the background (the folder looked at again,
//! new files hashed, the trash emptied of what is past its days), and the site's requests
//! answered over `channel/1`: the catalog, changes since a place, uploads, deletes (refused
//! for an item held in use unless its name is typed back), the trash, the marks, the space.
//! Embeddable: the IDN Node runs one for its media folder (idn-node.md §N.26); a program
//! hosting the Site Manager (an embedding application) runs one with its own membership
//! (`host::Handle::join_own_site`) and channel.

use super::index::{self, Entry, Index};
use super::{Catalog, FILE_PREFIX, META_DIR, META_FILE, kinds};
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::{FileInfo, FileSink, Handler, PathSink, Peer, Reply};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// File ids of uploads on the channel: `upload:` and the upload's token.
pub const UPLOAD_PREFIX: &str = "upload:";
/// How fast new files are hashed in the background (bytes a second): the host's disk is
/// shared with live work (a full rebuild once stalled its other services).
pub const HASH_RATE: u64 = 40 * 1024 * 1024;
/// How often the folder is looked at again (files copied in by hand, renamed, removed).
pub const RESCAN_EVERY: Duration = Duration::from_secs(20);
/// Room kept free on the library's disk: an upload that would leave less is refused.
pub const KEEP_FREE: u64 = 2 * 1024 * 1024 * 1024;
/// The longest a `changes` request waits for one.
pub const CHANGES_WAIT: Duration = Duration::from_secs(25);
/// The incoming folder inside [`META_DIR`]: uploads as they arrive.
const INCOMING_DIR: &str = "incoming";
/// Background changes (hashes, facts) are written at most this often: a big library's
/// first look hashes thousands of small files, and its index written whole after each
/// would be gigabytes of writes on a disk others use.
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// How often the index files on shares whose index is kept there are looked at, for
/// other servers' changes.
pub const SHARES_FOLLOW_EVERY: Duration = Duration::from_secs(2);
/// A file that couldn't be read for its hash (no permission, a share down) is tried
/// again after this long, others hashed meanwhile.
const HASH_RETRY: Duration = Duration::from_secs(600);
/// An upload offered and not sent, or stopped, ends after this long without a byte
/// arriving, its room on the disk and its place among the uploads given back (an offer
/// whose push never came held both for a day).
const UPLOAD_IDLE: Duration = Duration::from_secs(15 * 60);
/// An item's last use ([`Entry::used`]) is written again only once it is this old: a
/// show fetching and playing the same items all day writes nothing more.
pub const USED_EVERY: Duration = Duration::from_secs(3600);

/// An upload, from its offer to its item.
#[derive(Debug, Clone)]
struct Upload {
    /// The uploading machine's fingerprint (only it may send the file).
    from: String,
    folder: String,
    name: String,
    size: u64,
    /// `waiting`, `receiving`, `cut` (stopped part way: what arrived is kept, and a push
    /// again goes on after it), `done` or `failed`.
    state: &'static str,
    done: Arc<AtomicU64>,
    item: Option<String>,
    /// The item was in the library already (same SHA-256): that one is answered.
    existing: bool,
    error: String,
    at: Instant,
    /// Its bytes arrived when last looked at, and when it last showed life (offered, its
    /// push begun, a byte more since the look before): [`UPLOAD_IDLE`].
    seen: u64,
    active: Instant,
    /// Its pushes under way, and the newest one's number: a push still going when a newer
    /// began writes nothing more, and its end says nothing of the upload.
    pushes: u32,
    latest: Arc<Mutex<u64>>,
}

/// What a host knows of a media file ([`LibraryServer::set_prober`]): `{"duration",
/// "width", "height", "codec", "alpha", "audio_tracks"}` (any left out unknown); `None`
/// when it can't read it. `idn_ffmpeg::media::library_facts` is one.
pub type Prober = Arc<dyn Fn(&Path) -> Option<Value> + Send + Sync>;

/// Index `ix`'s entry `e` as the catalog lists it: its title and tags, what IDN Data
/// found of it (`meta`, by id) and the prober's facts where IDN Data hasn't them.
pub(crate) fn entry_item(
    ix: &Index,
    e: &Entry,
    meta: &BTreeMap<String, Value>,
    facts: &BTreeMap<String, (u64, u64, Value)>,
) -> Option<super::Item> {
    let name = e.path.rsplit('/').next()?;
    let mut it = super::Item {
        id: e.id.clone(),
        path: e.path.clone(),
        sha256: e.sha256.clone(),
        kind: e.kind.clone(),
        attached_to: e.attached_to.clone(),
        role: e.role.clone(),
        attachments: ix
            .attachments_of(&e.id)
            .into_iter()
            .map(|(id, role)| super::Attachment { id, role })
            .collect(),
        data: e
            .data
            .keys()
            .filter_map(|h| Some((h.clone(), e.data_of(h)?)))
            .collect(),
        rev: e.rev,
        aliases: ix.aliases_of(&e.id),
        font: e.font.clone(),
        // (A recording's folder name has no ending to leave off.)
        title: if e.title.is_empty() && e.kind == crate::recording::KIND {
            name.to_owned()
        } else if e.title.is_empty() {
            name.rsplit_once('.').map_or(name, |(s, _)| s).to_owned()
        } else {
            e.title.clone()
        },
        folder: e.path.rsplit_once('/').map_or("", |(f, _)| f).to_owned(),
        size: e.size,
        modified: e.mtime,
        used: e.used,
        away: e.away,
        too_big: e.away && ix.too_big_to_sync(e.size),
        tags: e.tags.clone(),
        ..Default::default()
    };
    super::apply_meta(&mut it, meta.get(&e.id).unwrap_or(&Value::Null));
    if let Some((_, _, f)) = facts.get(&e.id) {
        it.duration = it.duration.or(f["duration"].as_f64());
        it.width = it.width.or(f["width"].as_u64().map(|x| x as u32));
        it.height = it.height.or(f["height"].as_u64().map(|x| x as u32));
        it.codec = it.codec.clone().or(f["codec"].as_str().map(str::to_owned));
        it.alpha = it.alpha.or(f["alpha"].as_bool());
        it.audio_tracks = it
            .audio_tracks
            .or(f["audio_tracks"].as_u64().map(|x| x as u32));
    }
    // A recording's facts, read from its folder (again only once it changed).
    if e.kind == crate::recording::KIND
        && !e.away
        && let Some(dir) = ix.full(&e.path)
    {
        let r = crate::recording::listing(&dir, e.size, e.mtime);
        it.duration = r["seconds"].as_f64();
        it.recording = Some(r);
    }
    Some(it)
}

/// The engine an administrator's token is for ([`LibraryServer::set_admin_check`]): the
/// IDN Node's, which a Site Manager gives with `control` to its administrators only.
pub const ADMIN_ENGINE: &str = "node";

/// Who a request comes from: for sets' owners and rights.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caller {
    /// The machine it came over the site from ("" a program on the library's machine).
    pub machine: String,
    /// The user its site token names ("" none).
    pub user: String,
    /// `admin` (a site token with `control`; a program on the library's machine unless it
    /// says otherwise), `viewer` (a read-only token), else `operator`.
    pub role: String,
}

impl Caller {
    /// Whether it may do what an administrator may.
    pub fn admin(&self) -> bool {
        self.role == "admin"
    }

    /// Who it is, as kept versions say it: the machine it came from and its user
    /// ("BOOTH (ann)"), one of them, or "" (a program on the library's machine naming no
    /// user).
    pub(crate) fn label(&self) -> String {
        match (self.machine.is_empty(), self.user.is_empty()) {
            (true, true) => String::new(),
            (true, false) => self.user.clone(),
            (false, true) => self.machine.clone(),
            (false, false) => format!("{} ({})", self.machine, self.user),
        }
    }

    /// A program on the library's machine ([`LibraryServer::local`]): who it says it acts
    /// for (`"as": {"role", "user"}`), trusted (it checked its own users); an
    /// administrator unless it says.
    pub fn local(v: &Value) -> Caller {
        let a = &v["as"];
        Caller {
            machine: String::new(),
            user: a["user"].as_str().unwrap_or("").to_owned(),
            role: match a["role"].as_str() {
                Some("operator") => "operator",
                Some("viewer") => "viewer",
                _ => "admin",
            }
            .to_owned(),
        }
    }
}

/// IDN Data's facts as last read, and their file's stamp then (`None`: no file).
type KeptMeta = (Option<Stamp>, Arc<BTreeMap<String, Value>>);

/// The library's machine side; dropping it stops its background work.
pub struct LibraryServer {
    pub(crate) dir: PathBuf,
    pub(crate) name: Mutex<String>,
    pub(crate) index: Mutex<Index>,
    /// Told when the index changes (`changes` waiters).
    pub(crate) changed: Condvar,
    uploads: Mutex<BTreeMap<String, Upload>>,
    pub(crate) stop: Arc<AtomicBool>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(crate) prober: Mutex<Option<Prober>>,
    /// Facts the prober gave, by id: (size, mtime, facts), kept in `facts.json`.
    pub(crate) facts: Mutex<BTreeMap<String, (u64, u64, Value)>>,
    /// IDN Data's facts ([`super::read_meta`]) as last read, with their file's stamp then
    /// (`None`: no file): read again only once the file changed (read
    /// and parsed whole for every catalog and every item asked for).
    meta: Mutex<Option<KeptMeta>>,
    /// The index or the facts changed in the background and aren't written yet; and
    /// when they last were.
    index_dirty: AtomicBool,
    facts_dirty: AtomicBool,
    saved_at: Mutex<Instant>,
    /// Its folder as held in [`OPEN_DIRS`] (let go at the end of its `Drop`).
    held: PathBuf,
    /// Checks the site token a change to the folders or settings carries
    /// ([`set_admin_check`](Self::set_admin_check)); `None`: no such change over the site.
    admins: Mutex<Option<Arc<idn_web::TokenCheck>>>,
    /// Sync of chosen sets with other campuses ([`crate::sync`]).
    pub(crate) sync: crate::sync::SetSync,
}

/// The folders a library is open on in this program: one at a time (an
/// instance dropped while its worker held it ended later, on the worker, and
/// saved its index and facts over those of the instance opened meanwhile). A second
/// `open` waits for the first's end; [`LibraryServer::close`] waits for it too.
static OPEN_DIRS: Mutex<std::collections::BTreeSet<PathBuf>> =
    Mutex::new(std::collections::BTreeSet::new());
static OPEN_DIRS_CHANGED: Condvar = Condvar::new();
/// How long `open` and `close` wait for an instance's end.
const OPEN_WAIT: Duration = Duration::from_secs(10);

/// Waits up to `wait` until `cond` holds of the open folders; the folders then, held.
fn open_dirs_wait(
    wait: Duration,
    cond: impl Fn(&std::collections::BTreeSet<PathBuf>) -> bool,
) -> std::sync::MutexGuard<'static, std::collections::BTreeSet<PathBuf>> {
    let end = Instant::now() + wait;
    let mut g = OPEN_DIRS.lock_ok();
    while !cond(&g) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        g = OPEN_DIRS_CHANGED
            .wait_timeout(g, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    g
}

/// The facts' file in the library's [`META_DIR`].
const FACTS_FILE: &str = "facts.json";

/// A file's length, modified time and (Unix) inode: whether it is still the one read.
type Stamp = (u64, Option<std::time::SystemTime>, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let ino = 0;
    Some((m.len(), m.modified().ok(), ino))
}

/// The folder in [`META_DIR`] where a program on the library's machine puts a file for
/// [`LibraryServer::local`]'s `import` (IDN Data's uploads).
pub const UPLOADS_DIR: &str = "uploads";

/// The prober's facts kept in the library at `dir` ([`FACTS_FILE`]), by id: (size,
/// mtime, facts). One that can't be read is set aside and said, not saved over.
fn load_facts(dir: &Path) -> BTreeMap<String, (u64, u64, Value)> {
    idn_common::fsutil::load_saved(&dir.join(META_DIR).join(FACTS_FILE), |b| {
        serde_json::from_slice::<Value>(b).ok()
    })
    .unwrap_or_else(|why| {
        idn_open_protocol::log::log(&format!("library: {why}"));
        None
    })
    .and_then(|v| v.as_object().cloned())
    .map(|m| {
        m.into_iter()
            .filter_map(|(id, f)| {
                Some((
                    id,
                    (
                        f["size"].as_u64()?,
                        f["mtime"].as_u64()?,
                        f["facts"].clone(),
                    ),
                ))
            })
            .collect()
    })
    .unwrap_or_default()
}

/// A request's `tags` (strings only).
fn tags_of(v: &Value) -> Vec<String> {
    v["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_owned))
        .collect()
}

/// The catalog of index `ix` for the machine named `name`.
fn catalog_of(
    ix: &Index,
    name: String,
    meta: &BTreeMap<String, Value>,
    facts: &BTreeMap<String, (u64, u64, Value)>,
) -> Catalog {
    Catalog {
        version: ix.seq(),
        name,
        folders: ix.folders().to_vec(),
        items: ix
            .items()
            .filter_map(|e| entry_item(ix, e, meta, facts))
            .collect(),
    }
}

/// The catalog of the library at `dir` as its index file has it, read by a program on
/// the library's machine beside the program that keeps it (IDN Data beside the IDN Node:
/// ask it to look at the folder first, [`LibraryServer::local`]'s `rescan`). Its folders
/// as they are now; an error when the index can't be read.
pub fn read_catalog(dir: &Path, name: &str) -> io::Result<Catalog> {
    let ix = Index::load(dir)?;
    let folders = index::look(dir, ix.roots())
        .map(|l| l.folders().to_vec())
        .unwrap_or_default();
    let mut c = catalog_of(
        &ix,
        name.to_owned(),
        &super::read_meta(dir),
        &load_facts(dir),
    );
    c.folders = folders;
    Ok(c)
}

impl Drop for LibraryServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // (Dropped on the worker itself, when it held the last reference: not waited for,
        // which would never end; it returns at its next look at `stop`.)
        if let Some(w) = self.worker.lock_ok().take()
            && w.thread().id() != std::thread::current().id()
        {
            let _ = w.join();
        }
        // What the background changed and hadn't written yet, and the journal folded
        // into the index's file.
        {
            let ix = self.index.lock_ok();
            let waiting = self.index_dirty.load(Ordering::Relaxed) || ix.journal_lines() > 0;
            if waiting && let Err(e) = ix.save_whole() {
                idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
            }
        }
        self.save_facts();
        // Its folder free for the next instance (all written first).
        OPEN_DIRS.lock_ok().remove(&self.held);
        OPEN_DIRS_CHANGED.notify_all();
    }
}

/// A file name made safe for the library: [`super::safe_file_name`], and one the library
/// takes ([`crate::filekinds::upload_name_ok`]).
fn safe_file_name(name: &str) -> Option<String> {
    super::safe_file_name(name).filter(|s| crate::filekinds::upload_name_ok(s))
}

/// What [`safe_folder`] refuses, as said to the person.
pub(crate) const FOLDER_RULE: &str = "folder: each part a name every system can make (no .., no hidden \
     part, none of : ? * | \" < >, no dot or space at the end)";

/// A folder path made safe ("" for the top): each part a name every system can make
/// ([`idn_common::fsutil::safe_name`]), not partial, and inside the library.
pub(crate) fn safe_folder(folder: &str) -> Option<String> {
    let parts: Vec<&str> = folder
        .split('/')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    // (Nor `:` on any system, as the shared rule: on Windows "C:/…" or "D:x" joined to
    // the library's folder replaced it, and an upload landed anywhere. Each
    // part a plain name.)
    if parts
        .iter()
        .any(|p| !idn_common::fsutil::safe_name(p) || !super::shown(p))
    {
        return None;
    }
    // (`@NAME` is an indexed folder: only through `Index::folder_place`, which checks its
    // write switch.)
    if parts.first().is_some_and(|p| p.starts_with('@')) {
        return None;
    }
    Some(parts.join("/"))
}

impl LibraryServer {
    /// The library at `dir` (made if missing) for the machine named `name`: its index read
    /// and brought up to date, its background work started.
    /// One open at a time on a folder in a program: while another instance on it is still
    /// open (or ending), this waits up to 10 s for its end, then refuses.
    pub fn open(dir: &Path, name: &str) -> io::Result<Arc<LibraryServer>> {
        std::fs::create_dir_all(dir.join(META_DIR))?;
        let held = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
        {
            let mut open = open_dirs_wait(OPEN_WAIT, |o| !o.contains(&held));
            if !open.insert(held.clone()) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "the library at {} is still open in this program (close the other first)",
                        dir.display()
                    ),
                ));
            }
        }
        // (Let go again if the open fails below.)
        struct Holding(Option<PathBuf>);
        impl Drop for Holding {
            fn drop(&mut self) {
                if let Some(h) = self.0.take() {
                    OPEN_DIRS.lock_ok().remove(&h);
                    OPEN_DIRS_CHANGED.notify_all();
                }
            }
        }
        let mut holding = Holding(Some(held.clone()));
        // Uploads left by an earlier run: their tokens ended with it.
        let _ = std::fs::remove_dir_all(dir.join(META_DIR).join(INCOMING_DIR));
        // (An index that can't be read stops the library, rather than every item getting
        // a new id.)
        let mut ix = Index::load(dir)?;
        if ix.rescan() {
            ix.save()?;
        }
        let s = Arc::new(LibraryServer {
            dir: dir.to_owned(),
            name: Mutex::new(name.to_owned()),
            index: Mutex::new(ix),
            changed: Condvar::new(),
            uploads: Mutex::new(BTreeMap::new()),
            stop: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
            prober: Mutex::new(None),
            // (One that can't be read is set aside and said, not saved over.)
            facts: Mutex::new(load_facts(dir)),
            meta: Mutex::new(None),
            index_dirty: AtomicBool::new(false),
            facts_dirty: AtomicBool::new(false),
            saved_at: Mutex::new(Instant::now()),
            held,
            admins: Mutex::new(None),
            sync: crate::sync::SetSync::open(dir, name),
        });
        s.sync.set_keep_free(KEEP_FREE);
        // (Held by the instance from now on: its `Drop` lets go.)
        holding.0 = None;
        let weak = Arc::downgrade(&s);
        let stop = s.stop.clone();
        let w = std::thread::Builder::new()
            .name("idn-library".into())
            .spawn(move || background(weak, stop))?;
        *s.worker.lock_ok() = Some(w);
        // Sync: the index's changes on one thread, the files' bytes on another.
        for files in [false, true] {
            let weak = Arc::downgrade(&s);
            let stop = s.stop.clone();
            std::thread::Builder::new()
                .name(
                    if files {
                        "idn-library-files"
                    } else {
                        "idn-library-sync"
                    }
                    .into(),
                )
                .spawn(move || sync_loop(weak, stop, files))?;
        }
        Ok(s)
    }

    /// Closes this library and returns once its work has stopped and everything is saved,
    /// so the folder can be opened again at once. Other handles
    /// to it still held: waits up to 10 s for them to go, then says so (it ends with the
    /// last of them). Its background work (rescans, hashing new files, emptying the trash)
    /// stops at once either way: a handle still serving it (a channel's) answers from what
    /// it has until dropped, so drop those first.
    pub fn close(self: Arc<Self>) -> io::Result<()> {
        let held = self.held.clone();
        self.stop.store(true, Ordering::Relaxed);
        self.sync.stop();
        drop(self);
        let open = open_dirs_wait(OPEN_WAIT, |o| !o.contains(&held));
        if open.contains(&held) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the library is still held elsewhere in this program: it ends with the last handle",
            ));
        }
        Ok(())
    }

    /// Serves this library to the site over a channel of its own with `member` (a program
    /// hosting the Site Manager: `host::Handle::join_own_site`'s membership): the site's
    /// programs find it (`Library::find`) and use it as the IDN Node's. Keep the channel:
    /// dropping it stops serving.
    pub fn serve(
        self: &Arc<Self>,
        member: Arc<idn_open_protocol::trust::Enrollment>,
    ) -> io::Result<Arc<idn_open_protocol::channel::Channel>> {
        if self.admins.lock_ok().is_none() {
            let m = member.clone();
            self.set_admin_check(
                idn_web::TokenCheck::builder(ADMIN_ENGINE)
                    .membership(move || Some(m.clone()))
                    .build(),
            );
        }
        idn_open_protocol::channel::Channel::start(
            idn_open_protocol::channel::ChannelConfig::new(member),
            self.clone(),
        )
    }

    /// The library's folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// How this host reads a media file's facts (duration, size in pixels, codec, alpha,
    /// sound tracks): each item probed once in the background (again when it changes),
    /// listed in the catalog where IDN Data hasn't said them.
    pub fn set_prober(&self, prober: Prober) {
        *self.prober.lock_ok() = Some(prober);
    }

    /// The machine's name, as the catalog says it.
    pub fn set_name(&self, name: &str) {
        *self.name.lock_ok() = name.to_owned();
    }

    pub(crate) fn saved(&self, ix: &Index) {
        self.index_dirty.store(false, Ordering::Relaxed);
        *self.saved_at.lock_ok() = Instant::now();
        if let Err(e) = ix.save() {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        self.changed.notify_all();
    }

    /// A background change (a hash): told to waiters at once, written at most every
    /// [`SAVE_EVERY`] (and when the work is done, and at the end).
    pub(crate) fn touched(&self, ix: &Index) {
        self.index_dirty.store(true, Ordering::Relaxed);
        if self.saved_at.lock_ok().elapsed() >= SAVE_EVERY {
            self.saved(ix);
        } else {
            self.changed.notify_all();
        }
    }

    /// The prober's facts written, if changed since.
    fn save_facts(&self) {
        if !self.facts_dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let v: serde_json::Map<String, Value> = self
            .facts
            .lock_ok()
            .iter()
            .map(|(k, (sz, mt, f))| (k.clone(), json!({"size": sz, "mtime": mt, "facts": f})))
            .collect();
        if let Err(e) = idn_common::fsutil::write_private(
            &self.dir.join(META_DIR).join(FACTS_FILE),
            Value::Object(v).to_string().as_bytes(),
        ) {
            idn_open_protocol::log::log(&format!("library: saving its facts: {e}"));
        }
    }

    /// The folder looked at again now (a file copied in by hand): whether anything changed.
    pub fn rescan(&self) -> bool {
        // (The folders walked without the index held: a big library or a slow share
        // takes a while, and every request waits on the index.)
        let (dir, roots) = self.index.lock_ok().look_at();
        let Some(look) = index::look(&dir, &roots) else {
            return false;
        };
        let mut ix = self.index.lock_ok();
        let changed = ix.apply(look, true);
        if changed {
            self.saved(&ix);
        }
        changed
    }

    /// The catalog: every item with its lasting id, path and SHA-256 (none until worked
    /// out), title and tags, and what IDN Data found of it (duration, size in pixels,
    /// codec, thumbnail).
    pub fn catalog(&self) -> Catalog {
        // (Files copied in by hand since the last look: listed at once.)
        self.rescan();
        let name = self.name.lock_ok().clone();
        let meta = self.meta();
        let facts = self.facts.lock_ok();
        let ix = self.index.lock_ok();
        // (From the index and the look it just took: the folder isn't walked again.)
        catalog_of(&ix, name, &meta, &facts)
    }

    /// Item `id` as the catalog lists it (without a look at the folder or a whole
    /// catalog made).
    pub fn item(&self, id: &str) -> Option<super::Item> {
        let meta = self.meta();
        let facts = self.facts.lock_ok();
        let ix = self.index.lock_ok();
        entry_item(&ix, ix.get(id)?, &meta, &facts)
    }

    /// IDN Data's facts ([`super::read_meta`]): as last read while their file is the same.
    pub(crate) fn meta(&self) -> Arc<BTreeMap<String, Value>> {
        // (Stamped before it is read: a file replaced meanwhile is only read again.)
        let now = stamp(&self.dir.join(META_DIR).join(META_FILE));
        if let Some((at, m)) = &*self.meta.lock_ok()
            && *at == now
        {
            return m.clone();
        }
        let m = Arc::new(super::read_meta(&self.dir));
        // (A file there but read as empty, maybe unreadable a moment: not kept.)
        if now.is_none() || !m.is_empty() {
            *self.meta.lock_ok() = Some((now, m.clone()));
        }
        m
    }

    /// The prober's facts of items gone for good (removed, or out of the trash) dropped,
    /// in `facts.json` too at its next write (kept for ever).
    fn drop_stale_facts(&self) {
        // (The facts locked before the index, as everywhere.)
        let mut facts = self.facts.lock_ok();
        let ix = self.index.lock_ok();
        let before = facts.len();
        facts.retain(|id, _| ix.known(id));
        if facts.len() != before {
            self.facts_dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Item `id`'s file, if it is in the library now. Its file is looked for on disk at
    /// each call: `None` as soon as the file is gone, before the library's next look
    /// (every [`RESCAN_EVERY`]) tells `removed` on [`changes`](Self::changes), and the
    /// file again once it is back; the item's id stays meanwhile.
    pub fn path_of(&self, id: &str) -> Option<PathBuf> {
        let ix = self.index.lock_ok();
        let p = ix.full(&ix.get(id)?.path)?;
        p.is_file().then_some(p)
    }

    /// The SHA-256 the index has for the file behind a channel file id (`lib:<id>`).
    pub(crate) fn version_of(&self, id: &str) -> Option<String> {
        let ix = self.index.lock_ok();
        ix.get(id.strip_prefix(FILE_PREFIX)?)?.sha256.clone()
    }

    /// Item `id`'s path in the library ("Sunday/Welcome.mp4").
    pub fn rel_path(&self, id: &str) -> Option<String> {
        self.index.lock_ok().get(id).map(|e| e.path.clone())
    }

    /// The id of the item at library path `path` ("Sunday/Welcome.mp4").
    pub fn id_of(&self, path: &str) -> Option<String> {
        self.index.lock_ok().by_path(path).map(|e| e.id.clone())
    }

    /// Changes after place `since`, waiting up to `wait` for one: (changes, next place,
    /// whether some were no longer kept).
    pub fn changes(&self, since: u64, wait: Duration) -> (Vec<index::Change>, u64, bool) {
        let end = Instant::now() + wait.min(CHANGES_WAIT);
        let mut ix = self.index.lock_ok();
        // (A place past the newest is answered at once: `missed`.)
        while ix.seq() == since {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || self.stop.load(Ordering::Relaxed) {
                break;
            }
            ix = self
                .changed
                .wait_timeout(ix, left.min(Duration::from_secs(1)))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        ix.changes(since)
    }

    /// The library's size, the disk's free and total bytes, and its settings.
    pub fn space(&self) -> Value {
        let (free, total) = idn_open_protocol::diag::free_space(&self.dir).unwrap_or((0, 0));
        let ix = self.index.lock_ok();
        json!({"library_bytes": ix.bytes(), "free_bytes": free, "total_bytes": total,
            "items": ix.items().count(), "trash": ix.trash().len(),
            "trash_days": ix.trash_days(), "keep_free": KEEP_FREE,
            "previews": ix.previews().to_json(), "sync_max_mb": ix.sync_max_mb(),
            "sync": self.sync.space(&ix)})
    }

    /// Whether `size` more bytes fit (leaving [`KEEP_FREE`]).
    fn fits(&self, size: u64) -> Result<(), String> {
        let (free, _) = idn_open_protocol::diag::free_space(&self.dir).unwrap_or((u64::MAX, 0));
        // (Uploads already taken and still to come count: each alone would fit.)
        let coming: u64 = self
            .uploads
            .lock_ok()
            .values()
            .filter(|u| matches!(u.state, "waiting" | "receiving" | "cut"))
            .map(|u| u.size.saturating_sub(u.done.load(Ordering::Relaxed)))
            .sum();
        let size = size.saturating_add(coming);
        if free < size.saturating_add(KEEP_FREE) {
            return Err(format!(
                "no room: {} MB free on the library's disk, {} MB needed (and {} GB kept free)",
                free / 1_000_000,
                size / 1_000_000,
                KEEP_FREE / 1_000_000_000
            ));
        }
        Ok(())
    }

    /// A file on the library's machine taken into the library (a host's media moved over,
    /// imported shows): copied (or moved) into `folder` under its name ("NAME (2)" when
    /// taken), its SHA-256 kept. One already there with the same SHA-256: that item, and
    /// nothing copied or moved.
    pub fn import(&self, path: &Path, folder: &str, copy: bool) -> io::Result<Entry> {
        use idn_common::err::invalid_input as bad;
        let name = safe_file_name(&path.file_name().unwrap_or_default().to_string_lossy())
            .ok_or_else(|| bad("not a file name the library takes"))?;
        let folder = safe_folder(folder).ok_or_else(|| bad(FOLDER_RULE))?;
        let sha = index::sha256_of(path, 0)?;
        if let Some(e) = self.index.lock_ok().by_sha(&sha).cloned() {
            return Ok(e);
        }
        let size = std::fs::metadata(path)?.len();
        self.fits(size).map_err(io::Error::other)?;
        let into = self.dir.join(&folder);
        std::fs::create_dir_all(&into)?;
        // Moved (or copied: kept, or another disk) into the incoming folder first,
        // outside the lock; put in its place under it (two files of one name at once:
        // "NAME (2)", not one over the other).
        let tmp = self.dir.join(META_DIR).join(INCOMING_DIR).join(format!(
            "import-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        std::fs::create_dir_all(tmp.parent().unwrap_or(&self.dir))?;
        let moved = !copy && std::fs::rename(path, &tmp).is_ok();
        if !moved && let Err(e) = std::fs::copy(path, &tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        let mut ix = self.index.lock_ok();
        let to = index::free_place(&into, &name);
        if let Err(e) = std::fs::rename(&tmp, &to) {
            // (Moved: put back where it was; copied: the copy goes.)
            if moved {
                let _ = std::fs::rename(&tmp, path);
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
            return Err(e);
        }
        // A move across disks: the original goes once the copy is in its place.
        if !copy && !moved {
            let _ = std::fs::remove_file(path);
        }
        let rel = index::rel(&self.dir, &to).ok_or_else(|| bad("outside the library"))?;
        let e = ix.add(&rel, sha)?;
        self.saved(&ix);
        Ok(e)
    }

    /// Deletes item `id` (`by`: who, for the trash): refused while held in use, unless
    /// `confirm` types back its name or id. The holders overridden.
    pub fn delete(&self, id: &str, by: &str, confirm: Option<&str>) -> Result<Vec<String>, String> {
        self.delete_rev(id, by, confirm, crate::merge::Rev::default())
    }

    /// [`delete`](Self::delete) made against revision `seen` of the item: refused with
    /// [`index::changed_elsewhere`] when it changed since (unless `seen` overwrites).
    pub fn delete_rev(
        &self,
        id: &str,
        by: &str,
        confirm: Option<&str>,
        seen: crate::merge::Rev,
    ) -> Result<Vec<String>, String> {
        // (The facts before the index, as everywhere: for the refusal's item.)
        let held = seen.checks().then(|| (self.meta(), self.facts.lock_ok()));
        let mut ix = self.index.lock_ok();
        if let Some((meta, facts)) = &held {
            crate::merge::check_rev(&ix, id, seen, meta, facts)?;
        }
        let r = match confirm {
            Some(c) => ix.delete_in_use(id, by, c),
            None => ix.delete(id, by).map(|()| Vec::new()),
        };
        if r.is_ok() {
            self.saved(&ix);
        }
        r
    }

    /// Gives item `id` a title (empty: its file's name) and tags. The item now.
    pub fn set_info(&self, id: &str, title: &str, tags: &[String]) -> Result<super::Item, String> {
        self.set_info_rev(id, title, tags, crate::merge::Rev::default())
    }

    /// [`set_info`](Self::set_info) made against revision `seen` of the item: refused with
    /// [`index::changed_elsewhere`] when it changed since (unless `seen` overwrites: what
    /// it replaces is kept then, [`LibraryServer::replaced`]).
    pub fn set_info_rev(
        &self,
        id: &str,
        title: &str,
        tags: &[String],
        seen: crate::merge::Rev,
    ) -> Result<super::Item, String> {
        self.set_info_by(id, title, tags, seen, "")
    }

    /// [`set_info_rev`](Self::set_info_rev) by `by` (as a version it replaces says).
    pub(crate) fn set_info_by(
        &self,
        id: &str,
        title: &str,
        tags: &[String],
        seen: crate::merge::Rev,
        by: &str,
    ) -> Result<super::Item, String> {
        {
            let held = seen.checks().then(|| (self.meta(), self.facts.lock_ok()));
            let mut ix = self.index.lock_ok();
            if let Some((meta, facts)) = &held {
                crate::merge::check_rev(&ix, id, seen, meta, facts)?;
            }
            let kept = ix.keep_overwritten(id, seen, by);
            let r = ix.set_info(id, title, tags);
            ix.settle_kept(kept);
            r?;
            self.saved(&ix);
        }
        self.item(id).ok_or_else(|| "no such item".into())
    }

    /// Moves item `id` into `folder` ("" the top), its id kept: refused while held in use
    /// unless `confirm` types back its name or id. Its entry now.
    pub fn move_item(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
    ) -> Result<Entry, String> {
        self.move_item_rev(id, folder, confirm, crate::merge::Rev::default())
    }

    /// [`move_item`](Self::move_item) made against revision `seen` of the item: refused
    /// with [`index::changed_elsewhere`] when it changed since (unless `seen` overwrites:
    /// what it replaces is kept then, [`LibraryServer::replaced`]).
    pub fn move_item_rev(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
        seen: crate::merge::Rev,
    ) -> Result<Entry, String> {
        self.move_item_by(id, folder, confirm, seen, "")
    }

    /// [`move_item_rev`](Self::move_item_rev) by `by` (as a version it replaces says).
    pub(crate) fn move_item_by(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
        seen: crate::merge::Rev,
        by: &str,
    ) -> Result<Entry, String> {
        let held = seen.checks().then(|| (self.meta(), self.facts.lock_ok()));
        let mut ix = self.index.lock_ok();
        if let Some((meta, facts)) = &held {
            crate::merge::check_rev(&ix, id, seen, meta, facts)?;
        }
        let kept = ix.keep_overwritten(id, seen, by);
        let r = ix.move_to(id, folder, confirm);
        ix.settle_kept(kept);
        let e = r?;
        self.saved(&ix);
        Ok(e)
    }

    /// A request from a program on the library's machine (IDN Data, through the IDN
    /// Node's `library` request, idn-node.md §N.26), `{"op", …}`:
    /// - `rescan`: the folder looked at now → `{"changed"}`;
    /// - `set` `{id, title, tags, rev?, overwrite?}` → the item;
    /// - `move` `{id, folder, confirm?, rev?, overwrite?}` → `{"id", "path"}`;
    /// - `delete` `{id, by, confirm?, reason?, rev?, overwrite?}` → `{"overridden"}` (into
    ///   the trash);
    /// - `import` `{path, folder}`: a file the program put in [`UPLOADS_DIR`], moved into
    ///   the library (the item already there when it has the same SHA-256) → `{"id",
    ///   "path"}`;
    /// - `previews` `{on?, height?, kbps?}`: the preview copies' settings changed (none
    ///   given: as they are) → `{"on", "height", "kbps"}`;
    /// - `sync_max_mb` `{mb?}`: the sync's size limit changed (none given: as it is) →
    ///   `{"sync_max_mb"}`.
    ///
    /// (`rev`: the item's revision the change was made against, refused with
    /// [`index::changed_elsewhere`] when it changed since, unless `overwrite`.)
    pub fn local(&self, v: &Value) -> Result<Value, String> {
        let s = |k: &str| v[k].as_str().unwrap_or("");
        match s("op") {
            "rescan" => Ok(json!({"changed": self.rescan()})),
            "set" => self
                .set_info_by(
                    s("id"),
                    s("title"),
                    &tags_of(v),
                    crate::merge::Rev::of(v),
                    &Caller::local(v).label(),
                )
                .map(|i| i.to_json()),
            "move" => self
                .move_item_by(
                    s("id"),
                    s("folder"),
                    v["confirm"].as_str(),
                    crate::merge::Rev::of(v),
                    &Caller::local(v).label(),
                )
                .map(|e| json!({"id": e.id, "path": e.path})),
            "delete" => {
                let (id, by) = (s("id"), s("by"));
                let seen = crate::merge::Rev::of(v);
                self.delete_rev(id, by, v["confirm"].as_str(), seen).map(|held| {
                    if !held.is_empty() {
                        idn_open_protocol::log::log(&format!(
                            "library: {by} deleted {id}, held in use by {}: {}",
                            held.join(", "),
                            v["reason"].as_str().unwrap_or("(no reason given)")
                        ));
                    }
                    json!({ "overridden": held })
                })
            }
            "previews" => self.set_previews(v),
            "sync_max_mb" => {
                if let Some(mb) = sync_max_of(&v["mb"])? {
                    self.set_sync_max_mb(mb)?;
                }
                Ok(json!({"sync_max_mb": self.index.lock_ok().sync_max_mb()}))
            }
            "import" => {
                // (Only a file in the uploads folder: the keeper may run as another user,
                // and would otherwise move any file it can read into the library.)
                let up = self.dir.join(META_DIR).join(UPLOADS_DIR);
                let path = Path::new(s("path"));
                let inside = path
                    .canonicalize()
                    .ok()
                    .zip(up.canonicalize().ok())
                    .is_some_and(|(p, u)| p.starts_with(&u) && p.is_file());
                if !inside {
                    return Err(format!("path: a file in {}", up.display()));
                }
                self.import(path, s("folder"), false)
                    .map(|e| json!({"id": e.id, "path": e.path}))
                    .map_err(|e| e.to_string())
            }
            other => self
                .extended(&Caller::local(v), &format!("idn.library.{other}"), v)
                .unwrap_or_else(|| {
                    Err(format!(
                        "op {other:?}: rescan, set, move, delete, import, previews, sync_max_mb or a library request's name (sets, merge…)"
                    ))
                }),
        }
    }

    /// Who request `v` from machine `from` comes from: its site token's user and role
    /// (`control`: admin; read-only: viewer), else an operator.
    pub(crate) fn caller(&self, from: &Peer, v: &Value) -> Caller {
        let mut who = Caller {
            machine: from.name.clone(),
            user: String::new(),
            role: "operator".into(),
        };
        let check = self.admins.lock_ok().clone();
        if let (Some(check), Some(tok)) = (check, v["token"].as_str())
            && let Ok(c) = check.check(tok)
        {
            use idn_open_protocol::trust::token::Scope;
            who.user = c.sub;
            who.role = match c.scope {
                Scope::Control => "admin",
                Scope::Read => "viewer",
                _ => "operator",
            }
            .into();
        }
        who
    }

    /// The library's requests beyond the items' own: sets ([`crate::sets`]), duplicates
    /// and merges ([`crate::merge`]), kinds, attachments, programs' data and fonts
    /// ([`crate::filekinds`]). `None`: not one of those.
    pub(crate) fn extended(
        &self,
        who: &Caller,
        kind: &str,
        v: &Value,
    ) -> Option<Result<Value, String>> {
        crate::sets::request(self, who, kind, v)
            .or_else(|| crate::merge::request(self, who, kind, v))
            .or_else(|| crate::filekinds::request(self, who, kind, v))
    }

    /// The items `holder` holds in use, by id (read only).
    pub fn marked(&self, holder: &str) -> Vec<String> {
        self.index.lock_ok().marked_by(holder)
    }

    /// The marks of `holder` changed (`set` replaces all of them).
    pub fn marks(&self, holder: &str, how: &str, ids: &[String]) -> Result<usize, String> {
        if holder.trim().is_empty() || holder.len() > super::index::MAX_HOLDER_NAME {
            return Err(format!(
                "holder: a name of up to {} characters",
                super::index::MAX_HOLDER_NAME
            ));
        }
        let mut ix = self.index.lock_ok();
        let n = ix.mark(holder.trim(), how, ids)?;
        self.saved(&ix);
        Ok(n)
    }

    /// Indexes the folder `path` (a NAS share) in place as `name` (read-only; its items
    /// `@NAME/…`), looked at at once.
    pub fn add_root(&self, name: &str, path: &Path) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        ix.add_root(name, path)?;
        ix.rescan();
        self.saved(&ix);
        Ok(())
    }

    /// Stops indexing folder `name` (its files untouched).
    pub fn remove_root(&self, name: &str) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        ix.remove_root(name)?;
        self.saved(&ix);
        Ok(())
    }

    /// Indexed folder `name`'s switches, those `v` gives: `"write"` (the library may move,
    /// delete, merge and upload there), `"all_files"` (every file an item, not only
    /// media), `"shared_index"` (its part of the index kept on the share itself, for every
    /// server indexing it: [`Index::set_shared_index`]).
    pub fn set_share(&self, name: &str, v: &Value) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        if !ix.roots().contains_key(name) {
            return Err("no such indexed folder".into());
        }
        if let Some(on) = v["shared_index"].as_bool() {
            ix.set_shared_index(name, on)?;
        }
        if ix.set_share(name, v["write"].as_bool(), v["all_files"].as_bool())? {
            ix.rescan();
        }
        self.saved(&ix);
        Ok(())
    }

    /// The folders indexed in place: `{"roots": {name: path}, "shares": {name: {"path",
    /// "write", "all_files", "shared_index"}}}`.
    pub fn roots(&self) -> Value {
        let ix = self.index.lock_ok();
        let roots: serde_json::Map<String, Value> = ix
            .roots()
            .iter()
            .map(|(n, r)| (n.clone(), json!(r.path.to_string_lossy())))
            .collect();
        let shares: serde_json::Map<String, Value> = ix
            .roots()
            .iter()
            .map(|(n, r)| (n.clone(), r.to_json()))
            .collect();
        json!({ "roots": roots, "shares": shares })
    }

    /// The trash, newest first.
    pub fn trash(&self) -> Value {
        let ix = self.index.lock_ok();
        json!({"trash_days": ix.trash_days(), "items": ix.trash().iter().map(|t| json!({
            "id": t.entry.id, "path": t.entry.path, "size": t.entry.size,
            "sha256": t.entry.sha256, "at": t.at, "by": t.by,
            // (A copy merged into another: its own holders then, not the kept item's
            // through its old id; `merged` tells a program to ask "new" or "unmerge".)
            "holders": t.merged.as_ref().map_or_else(|| json!(ix.holders(&t.entry.id)),
                |m| m["holders"].clone()),
            "merged": t.merged.as_ref().map(|m| m["into"].clone()),
        })).collect::<Vec<_>>()})
    }

    /// Puts item `id` back from the trash (a copy merged into another needs
    /// [`restore_as`](Self::restore_as)).
    pub fn restore(&self, id: &str) -> Result<Entry, String> {
        self.restore_as(id, None)
    }

    /// Puts item `id` back from the trash. A copy merged into another ([`crate::merge`])
    /// comes back as `how` says: `"new"` (a new item with a new id; its old id stays the
    /// kept item's) or `"unmerge"` (its old id back, with its places in sets and its
    /// holders' marks); without one it is refused, asking which.
    pub fn restore_as(&self, id: &str, how: Option<&str>) -> Result<Entry, String> {
        let mut ix = self.index.lock_ok();
        let e = ix.restore_as(id, how)?;
        self.saved(&ix);
        Ok(e)
    }

    /// How long deleted items stay in the trash (1–365 days).
    pub fn set_trash_days(&self, days: u64) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        ix.set_trash_days(days)?;
        self.saved(&ix);
        Ok(())
    }

    /// Changes the preview copies' settings (`{"on"?, "height"?, "kbps"?}`; IDN Data makes
    /// the copies, [`crate::proxy`]): the settings now.
    pub fn set_previews(&self, v: &Value) -> Result<Value, String> {
        let mut ix = self.index.lock_ok();
        ix.set_previews(v)?;
        self.saved(&ix);
        Ok(ix.previews().to_json())
    }

    /// The sync's size limit in MB (0: none, else 1 to [`index::SYNC_MAX_MB_MOST`]): a file
    /// bigger than this isn't copied here or sent from here on its own ([`crate::sync`]).
    pub fn set_sync_max_mb(&self, mb: u64) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        ix.set_sync_max_mb(mb)?;
        self.saved(&ix);
        Ok(())
    }

    /// An upload offered by machine `from`: its token, once the name, folder and size are
    /// good and it fits.
    fn upload_offer(&self, from: &Peer, v: &Value) -> Result<Value, String> {
        let name = safe_file_name(v["name"].as_str().unwrap_or(""))
            .ok_or("name: a file name the library takes (not hidden, not a temp file)")?;
        // (The library's own folder, or an indexed folder with its write switch on.)
        let (_, folder) = self
            .index
            .lock_ok()
            .folder_place(v["folder"].as_str().unwrap_or(""))?;
        let size = v["size"].as_u64().ok_or("size: the file's bytes")?;
        // (Before the room is counted: those ended don't count.)
        self.end_old_uploads(Instant::now());
        // The same file again from the same machine after a cut (its program started the
        // upload anew): that upload, going on after what arrived (its room counted).
        {
            let mut ups = self.uploads.lock_ok();
            if let Some((token, u)) = ups.iter_mut().find(|(_, u)| {
                u.state == "cut"
                    && u.from == from.fingerprint
                    && u.folder == folder
                    && u.name == name
                    && u.size == size
            }) {
                (u.state, u.active) = ("waiting", Instant::now());
                u.error.clear();
                return Ok(json!({"token": token, "file_id": format!("{UPLOAD_PREFIX}{token}")}));
            }
        }
        self.fits(size)?;
        let token = idn_common::hex::hex(&idn_open_protocol::random::secure_random::<12>());
        let mut ups = self.uploads.lock_ok();
        if ups.len() >= 256 {
            return Err("too many uploads at once".into());
        }
        ups.insert(
            token.clone(),
            Upload {
                from: from.fingerprint.clone(),
                folder,
                name,
                size,
                state: "waiting",
                done: Arc::default(),
                item: None,
                existing: false,
                error: String::new(),
                at: Instant::now(),
                seen: 0,
                active: Instant::now(),
                pushes: 0,
                latest: Arc::default(),
            },
        );
        Ok(json!({"token": token, "file_id": format!("{UPLOAD_PREFIX}{token}")}))
    }

    /// Uploads ended, their partial files with them: one still to come (or arriving)
    /// after [`UPLOAD_IDLE`] without a byte, any other a day old. One whose bytes keep
    /// coming stays, however long it takes.
    fn end_old_uploads(&self, now: Instant) {
        self.uploads.lock_ok().retain(|token, u| {
            let keep = if matches!(u.state, "waiting" | "receiving" | "cut") {
                let done = u.done.load(Ordering::Relaxed);
                if done != u.seen {
                    (u.seen, u.active) = (done, now);
                }
                now.saturating_duration_since(u.active) < UPLOAD_IDLE
            } else {
                now.saturating_duration_since(u.at) < Duration::from_secs(24 * 3600)
            };
            if !keep {
                self.remove_incoming(token);
            }
            keep
        });
    }

    fn upload_state(&self, token: &str) -> Result<Value, String> {
        let ups = self.uploads.lock_ok();
        let u = ups.get(token).ok_or("no such upload")?;
        Ok(
            json!({"state": u.state, "done": u.done.load(Ordering::Relaxed), "total": u.size,
            "item": u.item, "existing": u.existing, "error": u.error}),
        )
    }

    fn incoming(&self, token: &str) -> PathBuf {
        self.dir.join(META_DIR).join(INCOMING_DIR).join(token)
    }

    /// An upload's files in the incoming folder (whole, partial, its version) removed.
    fn remove_incoming(&self, token: &str) {
        let f = self.incoming(token);
        for ext in ["", ".part", ".part.version"] {
            let mut p = f.clone().into_os_string();
            p.push(ext);
            let _ = std::fs::remove_file(PathBuf::from(p));
        }
    }

    /// An upload arrived whole, its SHA-256 `sha` (checked by the channel as it arrived:
    /// not read again): taken in (or the same file found already there).
    fn upload_arrived(&self, token: &str, sha: &str) -> Result<(String, bool), String> {
        let u = self
            .uploads
            .lock_ok()
            .get(token)
            .cloned()
            .ok_or("no such upload")?;
        let file = self.incoming(token);
        let sha = sha.to_ascii_lowercase();
        // Placed under the lock: two uploads of one name at once get "NAME (2)", not one
        // file over the other. (An indexed folder's write switch turned off since the
        // offer: refused.)
        let mut ix = self.index.lock_ok();
        if let Some(e) = ix.by_sha(&sha).cloned() {
            let _ = std::fs::remove_file(&file);
            return Ok((e.id, true));
        }
        let (into, folder) = ix.folder_place(&u.folder)?;
        std::fs::create_dir_all(&into).map_err(|e| e.to_string())?;
        let to = index::free_place(&into, &u.name);
        crate::merge::move_file(&file, &to).map_err(|e| e.to_string())?;
        let rel = index::in_folder(&folder, &to);
        let e = ix.add(&rel, sha).map_err(|e| e.to_string())?;
        self.saved(&ix);
        Ok((e.id, false))
    }

    /// What checks the site token a request that changes the folders or the settings
    /// carries (`"token"`; §E.12.11): a token for the IDN Node engine (`node`) with
    /// `control`, which a Site Manager gives its administrators only. The IDN Node gives
    /// its own check; [`serve`](Self::serve) one from its membership. Without one such
    /// changes are refused over the site (this program's own calls are not asked).
    pub fn set_admin_check(&self, check: Arc<idn_web::TokenCheck>) {
        *self.admins.lock_ok() = Some(check);
    }

    /// Whether the request `v` may do what it asks of the folders or settings: listing is
    /// open; a change needs an administrator's token.
    fn admin_for(&self, v: &Value) -> Result<(), String> {
        if !(v["add"].is_string()
            || v["remove"].is_string()
            || v["share"].is_string()
            || !v["trash_days"].is_null()
            || !v["previews"].is_null()
            || !v["sync_max_mb"].is_null())
        {
            return Ok(());
        }
        self.admin_token(v)
    }

    /// Whether request `v` carries an administrator's site token.
    fn admin_token(&self, v: &Value) -> Result<(), String> {
        const WHO: &str = "only the site's administrators change the library's folders and \
                           settings";
        let Some(check) = self.admins.lock_ok().clone() else {
            return Err(WHO.into());
        };
        let Some(tok) = v["token"].as_str() else {
            return Err(format!(
                "{WHO}: send a site token for `{}` with `control`",
                check.engine()
            ));
        };
        match check.check(tok) {
            Ok(c) if c.scope == idn_open_protocol::trust::token::Scope::Control => Ok(()),
            Ok(_) => Err(format!("{WHO}: the token doesn't allow `control`")),
            Err(e) => Err(format!("{WHO}: {e}")),
        }
    }

    /// One of the library's requests (§E.12.11): `None` when it isn't one this answers
    /// (the IDN Node's own: thumbnails, links, downloads).
    pub fn request(&self, from: &Peer, kind: &str, payload: &[u8]) -> Option<Reply> {
        let v: Value = serde_json::from_slice(payload).unwrap_or(Value::Null);
        let text = || String::from_utf8_lossy(payload).trim().to_owned();
        let ids = |v: &Value| -> Vec<String> {
            v["ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        };
        let r: Result<Value, String> = match kind {
            kinds::HELLO => {
                let ix = self.index.lock_ok();
                Ok(
                    json!({"name": *self.name.lock_ok(), "items": ix.items().count(),
                    "version": ix.seq(), "v": 2}),
                )
            }
            kinds::CATALOG => {
                let mut c = self.catalog();
                // (`kinds`: only items of those kinds.)
                if let Some(k) = v["kinds"].as_array() {
                    c.items
                        .retain(|i| k.iter().any(|x| x.as_str() == Some(i.kind.as_str())));
                }
                return Some(Reply::Ok(c.to_json_text()));
            }
            kinds::ITEM => {
                let id = v["id"].as_str().map_or_else(text, str::to_owned);
                self.item_json(&id).ok_or_else(|| "no such item".to_owned())
            }
            kinds::RECORDING => self.recording(v["id"].as_str().unwrap_or("")),
            kinds::CHANGES => {
                let (ch, next, missed) = self.changes(
                    v["since"].as_u64().unwrap_or(0),
                    Duration::from_secs(v["wait_s"].as_u64().unwrap_or(0)),
                );
                // (`kinds`: only events of items of those kinds, and every event that
                // isn't about an item here now: a removal, a set.)
                let only: Option<Vec<&str>> = v["kinds"]
                    .as_array()
                    .map(|k| k.iter().filter_map(Value::as_str).collect());
                let who = self.caller(from, &v);
                let ix = self.index.lock_ok();
                let events: Vec<Value> = ch
                    .iter()
                    // (A set's changes only to those who may see it.)
                    .filter(|c| c.kind != "set_changed" || ix.may_see_set(&who, &c.id))
                    .filter(|c| {
                        only.as_ref().is_none_or(|k| {
                            ix.items
                                .get(&c.id)
                                .is_none_or(|e| k.contains(&e.kind.as_str()))
                        })
                    })
                    .map(event_json)
                    .collect();
                Ok(json!({"next": next, "missed": missed, "events": events}))
            }
            kinds::UPLOAD => self.upload_offer(from, &v),
            kinds::UPLOAD_STATE => {
                self.upload_state(&v["token"].as_str().map_or_else(text, str::to_owned))
            }
            kinds::DELETE => {
                let id = v["id"].as_str().unwrap_or("");
                let who = format!("{} ({})", from.name, v["by"].as_str().unwrap_or("?"));
                let seen = crate::merge::Rev::of(&v);
                self.delete_rev(id, &who, v["confirm"].as_str(), seen)
                    .map(|held| {
                        if !held.is_empty() {
                            idn_open_protocol::log::log(&format!(
                                "library: {who} deleted {id}, held in use by {}: {}",
                                held.join(", "),
                                v["reason"].as_str().unwrap_or("(no reason given)")
                            ));
                        }
                        json!({"ok": true, "overridden": held})
                    })
            }
            kinds::SET => self
                .set_info_by(
                    v["id"].as_str().unwrap_or(""),
                    v["title"].as_str().unwrap_or(""),
                    &tags_of(&v),
                    crate::merge::Rev::of(&v),
                    &self.caller(from, &v).label(),
                )
                .map(|i| i.to_json()),
            kinds::MOVE => self
                .move_item_by(
                    v["id"].as_str().unwrap_or(""),
                    v["folder"].as_str().unwrap_or(""),
                    v["confirm"].as_str(),
                    crate::merge::Rev::of(&v),
                    &self.caller(from, &v).label(),
                )
                .map(|e| json!({"id": e.id, "path": e.path})),
            kinds::TRASH => Ok(self.trash()),
            // (`as`: how a copy merged into another comes back, `new` or `unmerge`.)
            kinds::RESTORE => self
                .restore_as(v["id"].as_str().unwrap_or(""), v["as"].as_str())
                .map(|e| json!({"id": e.id, "path": e.path})),
            // (`how: "list"`: read only, the ids too.)
            kinds::MARKS if v["how"] == "list" => {
                let ids = self.marked(v["holder"].as_str().unwrap_or("").trim());
                Ok(json!({"count": ids.len(), "ids": ids}))
            }
            kinds::MARKS => self
                .marks(
                    v["holder"].as_str().unwrap_or(""),
                    v["how"].as_str().unwrap_or(""),
                    &ids(&v),
                )
                .map(|n| json!({"count": n})),
            kinds::SPACE => Ok(self.space()),
            // Adding or removing an indexed folder, or the trash's days: the site's
            // administrators only (a folder indexed is served to the whole site), by the
            // site token the request carries.
            kinds::ROOTS => self.admin_for(&v).and_then(|()| {
                let r = match (v["add"].as_str(), v["remove"].as_str()) {
                    (Some(name), _) => {
                        self.add_root(name, Path::new(v["path"].as_str().unwrap_or("")))
                    }
                    (None, Some(name)) => self.remove_root(name),
                    _ => match v["share"].as_str() {
                        Some(name) => self.set_share(name, &v),
                        None => Ok(()),
                    },
                };
                r.map(|()| self.roots())
            }),
            kinds::SYNC => self.sync_request(&v),
            // (`place` false: none yet; one given by the site's cloud remote comes within a
            // minute of this first ask: ask again then.)
            kinds::SYNC_PLACE => self
                .sync
                .in_place()
                .map(|s| json!({ "sets": s, "place": self.sync.has_place() }))
                .map_err(|e| e.to_string()),
            kinds::PINS | kinds::FETCH => {
                let who = self.caller(from, &v);
                if who.role == "viewer" {
                    Err("a viewer doesn't change what is kept here".into())
                } else if kind == kinds::FETCH {
                    let n = self.sync.fetch(&self.index.lock_ok(), &ids(&v));
                    Ok(json!({ "fetching": n }))
                } else {
                    let sets = ids(&json!({"ids": v["sets"]}));
                    self.sync
                        .pins(
                            &self.index.lock_ok(),
                            v["holder"].as_str().unwrap_or(""),
                            v["how"].as_str().unwrap_or(""),
                            &ids(&v),
                            &sets,
                        )
                        .map(|n| json!({ "count": n }))
                }
            }
            kinds::CHOOSE => {
                let who = self.caller(from, &v);
                let id = v["id"].as_str().unwrap_or("");
                if who.role == "viewer" {
                    Err("a viewer doesn't change items".into())
                } else {
                    let theirs = match v["take"].as_str() {
                        Some("theirs") => Ok(true),
                        Some("mine") => Ok(false),
                        _ => Err("take: theirs or mine".to_owned()),
                    };
                    theirs
                        .and_then(|t| {
                            let mut ix = self.index.lock_ok();
                            self.sync.choose(&mut ix, id, t)?;
                            self.saved(&ix);
                            self.sync.save_state();
                            Ok(())
                        })
                        .and_then(|()| self.item_json(id).ok_or_else(|| "no such item".into()))
                }
            }
            kinds::SETTINGS => self
                .admin_for(&v)
                // (All checked before any is changed: the trash's days by being set first.)
                .and_then(|()| {
                    let now = self.index.lock_ok().previews();
                    now.with(&v["previews"]).map(drop)
                })
                .and_then(|()| sync_max_of(&v["sync_max_mb"]))
                .and_then(|mb| {
                    if let Some(d) = v["trash_days"].as_u64() {
                        self.set_trash_days(d)?;
                    }
                    mb.map_or(Ok(()), |mb| self.set_sync_max_mb(mb))
                })
                .and_then(|()| match &v["previews"] {
                    Value::Null => Ok(()),
                    p => self.set_previews(p).map(drop),
                })
                .map(|()| self.space()),
            _ => {
                let who = self.caller(from, &v);
                self.extended(&who, kind, &v)?
            }
        };
        Some(match r {
            Ok(v) => Reply::Ok(v.to_string().into_bytes()),
            Err(e) => Reply::Error(e),
        })
    }

    /// Item `id` as answered: its sync state too (`fetching`, `failed` with `why`,
    /// `needs_choice`), when it has one.
    fn item_json(&self, id: &str) -> Option<Value> {
        let i = self.item(id)?;
        let mut j = i.to_json();
        if let Some(st) = self.sync.item_state(&i.id) {
            j["state"] = st["state"].clone();
            if !st["why"].is_null() {
                j["why"] = st["why"].clone();
            }
        }
        Some(j)
    }

    /// The sync's request ([`kinds::SYNC`]): its state, a set synced or not, its options
    /// (those changes by administrators).
    fn sync_request(&self, v: &Value) -> Result<Value, String> {
        let options = !v["name"].is_null()
            || !v["index_in_hours"].is_null()
            || !v["folder"].is_null()
            || !v["on_demand"].is_null();
        if v["set"].is_string() || options {
            self.admin_token(v)?;
        }
        if let Some(set) = v["set"].as_str() {
            let mode = match v["mode"].as_str() {
                Some("off") => None,
                Some(m) => {
                    Some(crate::sync::Mode::of(m).ok_or("mode: both, publish, take or off")?)
                }
                None => Some(crate::sync::Mode::Both),
            };
            self.sync.link(&self.index.lock_ok(), set, mode)?;
        }
        if options {
            self.sync.set_options(
                v["name"].as_str(),
                v["index_in_hours"].as_bool(),
                v["folder"].as_str(),
                v["on_demand"].as_bool(),
            )?;
        }
        Ok(self.sync.status())
    }

    /// The place this library syncs its chosen sets through (a cloud remote; `None`: the
    /// folder its settings name, if any).
    pub fn set_sync_place(&self, place: Option<Arc<dyn crate::sync::Place>>) {
        self.sync.set_place(place);
    }

    /// Whether this library syncs any set through a place it is given: some set synced
    /// (or the place's sets asked for lately, to choose one to take), and no folder named
    /// in its own sync settings (that folder is used then, and a place given would take
    /// its place).
    pub fn syncs_anything(&self) -> bool {
        let st = self.sync.status();
        (st["sets"].as_array().is_some_and(|s| !s.is_empty()) || self.sync.looking())
            && st["folder"].as_str().unwrap_or("").is_empty()
    }

    /// The file behind a channel file id (`lib:<id>`), if it is an item now: a fetch of it,
    /// its last use kept ([`note_used`](Self::note_used)).
    pub fn file(&self, id: &str) -> Option<PathBuf> {
        let id = id.strip_prefix(FILE_PREFIX)?;
        // A recording's file: `lib:<id>/<its path in the recording>`.
        if let Some((item, rel)) = id.split_once('/') {
            let path = self.recording_file(item, rel).ok()?;
            self.note_used(item);
            return Some(path);
        }
        let path = self.path_of(id)?;
        self.note_used(id);
        Some(path)
    }

    /// Recording `id` ([`crate::recording`]) as [`kinds::RECORDING`] answers it: `{"id",
    /// "path", "recording", "files": [{"file", "bytes"}]}`, its facts in full (the
    /// catalog's item's and its `markers`) and its files by their path in it.
    pub fn recording(&self, id: &str) -> Result<Value, String> {
        let dir = self.recording_dir(id)?;
        let it = self.item(id).ok_or("no such item")?;
        let files: Vec<Value> = crate::recording::files(&dir)
            .into_iter()
            .map(|(f, b)| json!({"file": f, "bytes": b}))
            .collect();
        let facts = crate::recording::facts(&dir);
        Ok(json!({"id": it.id, "path": it.path, "recording": facts, "files": files}))
    }

    /// File `file` of recording `id` (its path in the recording, as
    /// [`recording`](Self::recording) lists it): never one outside its folder.
    pub fn recording_file(&self, id: &str, file: &str) -> Result<PathBuf, String> {
        let dir = self.recording_dir(id)?;
        crate::recording::file_in(&dir, file)
            .ok_or_else(|| format!("no file {file:?} in the recording"))
    }

    /// Recording `id`'s folder.
    pub fn recording_dir(&self, id: &str) -> Result<PathBuf, String> {
        let ix = self.index.lock_ok();
        let e = ix.get(id).ok_or("no such item")?;
        if e.kind != crate::recording::KIND {
            return Err("not a recording".into());
        }
        ix.full(&e.path)
            .filter(|d| d.is_dir())
            .ok_or_else(|| "the recording's folder isn't there now".into())
    }

    /// Item `id` used now (fetched, or a link made to play it): kept as its last use
    /// ([`Entry::used`], in `duplicates` and the catalog), written only once the one kept
    /// is [`USED_EVERY`] old. Not a change to the item: its `rev` stays, nothing on the
    /// feed.
    pub fn note_used(&self, id: &str) {
        let now = idn_common::epoch::secs();
        let mut ix = self.index.lock_ok();
        let id = ix.resolve(id).to_owned();
        let Some(e) = ix.items.get_mut(&id) else {
            return;
        };
        if now.saturating_sub(e.used) < USED_EVERY.as_secs() {
            return;
        }
        e.used = now;
        // (Written with the background's changes, at most every few seconds.)
        self.touched(&ix);
    }

    /// An upload's file offered by `from` (`upload:<token>`): where it is received.
    pub fn on_push(&self, from: &Peer, offer: &FileInfo) -> Option<Box<dyn FileSink>> {
        let token = offer.id.strip_prefix(UPLOAD_PREFIX)?;
        let mut ups = self.uploads.lock_ok();
        let u = ups.get_mut(token)?;
        if u.from != from.fingerprint || u.size != offer.size || u.state == "done" {
            return None;
        }
        let path = self.incoming(token);
        let _ = std::fs::create_dir_all(path.parent()?);
        u.state = "receiving";
        u.active = Instant::now();
        // (A push again after a cut, the one before perhaps not yet ended: this one
        // takes over, after the bytes the file holds.)
        u.pushes += 1;
        let push = {
            let mut latest = u.latest.lock_ok();
            *latest += 1;
            *latest
        };
        Some(Box::new(Counting {
            inner: PathSink::new(path),
            done: u.done.clone(),
            latest: u.latest.clone(),
            push,
        }))
    }

    /// An upload's file arrived, or failed: cut (bytes stopped coming; a push again goes
    /// on) or failed for good (the library's own side, a file not the one offered).
    pub fn on_received(&self, offer: &FileInfo, result: io::Result<()>) {
        let Some(token) = offer.id.strip_prefix(UPLOAD_PREFIX) else {
            return;
        };
        // A push that failed while a newer one goes on, or once the file is in: the
        // newer one says how the upload went.
        if let Some(u) = self.uploads.lock_ok().get_mut(token) {
            u.pushes = u.pushes.saturating_sub(1);
            if let Err(e) = &result
                && (u.pushes > 0 || u.state == "done" || is_superseded(e))
            {
                return;
            }
        }
        let outcome = result
            .map_err(|e| (is_cut(&e), e.to_string()))
            .and_then(|()| {
                self.upload_arrived(token, &offer.version)
                    .map_err(|e| (false, e))
            });
        match self.uploads.lock_ok().get_mut(token) {
            Some(u) => match outcome {
                Ok((id, existing)) => (u.state, u.item, u.existing) = ("done", Some(id), existing),
                Err((true, e)) => (u.state, u.error, u.active) = ("cut", e, Instant::now()),
                Err((false, e)) => (u.state, u.error) = ("failed", e),
            },
            // Ended meanwhile ([`UPLOAD_IDLE`]): what arrived isn't kept.
            None => self.remove_incoming(token),
        }
    }
}

/// A library alone on a machine's channel (a program hosting the Site Manager): its
/// requests, files and uploads.
impl Handler for LibraryServer {
    fn on_request(&self, from: &Peer, kind: &str, payload: Vec<u8>) -> Reply {
        self.request(from, kind, &payload).unwrap_or(Reply::Unknown)
    }

    fn file(&self, _from: &Peer, id: &str) -> Option<PathBuf> {
        LibraryServer::file(self, id)
    }

    fn on_push(&self, from: &Peer, offer: &FileInfo) -> Option<Box<dyn FileSink>> {
        LibraryServer::on_push(self, from, offer)
    }

    fn on_received(&self, _from: &Peer, offer: &FileInfo, result: io::Result<()>) {
        LibraryServer::on_received(self, offer, result);
    }
}

/// A sink that counts what it writes (an upload's progress), for one push of the upload:
/// once a newer push began, it changes nothing more.
struct Counting {
    inner: PathSink,
    done: Arc<AtomicU64>,
    /// The upload's newest push ([`Upload::latest`]), and this one's number.
    latest: Arc<Mutex<u64>>,
    push: u64,
}

impl Counting {
    fn newest(&self) -> io::Result<()> {
        if *self.latest.lock_ok() == self.push {
            Ok(())
        } else {
            Err(superseded())
        }
    }
}

impl FileSink for Counting {
    fn held(&mut self) -> io::Result<Option<(u64, String)>> {
        self.inner.held().map_err(own_side)
    }
    fn restart(&mut self) -> io::Result<()> {
        let latest = self.latest.lock_ok();
        if *latest != self.push {
            return Err(superseded());
        }
        self.done.store(0, Ordering::Relaxed);
        self.inner.restart().map_err(own_side)
    }
    fn begin(&mut self, info: &FileInfo) -> io::Result<()> {
        self.newest()?;
        self.inner.begin(info).map_err(own_side)
    }
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        // (Held while written: a newer push reads what the file holds after.)
        let latest = self.latest.lock_ok();
        if *latest != self.push {
            return Err(superseded());
        }
        self.done.fetch_add(data.len() as u64, Ordering::Relaxed);
        self.inner.write(data).map_err(own_side)
    }
    fn finish(&mut self, info: &FileInfo) -> io::Result<()> {
        self.newest()?;
        self.inner.finish(info).map_err(own_side)
    }
}

/// A push's error from the library's own side (its disk, the file's check): not a cut.
#[derive(Debug)]
struct OwnSide(io::Error);

impl std::fmt::Display for OwnSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for OwnSide {}

fn own_side(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), OwnSide(e))
}

/// A push's error once a newer push of its upload began.
#[derive(Debug)]
struct Superseded;

impl std::fmt::Display for Superseded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a newer push of this upload took over")
    }
}

impl std::error::Error for Superseded {}

fn superseded() -> io::Error {
    io::Error::other(Superseded)
}

fn is_superseded(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<Superseded>())
}

/// Whether a push failed because its bytes stopped coming (a connection lost, a stall):
/// a push again goes on after those that arrived. Not an error of the library's own side,
/// a file that isn't the one offered, or a refusal.
fn is_cut(e: &io::Error) -> bool {
    !e.get_ref()
        .is_some_and(|i| i.is::<OwnSide>() || i.is::<Superseded>())
        && !matches!(
            e.kind(),
            io::ErrorKind::InvalidData
                | io::ErrorKind::InvalidInput
                | io::ErrorKind::PermissionDenied
        )
}

/// A change as the feed sends it: `{"seq", "kind", "id"}` and its detail's fields.
pub(crate) fn event_json(c: &index::Change) -> Value {
    let mut v = json!({"seq": c.seq, "kind": c.kind, "id": c.id});
    if let Some(Value::Object(d)) = &c.detail {
        for (k, x) in d {
            if !matches!(k.as_str(), "seq" | "kind" | "id") {
                v[k] = x.clone();
            }
        }
    }
    v
}

/// A request's sync size limit (`sync_max_mb`): `None` when not given; an error out of
/// bounds.
fn sync_max_of(v: &Value) -> Result<Option<u64>, String> {
    match v {
        Value::Null => Ok(None),
        v => v
            .as_u64()
            .filter(|mb| *mb <= index::SYNC_MAX_MB_MOST)
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "sync_max_mb: 0 (no limit) or 1 to {}",
                    index::SYNC_MAX_MB_MOST
                )
            }),
    }
}

/// Sync's work ([`crate::sync`]): the index's changes sent within
/// [`SEND_AFTER`](crate::sync::SEND_AFTER) and the place looked at every
/// [`LOOK_EVERY`](crate::sync::LOOK_EVERY) (`files` false), or the files' bytes moved
/// (`files`). A place out of reach is tried again a little later, said once.
fn sync_loop(lib: std::sync::Weak<LibraryServer>, stop: Arc<AtomicBool>, files: bool) {
    let mut last_look: Option<Instant> = None;
    let mut sent_seq = 0;
    let mut pending: Option<Instant> = None;
    let mut not_before = Instant::now();
    let mut said = String::new();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
        let Some(s) = lib.upgrade() else { return };
        if Instant::now() < not_before {
            continue;
        }
        let r = if files {
            not_before = Instant::now() + Duration::from_secs(10);
            s.sync.files_step(&s.index, &|ix| s.saved(ix))
        } else {
            let seq = s.index.lock_ok().seq();
            if seq != sent_seq && pending.is_none() {
                pending = Some(Instant::now());
            }
            let due = last_look.is_none_or(|t| t.elapsed() >= crate::sync::LOOK_EVERY)
                || pending.is_some_and(|t| t.elapsed() >= crate::sync::SEND_AFTER);
            if !due {
                continue;
            }
            pending = None;
            sent_seq = seq;
            last_look = Some(Instant::now());
            s.sync.step(&s.index, &|ix| s.saved(ix))
        };
        match r {
            Ok(_) => said.clear(),
            Err(e) => {
                let e = e.to_string();
                if e != said {
                    idn_open_protocol::log::log(&format!("library: sync: {e} (tried again soon)"));
                    said = e;
                }
                not_before = Instant::now() + Duration::from_secs(30);
            }
        }
    }
}

/// The background work: the folder looked at again every [`RESCAN_EVERY`], new files
/// hashed (at [`HASH_RATE`]), the trash emptied of what is past its days (hourly).
fn background(lib: std::sync::Weak<LibraryServer>, stop: Arc<AtomicBool>) {
    let mut last_scan = Instant::now();
    let mut last_follow = Instant::now();
    let mut last_purge: Option<Instant> = None;
    let mut failed: BTreeMap<String, Instant> = BTreeMap::new();
    while !stop.load(Ordering::Relaxed) {
        let Some(s) = lib.upgrade() else { return };
        if last_scan.elapsed() >= RESCAN_EVERY {
            s.rescan();
            last_scan = Instant::now();
        }
        // Other servers' changes on shares whose index is kept there.
        if last_follow.elapsed() >= SHARES_FOLLOW_EVERY {
            let mut ix = s.index.lock_ok();
            if ix.follow_shares() {
                s.saved(&ix);
            }
            drop(ix);
            last_follow = Instant::now();
        }
        if last_purge.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
            let mut ix = s.index.lock_ok();
            let before = ix.trash().len();
            ix.purge_trash();
            if ix.trash().len() != before {
                s.saved(&ix);
            }
            drop(ix);
            s.drop_stale_facts();
            last_purge = Some(Instant::now());
        }
        // One file hashed at a time, outside the lock (one that couldn't be read is left
        // a while, the others hashed meanwhile: no spinning on it).
        failed.retain(|_, at: &mut Instant| at.elapsed() < HASH_RETRY);
        let next = s
            .index
            .lock_ok()
            .unhashed()
            .into_iter()
            .find(|(id, _)| !failed.contains_key(id));
        if let Some((id, path)) = next {
            let file = s.index.lock_ok().full(&path).unwrap_or_default();
            let at = std::fs::metadata(&file)
                .ok()
                .map(|m| (m.len(), index::mtime_of(&m)));
            let font = s.index.lock_ok().get(&id).is_some_and(|e| e.kind == "font");
            drop(s);
            let sha = at.and_then(|_| index::sha256_of_until(&file, HASH_RATE, &stop).ok());
            // (A font's names read from its file with its hash.)
            let names = if font && sha.is_some() {
                crate::filekinds::font_names(&file)
            } else {
                None
            };
            let Some(s) = lib.upgrade() else { return };
            match (at, sha) {
                (Some(at), Some(sha)) => {
                    let mut ix = s.index.lock_ok();
                    ix.set_sha(&id, at, sha);
                    if let Some(n) = names
                        && let Some(e) = ix.items.get_mut(&id)
                        && e.font.as_ref() != Some(&n)
                    {
                        e.font = Some(n);
                        ix.note("changed", &id);
                    }
                    s.touched(&ix);
                }
                // Gone (the next look at the folder removes it), out of reach or
                // unreadable: tried again later.
                _ => {
                    failed.insert(id, Instant::now());
                }
            }
            continue;
        }
        // One file probed at a time (a host that reads facts), outside the locks.
        let prober = s.prober.lock_ok().clone();
        if let Some(p) = prober {
            let todo = {
                let facts = s.facts.lock_ok();
                s.index
                    .lock_ok()
                    .items()
                    .find(|e| {
                        // (Only media is probed.)
                        matches!(e.kind.as_str(), "video" | "picture" | "sound")
                            && !e.away
                            && facts
                                .get(&e.id)
                                .is_none_or(|(sz, mt, _)| (*sz, *mt) != (e.size, e.mtime))
                    })
                    .map(|e| (e.id.clone(), e.path.clone(), e.size, e.mtime))
            };
            if let Some((id, path, size, mtime)) = todo {
                let file = s.index.lock_ok().full(&path).unwrap_or_default();
                drop(s);
                let f = p(&file).unwrap_or(Value::Null);
                let Some(s) = lib.upgrade() else { return };
                s.facts.lock_ok().insert(id.clone(), (size, mtime, f));
                s.facts_dirty.store(true, Ordering::Relaxed);
                // (Written with the index, at most every SAVE_EVERY.)
                if s.saved_at.lock_ok().elapsed() >= SAVE_EVERY {
                    s.save_facts();
                }
                let mut ix = s.index.lock_ok();
                ix.note_changed(&id);
                s.touched(&ix);
                continue;
            }
        }
        // Nothing to do: what the background changed written now.
        if s.index_dirty.load(Ordering::Relaxed) {
            s.saved(&s.index.lock_ok());
        }
        s.save_facts();
        drop(s);
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file moved out of the library by hand and back: `removed`, then the same id
    /// `added` again, on the feed.
    #[test]
    fn a_file_moved_away_and_back_is_told_on_the_feed() {
        let base = idn_common::testing::TempDir::new("lib-away-back");
        let dir = base.join("library");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/clip.mp4"), b"some video bytes").unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let id = s.id_of("sub/clip.mp4").unwrap();
        let (_, at, _) = s.changes(0, Duration::ZERO);
        std::fs::rename(dir.join("sub/clip.mp4"), base.join("clip.mp4")).unwrap();
        s.rescan();
        let (c, at2, missed) = s.changes(at, Duration::ZERO);
        // (The background's reading of the file's details may tell `changed` too.)
        let told = |c: &[index::Change]| -> Vec<_> {
            c.iter()
                .filter(|c| c.kind != "changed")
                .map(|c| (c.kind, c.id.clone()))
                .collect()
        };
        let kinds = told(&c);
        assert!(!missed);
        assert_eq!(kinds, vec![("removed", id.clone())], "gone");
        std::fs::rename(base.join("clip.mp4"), dir.join("sub/clip.mp4")).unwrap();
        s.rescan();
        let (c, _, _) = s.changes(at2, Duration::ZERO);
        assert_eq!(told(&c), vec![("added", id.clone())], "back");
        assert!(s.path_of(&id).is_some());
    }

    /// A host's own media taken in (a migration): copied in with its SHA-256 kept; the
    /// same file again is the item already there, nothing copied.
    #[test]
    fn existing_files_are_imported_with_their_sha() {
        let base = idn_common::testing::TempDir::new("lib-import");
        let (dir, old) = (base.join("library"), base.join("host-media"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("Walk in.mp4"), b"some video bytes").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let sha = index::sha256_of(&old.join("Walk in.mp4"), 0).unwrap();
        let e = s
            .import(&old.join("Walk in.mp4"), "Imported", true)
            .unwrap();
        assert_eq!(
            (e.path.as_str(), e.sha256.as_deref()),
            ("Imported/Walk in.mp4", Some(sha.as_str()))
        );
        assert!(old.join("Walk in.mp4").exists(), "copied, not moved");
        let again = s
            .import(&old.join("Walk in.mp4"), "Elsewhere", false)
            .unwrap();
        assert_eq!(again.id, e.id);
        assert!(!dir.join("Elsewhere").exists());
        assert_eq!(
            s.catalog().item(&e.id).unwrap().path,
            "Imported/Walk in.mp4"
        );
        assert!(s.import(&old.join("x.txt"), "", true).is_err());
        // A host's prober: each item's facts read once, listed in the catalog.
        s.set_prober(Arc::new(|_p: &Path| {
            Some(
                json!({"duration": 12.5, "width": 1920, "height": 1080, "codec": "h264",
                "alpha": false, "audio_tracks": 2}),
            )
        }));
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let it = s.catalog().item(&e.id).cloned().unwrap();
            if it.duration.is_some() {
                assert_eq!(
                    (it.width, it.alpha, it.audio_tracks),
                    (Some(1920), Some(false), Some(2))
                );
                break;
            }
            assert!(Instant::now() < end, "never probed");
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(s);
        // (What the background found is written by the end at the latest.)
        assert!(dir.join(META_DIR).join(FACTS_FILE).is_file());
    }

    /// The folders and settings only for the site's administrators
    /// (since 2026-12-09 by a site token for the Node with `control`, not an admin
    /// certificate); a place past the newest answered at once as missed; a move taken in.
    #[test]
    fn admins_only_and_a_place_past_the_newest() {
        use idn_open_protocol::trust::pki::KeyFile;
        use idn_open_protocol::trust::token::{self, Claims, Scope};
        let base = idn_common::testing::TempDir::new("lib-admin");
        let (dir, nas) = (base.join("library"), base.join("nas"));
        std::fs::create_dir_all(&nas).unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let peer = Peer {
            fingerprint: "f".into(),
            name: "Presenter".into(),
            kind: "app".into(),
        };
        let ask = |kind, v: Value| s.request(&peer, kind, v.to_string().as_bytes());
        let add = |tok: Option<&str>| {
            ask(
                kinds::ROOTS,
                json!({"add": "NAS", "path": nas.to_string_lossy(), "token": tok}),
            )
        };
        // The site's keys, and tokens of each sort.
        let key = KeyFile::generate().unwrap();
        let site = key.fingerprint()[..16].to_owned();
        let now = idn_common::epoch::secs();
        let make = |key: &KeyFile, engine: &str, scope: Scope| {
            let c = Claims::new(&site, "ann", "Ann", engine, "*", scope, now, 600).unwrap();
            token::sign(&c, key).unwrap()
        };
        let admin = make(&key, ADMIN_ENGINE, Scope::Control);
        // No check given: no change over the site, whatever the token.
        assert!(matches!(add(Some(&admin)), Some(Reply::Error(_))));
        let (public, s2) = (key.public, site.clone());
        s.set_admin_check(
            idn_web::TokenCheck::builder(ADMIN_ENGINE)
                .keys(move || {
                    Some(idn_web::SiteKeys {
                        ca_public: public,
                        site: s2.clone(),
                        machine: "lib".into(),
                        options: Default::default(),
                    })
                })
                .build(),
        );
        // None, a reader's, another engine's (an operator's), another site's: refused.
        assert!(matches!(add(None), Some(Reply::Error(_))));
        for bad in [
            make(&key, ADMIN_ENGINE, Scope::Read),
            make(&key, "data", Scope::Control),
            make(&KeyFile::generate().unwrap(), ADMIN_ENGINE, Scope::Control),
        ] {
            assert!(matches!(add(Some(&bad)), Some(Reply::Error(_))));
        }
        assert!(s.roots()["roots"].as_array().is_none_or(|r| r.is_empty()));
        assert!(
            matches!(ask(kinds::ROOTS, json!({})), Some(Reply::Ok(_))),
            "listing is open"
        );
        assert!(matches!(add(Some(&admin)), Some(Reply::Ok(_))));
        assert!(matches!(
            ask(kinds::SETTINGS, json!({"trash_days": 3})),
            Some(Reply::Error(_))
        ));
        assert!(matches!(
            ask(kinds::SETTINGS, json!({"trash_days": 3, "token": admin})),
            Some(Reply::Ok(_))
        ));
        // The preview copies' settings: administrators only over the site, the program
        // beside the keeper too; shown in the space.
        assert!(matches!(
            ask(kinds::SETTINGS, json!({"previews": {"on": false}})),
            Some(Reply::Error(_))
        ));
        assert!(matches!(
            ask(
                kinds::SETTINGS,
                json!({"previews": {"height": 9}, "token": admin})
            ),
            Some(Reply::Error(_))
        ));
        let Some(Reply::Ok(b)) = ask(
            kinds::SETTINGS,
            json!({"previews": {"kbps": 900}, "token": admin}),
        ) else {
            panic!("previews refused")
        };
        let sp: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(
            sp["previews"],
            json!({"on": true, "height": 540, "kbps": 900})
        );
        assert_eq!(
            s.local(&json!({"op": "previews", "on": false})).unwrap(),
            json!({"on": false, "height": 540, "kbps": 900})
        );
        assert!(!s.index.lock_ok().previews().on);
        // The sync's size limit: administrators only over the site, the program beside the
        // keeper too; refused out of bounds, and not changed by a request refused in part;
        // shown in the space.
        for bad in [
            json!({"sync_max_mb": 5}),
            json!({"sync_max_mb": index::SYNC_MAX_MB_MOST + 1, "token": admin}),
            json!({"sync_max_mb": 5, "trash_days": 0, "token": admin}),
        ] {
            assert!(matches!(ask(kinds::SETTINGS, bad), Some(Reply::Error(_))));
        }
        assert_eq!(s.space()["sync_max_mb"], index::SYNC_MAX_MB);
        let Some(Reply::Ok(b)) = ask(kinds::SETTINGS, json!({"sync_max_mb": 0, "token": admin}))
        else {
            panic!("sync_max_mb refused")
        };
        let sp: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(sp["sync_max_mb"], 0);
        assert_eq!(
            s.local(&json!({"op": "sync_max_mb", "mb": 5})).unwrap(),
            json!({"sync_max_mb": 5})
        );
        assert!(s.local(&json!({"op": "sync_max_mb", "mb": -1})).is_err());
        // A place past the newest (another index, or this one started again): at once.
        let (t, newest) = (Instant::now(), s.index.lock_ok().seq());
        let (_, next, missed) = s.changes(newest + 50, Duration::from_secs(5));
        assert!(missed && t.elapsed() < Duration::from_secs(2));
        assert_eq!(next, newest);
        // Moved in (not kept): the original gone, the item there.
        std::fs::write(base.join("Clip.mp4"), b"moved bytes").unwrap();
        let e = s.import(&base.join("Clip.mp4"), "", false).unwrap();
        assert!(!base.join("Clip.mp4").exists() && dir.join("Clip.mp4").is_file());
        assert_eq!(e.path, "Clip.mp4");
        // Here only as an entry and over the sync's size limit (5 MB by now): too big.
        let ix = s.index.lock_ok();
        let mut en = ix.get(&e.id).unwrap().clone();
        (en.away, en.size) = (true, 6 << 20);
        let (meta, facts) = (BTreeMap::new(), BTreeMap::new());
        let it = entry_item(&ix, &en, &meta, &facts).unwrap();
        assert!(it.too_big && it.to_json()["too_big"] == true);
        en.size = 5 << 20;
        assert!(!entry_item(&ix, &en, &meta, &facts).unwrap().too_big);
        (en.away, en.size) = (false, 6 << 20);
        assert!(!entry_item(&ix, &en, &meta, &facts).unwrap().too_big);
        drop(ix);
        drop(s);
    }

    /// One instance on a folder at a time: a second open waits for the first's end;
    /// `close` returns once it has ended and saved. The formats
    /// a host's users bring are taken, and a host may add endings.
    #[test]
    fn one_open_at_a_time_and_more_formats() {
        let base = idn_common::testing::TempDir::new("lib-once");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        for f in [
            "a.mpg", "b.m2ts", "c.3gp", "d.ogv", "e.flv", "f.tga", "g.heif", "h.jfif",
        ] {
            std::fs::write(dir.join(f), f.as_bytes()).unwrap();
        }
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        assert_eq!(s.catalog().items.len(), 8);
        // A second while the first is held elsewhere: refused after the wait (shortened
        // here by holding it in another thread that lets go after 300 ms).
        let held = s.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        s.close().unwrap();
        t.join().unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        // A host's own endings.
        assert!(super::super::kind_of("x.r3d").is_none());
        super::super::take_endings(&["R3D"], "video").unwrap();
        assert_eq!(super::super::kind_of("x.r3d"), Some("video"));
        assert!(super::super::take_endings(&["a.b"], "video").is_err());
        assert!(super::super::take_endings(&["x"], "text").is_err());
        drop(s);
    }

    /// An upload offered and never sent ends after UPLOAD_IDLE without a byte, its place
    /// among the uploads (and its room) given back; one whose bytes keep coming stays.
    #[test]
    fn an_upload_never_sent_ends_once_idle() {
        let base = idn_common::testing::TempDir::new("lib-upload-idle");
        let s = LibraryServer::open(&base.join("library"), "MyLibrary").unwrap();
        let peer = Peer {
            fingerprint: "f".into(),
            name: "Presenter".into(),
            kind: "app".into(),
        };
        let v = json!({"name": "Clip.mp4", "folder": "", "size": 1000});
        let offer = || s.request(&peer, kinds::UPLOAD, v.to_string().as_bytes());
        let mut tokens = Vec::new();
        for _ in 0..256 {
            let Some(Reply::Ok(b)) = offer() else {
                panic!("an offer refused")
            };
            let a: Value = serde_json::from_slice(&b).unwrap();
            tokens.push(a["token"].as_str().unwrap().to_owned());
        }
        assert!(matches!(offer(), Some(Reply::Error(e)) if e.contains("too many")));
        // One arriving: a byte more since it was last looked at.
        {
            let mut ups = s.uploads.lock_ok();
            let u = ups.get_mut(&tokens[0]).unwrap();
            u.state = "receiving";
            u.done.store(1, Ordering::Relaxed);
        }
        s.end_old_uploads(Instant::now() + UPLOAD_IDLE + Duration::from_secs(1));
        let left: Vec<String> = s.uploads.lock_ok().keys().cloned().collect();
        assert_eq!(left, [tokens[0].clone()]);
        assert!(matches!(offer(), Some(Reply::Ok(_))));
        drop(s);
    }

    /// A push cut part way leaves its upload `cut`, its bytes kept: the same file offered
    /// again by the same machine is that upload, a newer push takes over from one not yet
    /// ended, and a failure of the library's own side is not a cut.
    #[test]
    fn an_upload_cut_part_way_is_taken_up_again() {
        let base = idn_common::testing::TempDir::new("lib-upload-cut");
        let s = LibraryServer::open(&base.join("library"), "MyLibrary").unwrap();
        let peer = |fp: &str| Peer {
            fingerprint: fp.into(),
            name: "Presenter".into(),
            kind: "app".into(),
        };
        let offer = |p: &Peer, size: u64| -> String {
            let v = json!({"name": "Clip.mp4", "folder": "Sunday", "size": size});
            let Some(Reply::Ok(b)) = s.request(p, kinds::UPLOAD, v.to_string().as_bytes()) else {
                panic!("an offer refused")
            };
            let a: Value = serde_json::from_slice(&b).unwrap();
            a["token"].as_str().unwrap().to_owned()
        };
        let (a, b) = (peer("a"), peer("b"));
        let token = offer(&a, 1000);
        let info = FileInfo {
            id: format!("{UPLOAD_PREFIX}{token}"),
            name: "Clip.mp4".into(),
            size: 1000,
            version: "0".repeat(64),
        };
        let state = || s.upload_state(&token).unwrap();
        let at = || {
            let v = state();
            (
                v["state"].as_str().unwrap_or("").to_owned(),
                v["done"].as_u64(),
            )
        };

        // Cut after 400 bytes.
        let mut sink = s.on_push(&a, &info).unwrap();
        sink.begin(&info).unwrap();
        sink.write(&[7u8; 400]).unwrap();
        drop(sink);
        s.on_received(&info, Err(io::Error::from(io::ErrorKind::ConnectionReset)));
        assert_eq!(at(), ("cut".to_owned(), Some(400)));

        // Another machine's offer, or another size: an upload of its own. The same again:
        // that upload.
        assert_ne!(offer(&b, 1000), token);
        assert_ne!(offer(&a, 999), token);
        assert_eq!(offer(&a, 1000), token);
        assert_eq!(state()["state"], "waiting");

        // Two pushes: the newer one goes on after the 400 bytes; the older one writes
        // nothing more, and its end says nothing.
        let mut old = s.on_push(&a, &info).unwrap();
        let mut new = s.on_push(&a, &info).unwrap();
        assert_eq!(new.held().unwrap(), Some((400, "0".repeat(64))));
        assert!(old.write(b"late").is_err());
        new.write(&[7u8; 100]).unwrap();
        drop(old);
        s.on_received(&info, Err(io::Error::from(io::ErrorKind::TimedOut)));
        assert_eq!(at(), ("receiving".to_owned(), Some(500)));

        // The library's own side failing (no room): failed, not cut.
        let full = || own_side(io::Error::from(io::ErrorKind::StorageFull));
        assert!(!is_cut(&full()));
        assert!(is_cut(&io::Error::other("a QUIC stream reset")));
        s.on_received(&info, Err(full()));
        assert_eq!(state()["state"], "failed");
        // A file that isn't the one offered isn't a cut either.
        assert!(!is_cut(&io::Error::from(io::ErrorKind::InvalidData)));
        drop(new);
        drop(s);
    }

    /// Folders an upload or import may name: inside the library only, on every system.
    #[test]
    fn folders_stay_inside() {
        assert_eq!(
            safe_folder("Sunday/Easter").as_deref(),
            Some("Sunday/Easter")
        );
        assert_eq!(safe_folder("").as_deref(), Some(""));
        // Each refused outright (the check let any answer without `:` or
        // a leading `/` pass).
        for bad in [
            "C:/Users/Public",
            "D:x",
            "a/../b",
            ".hidden",
            "a\\b",
            "@NAS/x",
        ] {
            assert_eq!(safe_folder(bad), None, "{bad}");
        }
        // A leading `/` is dropped: inside the library all the same.
        assert_eq!(safe_folder("/etc").as_deref(), Some("etc"));
    }

    /// Profile: a large library (20 000 files in 200 folders) looked at, listed, one item
    /// asked for. `cargo test -p idn-open-protocol --release -- --ignored large_library
    /// --nocapture`
    #[test]
    #[ignore]
    fn large_library() {
        let base = idn_common::testing::TempDir::new("lib-large");
        let dir = base.join("library");
        for f in 0..200 {
            let d = dir.join(format!("Folder {f}"));
            std::fs::create_dir_all(&d).unwrap();
            for i in 0..100 {
                std::fs::write(d.join(format!("Clip {i}.mp3")), format!("{f}-{i}")).unwrap();
            }
        }
        let t = Instant::now();
        let mut ix = Index::open(&dir);
        ix.rescan();
        eprintln!("first look: {:?}", t.elapsed());
        let t = Instant::now();
        assert!(!ix.rescan());
        eprintln!("look again, nothing new: {:?}", t.elapsed());
        let t = Instant::now();
        for f in 0..10 {
            let p = format!("Folder {f}/Clip 5.mp3");
            assert!(ix.by_path(&p).is_some());
        }
        eprintln!("by_path x10: {:?}", t.elapsed());
        // The whole folder moved away and back under another name: every item a move.
        std::fs::rename(dir.join("Folder 0"), dir.join("Folder zero")).unwrap();
        let t = Instant::now();
        assert!(ix.rescan());
        eprintln!("a folder of 100 renamed: {:?}", t.elapsed());
        ix.save().unwrap();
        drop(ix);
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        s.stop.store(true, Ordering::Relaxed);
        let t = Instant::now();
        let c = s.catalog();
        eprintln!("catalog ({} items): {:?}", c.items.len(), t.elapsed());
        let t = Instant::now();
        let json = c.to_json().to_string();
        eprintln!("catalog as text ({} bytes): {:?}", json.len(), t.elapsed());
        let t = Instant::now();
        let text = c.to_json_text();
        eprintln!(
            "catalog written straight ({} bytes): {:?}",
            text.len(),
            t.elapsed()
        );
        let id = c.items[c.items.len() / 2].id.clone();
        let peer = Peer {
            fingerprint: "f".into(),
            name: "Presenter".into(),
            kind: "app".into(),
        };
        let t = Instant::now();
        let r = s.request(&peer, kinds::ITEM, json!({"id": id}).to_string().as_bytes());
        assert!(matches!(r, Some(Reply::Ok(_))));
        eprintln!("one item: {:?}", t.elapsed());
        drop(s);
    }

    /// IDN Data's facts read once and kept while their file stays the same, read again once
    /// it is replaced (read and parsed for every item asked for).
    #[test]
    fn data_facts_read_again_only_when_changed() {
        let base = idn_common::testing::TempDir::new("lib-meta");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Welcome.mp4"), b"video").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let id = s.id_of("Welcome.mp4").unwrap();
        let it = s.item(&id).unwrap();
        assert_eq!(it.duration, None);
        let file = dir.join(META_DIR).join(META_FILE);
        let put = |duration: f64| {
            let v = json!({"items": {(id.clone()): {"size": it.size, "modified": it.modified,
                "duration": duration}}});
            idn_common::fsutil::write_atomic(&file, v.to_string().as_bytes()).unwrap();
        };
        put(12.5);
        assert_eq!(s.item(&id).unwrap().duration, Some(12.5));
        // The file the same: not read again.
        assert!(Arc::ptr_eq(&s.meta(), &s.meta()));
        put(125.25);
        assert_eq!(s.item(&id).unwrap().duration, Some(125.25));
        assert_eq!(s.catalog().item(&id).unwrap().duration, Some(125.25));
    }

    /// The prober's facts of an item gone for good are dropped; those of items here or in
    /// the trash kept (they were kept for ever).
    #[test]
    fn facts_of_items_gone_are_dropped() {
        let base = idn_common::testing::TempDir::new("lib-stale-facts");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
        std::fs::write(dir.join("b.mp4"), b"bbbbbb").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let a = s.id_of("a.mp4").unwrap();
        let b = s.id_of("b.mp4").unwrap();
        s.delete(&b, "Presenter", None).unwrap();
        for id in [a.clone(), b.clone(), "0123456789abcdef".to_owned()] {
            s.facts.lock_ok().insert(id, (1, 1, Value::Null));
        }
        s.drop_stale_facts();
        let mut want = vec![a, b];
        want.sort();
        let kept: Vec<String> = s.facts.lock_ok().keys().cloned().collect();
        assert_eq!(kept, want);
        // Written so by the end at the latest.
        s.close().unwrap();
        assert_eq!(load_facts(&dir).into_keys().collect::<Vec<_>>(), want);
    }
}
