//! The library's machine side (media library v2, idn-extensions.md §E.12.11, 2026-11-22):
//! the index ([`super::index`]) kept current in the background (the folder looked at again,
//! new files hashed, the trash emptied of what is past its days), and the site's requests
//! answered over `channel/1`: the catalog, changes since a place, uploads, deletes (refused
//! for an item held in use unless its name is typed back), the trash, the marks, the space.
//! Embeddable: the IDN Node runs one for its media folder (idn-node.md §N.26); a program
//! hosting the Site Manager (an embedding application) runs one with its own membership
//! (`host::Handle::join_own_site`) and channel.

use super::index::{self, Entry, Index};
use super::proxy::make::{self, Copies, CopyStore};
use super::{Catalog, FILE_PREFIX, META_DIR, META_FILE, PROXY_PREFIX, kinds};
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::{FileInfo, FileSink, Handler, PathSink, Peer, Reply};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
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

/// Whether `more` bytes fit on the library's disk (`free` bytes free, `None`: not known),
/// leaving [`KEEP_FREE`]: why not. (A program's uploads beside the library's, a preview
/// copy.)
pub fn room_for(free: Option<u64>, more: u64) -> Result<(), String> {
    match free {
        Some(free) if free < more.saturating_add(KEEP_FREE) => Err(format!(
            "no room: {} MB free on the library's disk (and {} GB kept free)",
            free / 1_000_000,
            KEEP_FREE / 1_000_000_000
        )),
        _ => Ok(()),
    }
}
/// The longest a `changes` request waits for one.
pub const CHANGES_WAIT: Duration = Duration::from_secs(25);
/// How long a `sync_now` request waits for its passes when it doesn't say…
pub const SYNC_NOW_WAIT: Duration = Duration::from_secs(30);
/// …and the longest it may ask for.
pub const SYNC_NOW_MOST: Duration = Duration::from_secs(600);
/// The incoming folder inside [`META_DIR`]: uploads as they arrive.
pub(crate) const INCOMING_DIR: &str = "incoming";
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
pub(crate) const UPLOAD_IDLE: Duration = Duration::from_secs(15 * 60);
/// An upload still receiving without a byte or a push begun for this long is taken as
/// stalled: the same file offered again from the same machine goes on from its bytes (its
/// program gave up on the push, as [`crate::Library::upload`] does after this long).
pub(crate) const UPLOAD_STALLED: Duration = Duration::from_secs(60);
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
    /// When a push last showed life (begun, a byte written): [`UPLOAD_STALLED`].
    stirred: Arc<Mutex<Instant>>,
    /// What it is for beyond a new item: an item's new bytes, or an entry made or changed
    /// with it ([`crate::replace`]); and that entry once in.
    then: Option<crate::replace::Then>,
    entry: Option<Value>,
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
        local_only: e.local_only(),
        tags: e.tags.clone(),
        ..Default::default()
    };
    super::apply_meta(&mut it, meta.get(&e.id).unwrap_or(&Value::Null));
    if let Some((size, mtime, f)) = facts.get(&e.id) {
        // (A preview copy and a thumbnail made here, for this very file:
        // [`LibraryServer::make_previews`], [`LibraryServer::make_thumbnails`].)
        if (*size, *mtime) == (e.size, e.mtime) {
            if it.proxy.is_none() {
                it.proxy = super::Proxy::from_json(&f["proxy"]);
            }
            it.thumb = it.thumb || f["thumb"] == true;
        }
        it.duration = it.duration.or(f["duration"].as_f64());
        it.width = it.width.or(f["width"].as_u64().map(|x| x as u32));
        it.height = it.height.or(f["height"].as_u64().map(|x| x as u32));
        it.codec = it.codec.clone().or(f["codec"].as_str().map(str::to_owned));
        it.alpha = it.alpha.or(f["alpha"].as_bool());
        it.audio_tracks = it
            .audio_tracks
            .or(f["audio_tracks"].as_u64().map(|x| x as u32));
    }
    // A copy being made: the bytes made so far (by IDN Data or here alike).
    if let Some(p) = it.proxy.as_mut()
        && p.state == "making"
        && p.size.is_none()
    {
        p.size = [
            meta.get(&e.id).map(|m| &m["proxy"]),
            facts.get(&e.id).map(|(_, _, f)| &f["proxy"]),
        ]
        .into_iter()
        .flatten()
        .find_map(|v| super::proxy::making_size(&ix.dir, v));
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

/// Why a program on the library's machine acting for an operator or a viewer
/// ([`Caller::local`]) is refused a set synced or the sync's options changed.
const LOCAL_ADMIN_ONLY: &str = "only an administrator syncs a set or changes the sync's options";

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

/// The edit lists held: (recording's id, list's name) → the machine it is open on (its
/// fingerprint, its name) and when it last said so.
type Holds = BTreeMap<(String, String), (String, String, Instant)>;

/// The library's machine side; dropping it stops its background work.
pub struct LibraryServer {
    pub(crate) dir: PathBuf,
    pub(crate) name: Mutex<String>,
    pub(crate) index: Mutex<Index>,
    /// Told when the index changes (`changes` waiters).
    pub(crate) changed: Condvar,
    uploads: Mutex<BTreeMap<String, Upload>>,
    /// The edit lists of recordings open on other machines: by recording's id and list's
    /// name, the machine (its key's fingerprint, its name) and when it last said so.
    holds: Mutex<Holds>,
    /// One file put into a recording at a time.
    put_turn: Mutex<()>,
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
    /// Passes of the sync asked for at once ([`sync_now`](Self::sync_now)), shared with
    /// its two loops.
    sync_wake: Arc<SyncWake>,
    /// Preview copies made here ([`make_previews`](Self::make_previews)): the videos to
    /// look at (from the first time it is turned on), whether it is on, the plan to be
    /// made again (the settings changed), why it waits (a program missing), and its
    /// thread.
    copies: OnceLock<Arc<Copies>>,
    previews_on: AtomicBool,
    previews_replan: AtomicBool,
    previews_waiting: Mutex<Option<String>>,
    previews_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Thumbnails made here ([`make_thumbnails`](Self::make_thumbnails)): whether it is
    /// on, whether it has been in this run (`idn.library.thumb` answered here), the
    /// programs to be looked for again now, why it waits (a program missing), and a
    /// stand-in for ffmpeg (tests).
    thumbs_on: AtomicBool,
    thumbs_served: AtomicBool,
    thumbs_recheck: AtomicBool,
    thumbs_waiting: Mutex<Option<String>>,
    thumb_maker: Mutex<Option<make::ThumbMaker>>,
    /// Play links served here ([`serve_links`](Self::serve_links)), and their server's
    /// thread.
    links: Mutex<Option<Arc<crate::links::Links>>>,
    links_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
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
        if let Some(c) = self.copies.get() {
            c.wake();
        }
        // (Dropped on the worker itself, when it held the last reference: not waited for,
        // which would never end; it returns at its next look at `stop`. The same for the
        // preview copies' thread, whose copy under way is stopped, and the links' server,
        // whose port is free once it ends.)
        for w in [&self.worker, &self.previews_worker, &self.links_worker] {
            if let Some(w) = w.lock_ok().take()
                && w.thread().id() != std::thread::current().id()
            {
                let _ = w.join();
            }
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
            holds: Mutex::new(BTreeMap::new()),
            put_turn: Mutex::new(()),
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
            sync_wake: Arc::default(),
            copies: OnceLock::new(),
            previews_on: AtomicBool::new(false),
            previews_replan: AtomicBool::new(false),
            previews_waiting: Mutex::new(None),
            previews_worker: Mutex::new(None),
            thumbs_on: AtomicBool::new(false),
            thumbs_served: AtomicBool::new(false),
            thumbs_recheck: AtomicBool::new(false),
            thumbs_waiting: Mutex::new(None),
            thumb_maker: Mutex::new(None),
            links: Mutex::new(None),
            links_worker: Mutex::new(None),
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
            let wake = s.sync_wake.clone();
            std::thread::Builder::new()
                .name(
                    if files {
                        "idn-library-files"
                    } else {
                        "idn-library-sync"
                    }
                    .into(),
                )
                .spawn(move || sync_loop(weak, stop, files, &wake))?;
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
        if let Some(c) = self.copies.get() {
            c.wake();
        }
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

    /// Makes the preview copies of this library's videos here (`on`), as IDN Data does for
    /// the IDN Node's library ([`crate::proxy`]): for a library a program serves itself,
    /// with no IDN Data. One at a time on a thread of its own, at the lowest priority,
    /// with the library's settings ([`set_previews`](Self::set_previews)); a copy under
    /// way is stopped when this library closes, and made again at the next start. FFmpeg's
    /// `ffmpeg` is used from IDN's programs folder (`idn_common::paths::set_programs_dir`),
    /// else the system's; a video's facts come from the prober
    /// ([`set_prober`](Self::set_prober)), else from FFmpeg's `ffprobe` (then also the
    /// prober, the facts listed in the catalog). An item IDN Data has looked at is left to
    /// it. Off: none made from now (those made stay until their item goes or changes).
    ///
    /// An error names the program missing (or an `ffmpeg` without an H.264 encoder):
    /// copies stay on, and none is attempted until it is there (looked for again every
    /// [`RESCAN_EVERY`]); [`space`](Self::space)'s `previews` says so meanwhile (`"error"`).
    pub fn make_previews(self: &Arc<Self>, on: bool) -> Result<(), String> {
        self.previews_on.store(on, Ordering::Relaxed);
        if !on {
            *self.previews_waiting.lock_ok() = None;
            if let Some(c) = self.copies.get() {
                c.clear();
                c.wake();
            }
            return Ok(());
        }
        let copies = self
            .copies
            .get_or_init(|| Arc::new(Copies::new(&self.dir, self.stop.clone())))
            .clone();
        {
            let mut w = self.previews_worker.lock_ok();
            if w.is_none() {
                let (weak, c) = (Arc::downgrade(self), copies.clone());
                *w = Some(
                    std::thread::Builder::new()
                        .name("idn-library-previews".into())
                        .spawn(move || previews_loop(weak, c))
                        .map_err(|e| format!("preview copies: {e}"))?,
                );
            }
        }
        // (The programs looked for now, so the caller hears at once what is missing.)
        let ready = self.previews_ready(&copies);
        self.previews_replan.store(true, Ordering::Relaxed);
        copies.wake();
        ready
    }

    /// Whether this library makes its preview copies here
    /// ([`make_previews`](Self::make_previews)): `None` not; `Some(Err(why))` on but waiting
    /// for a program, named.
    pub fn preview_maker(&self) -> Option<Result<(), String>> {
        self.previews_on
            .load(Ordering::Relaxed)
            .then(|| match &*self.previews_waiting.lock_ok() {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            })
    }

    /// Item `id`'s preview copy (MP4), when it has one: to serve it (a program serving its
    /// own library without [`serve_links`](Self::serve_links) gives no play links;
    /// [`crate::proxy::file_answer`] answers a `GET` or `HEAD` of it with byte ranges).
    /// Made here or by IDN Data alike. One made here said ready but not there
    /// ([`make::ready_but_gone`]) is no longer told ready, and is made again.
    pub fn preview_file(&self, id: &str) -> Option<PathBuf> {
        let id = self.index.lock_ok().get(id)?.id.clone();
        let made_here = self
            .facts
            .lock_ok()
            .get(&id)
            .map(|(_, _, f)| f["proxy"].clone());
        if made_here.is_some_and(|p| make::ready_but_gone(&self.dir, &id, &p)) {
            self.copy_gone(&id);
            return None;
        }
        Some(super::proxy_file(&self.dir, &id)).filter(|p| p.is_file())
    }

    /// Item `id`'s copy made here, said ready but not there: its state cleared (not told
    /// ready in the catalog) and the copies planned again now, so it is made again.
    fn copy_gone(&self, id: &str) {
        {
            let mut facts = self.facts.lock_ok();
            let Some((_, _, f)) = facts.get_mut(id) else {
                return;
            };
            if f["proxy"]["state"] != "ready" {
                return;
            }
            f["proxy"] = Value::Null;
        }
        self.facts_dirty.store(true, Ordering::Relaxed);
        {
            let mut ix = self.index.lock_ok();
            ix.note_changed(id);
            self.touched(&ix);
        }
        if let Some(c) = self.copies.get() {
            self.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
        }
    }

    /// Whether copies can be made here now: the programs they need there (none for a
    /// stand-in), the `ffprobe` prober given when the host gave none. Why not kept for
    /// [`space`](Self::space).
    fn previews_ready(&self, copies: &Copies) -> Result<(), String> {
        let own = self.prober.lock_ok().is_some();
        let r = if copies.stand_in() {
            Ok(())
        } else {
            make::can_make(!own)
        };
        if r.is_ok() && !own {
            self.set_prober(Arc::new(make::probe));
        }
        *self.previews_waiting.lock_ok() = r.as_ref().err().cloned();
        r
    }

    /// The videos handed to `copies`, by the prober's facts (with the states of copies
    /// made here, those said ready but not there forgotten first in `store`, to be made
    /// again); those IDN Data has looked at left out (its copies are its own).
    fn plan_previews(&self, copies: &Copies, store: &dyn CopyStore) {
        let meta = self.meta();
        let mut known: BTreeMap<String, Value> = {
            let facts = self.facts.lock_ok();
            facts
                .iter()
                .filter(|(id, (size, mtime, _))| {
                    !meta.get(*id).is_some_and(|m| {
                        m["size"].as_u64() == Some(*size) && m["modified"].as_u64() == Some(*mtime)
                    })
                })
                .map(|(id, (size, mtime, f))| (id.clone(), copy_facts(*size, *mtime, f)))
                .collect()
        };
        copies.forget_gone(store, &mut known);
        let ix = self.index.lock_ok();
        copies.plan(&ix, &known);
    }

    /// The preview copies' settings as [`space`](Self::space) tells them: `{"on",
    /// "height", "kbps"}`, and while this library makes them itself `"made_here": true`
    /// and, while a program is missing, `"error"` naming it.
    fn previews_json(&self, ix: &Index) -> Value {
        let mut p = ix.previews().to_json();
        if let Some(r) = self.preview_maker() {
            p["made_here"] = json!(true);
            if let Err(e) = r {
                p["error"] = json!(e);
            }
        }
        p
    }

    /// [`kinds::PROXY`] for a library that makes its copies here or serves links:
    /// `{"state": "ready", "size", "height"}`, and while it serves links
    /// ([`serve_links`](Self::serve_links)) a link to it as a Node's library gives,
    /// `"url"` and `"expires"` (else the program serving the library serves the copy
    /// itself, [`preview_file`](Self::preview_file)); an error while there is none.
    fn preview_answer(&self, id: &str) -> Result<Value, String> {
        let it = self.item(id).ok_or("no such item")?;
        let file = self.preview_file(&it.id).ok_or("no preview copy (yet)")?;
        let size = std::fs::metadata(&file)
            .map(|m| m.len())
            .map_err(|_| "no preview copy (yet)")?;
        let mut v = json!({"state": "ready", "size": size,
                           "height": it.proxy.and_then(|p| p.height)});
        let links = self.links.lock_ok().clone();
        if let Some(l) = links {
            // (Named as the item, as an MP4: what a player shows.)
            let name = it.path.rsplit('/').next().unwrap_or(&it.path);
            let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
            let link = l.make(&format!("{stem}.mp4"), file);
            v["url"] = link["url"].clone();
            v["expires"] = link["expires"].clone();
        }
        Ok(v)
    }

    /// Makes the thumbnails of this library's videos, pictures and sound files with a
    /// cover here (`on`), as IDN Data does for the IDN Node's library: for a library a
    /// program serves itself, with no IDN Data. The same rules, size and place
    /// ([`crate::thumb_file`]): one at a time with the library's background work, each item
    /// once its facts are read (again when its file changes), with FFmpeg's `ffmpeg` from
    /// IDN's programs folder, else the system's; a video's facts from the prober
    /// ([`set_prober`](Self::set_prober)), else from FFmpeg's `ffprobe` (then also the
    /// prober). The catalog's items say `thumb`, and `idn.library.thumb` is answered here
    /// from then on in this run. An item IDN Data has looked at is left to it. Off: none
    /// made from now (those made stay until their item goes or changes).
    ///
    /// An error names the program missing: thumbnails stay on, and none is attempted until
    /// it is there (looked for again every [`RESCAN_EVERY`]); [`space`](Self::space)'s
    /// `thumbnails` says so meanwhile (`"error"`).
    pub fn make_thumbnails(&self, on: bool) -> Result<(), String> {
        self.thumbs_on.store(on, Ordering::Relaxed);
        if !on {
            *self.thumbs_waiting.lock_ok() = None;
            return Ok(());
        }
        self.thumbs_served.store(true, Ordering::Relaxed);
        self.thumbs_recheck.store(true, Ordering::Relaxed);
        // (The programs looked for now, so the caller hears at once what is missing.)
        self.thumbs_ready()
    }

    /// Whether this library makes its thumbnails here
    /// ([`make_thumbnails`](Self::make_thumbnails)): `None` not; `Some(Err(why))` on but
    /// waiting for a program, named.
    pub fn thumbnail_maker(&self) -> Option<Result<(), String>> {
        self.thumbs_on
            .load(Ordering::Relaxed)
            .then(|| match &*self.thumbs_waiting.lock_ok() {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            })
    }

    /// Item `id`'s thumbnail (JPEG), when it has one: to serve it. Made here or by IDN
    /// Data alike.
    pub fn thumbnail_file(&self, id: &str) -> Option<PathBuf> {
        let id = self.index.lock_ok().get(id)?.id.clone();
        Some(super::thumb_file(&self.dir, &id)).filter(|p| p.is_file())
    }

    /// Whether thumbnails can be made here now: the programs they need there (none for a
    /// stand-in), the `ffprobe` prober given when the host gave none. Why not kept for
    /// [`space`](Self::space).
    fn thumbs_ready(&self) -> Result<(), String> {
        let own = self.prober.lock_ok().is_some();
        let r = if self.thumb_maker.lock_ok().is_some() {
            Ok(())
        } else {
            make::can_thumb(!own)
        };
        if r.is_ok() && !own {
            self.set_prober(Arc::new(make::probe));
        }
        *self.thumbs_waiting.lock_ok() = r.as_ref().err().cloned();
        r
    }

    /// The next item whose thumbnail is to be made here: one whose facts are for this
    /// very file and say nothing of a thumbnail yet, that wants one
    /// ([`make::wants_thumb`]); those IDN Data has looked at left out (their thumbnails
    /// are its own).
    fn next_thumb(&self) -> Option<ThumbJob> {
        let meta = self.meta();
        let facts = self.facts.lock_ok();
        let ix = self.index.lock_ok();
        ix.items().find_map(|e| {
            if e.away || e.kind == crate::recording::KIND {
                return None;
            }
            let (size, mtime, f) = facts.get(&e.id)?;
            if (*size, *mtime) != (e.size, e.mtime) || !f["thumb"].is_null() {
                return None;
            }
            let kind = super::kind_of(e.path.rsplit('/').next().unwrap_or(&e.path))?;
            if !make::wants_thumb(kind, f) {
                return None;
            }
            let theirs = meta.get(&e.id).is_some_and(|m| {
                m["size"].as_u64() == Some(e.size) && m["modified"].as_u64() == Some(e.mtime)
            });
            if theirs {
                return None;
            }
            Some(ThumbJob {
                id: e.id.clone(),
                path: ix.full(&e.path)?,
                kind,
                duration: f["duration"].as_f64(),
                file: (e.size, e.mtime),
            })
        })
    }

    /// Whether item `id`'s thumbnail was made (`made`), kept with its facts, only while
    /// they are for `file` (else it changed meanwhile: nothing kept). Told on the feed.
    fn thumb_made(&self, id: &str, file: (u64, u64), made: bool) {
        {
            let mut facts = self.facts.lock_ok();
            let Some((size, mtime, f)) = facts.get_mut(id) else {
                return;
            };
            if (*size, *mtime) != file {
                return;
            }
            if !f.is_object() {
                *f = json!({});
            }
            f["thumb"] = json!(made);
        }
        self.facts_dirty.store(true, Ordering::Relaxed);
        let mut ix = self.index.lock_ok();
        ix.note_changed(id);
        self.touched(&ix);
    }

    /// [`kinds::THUMB`] for a library that makes its thumbnails here: the JPEG of an item
    /// whose file is here.
    fn thumb_answer(&self, id: &str) -> Result<Vec<u8>, String> {
        self.path_of(id).ok_or("no such item")?;
        let file = self.thumbnail_file(id).ok_or("no thumbnail")?;
        std::fs::read(file).map_err(|_| "no thumbnail".to_owned())
    }

    /// Serves play links to this library's items, its recordings' files and its preview
    /// copies on `listener` (plain HTTP: the host binds it where the site's machines reach
    /// it), as an IDN Node does for its library: `idn.library.link`,
    /// `idn.library.recording_link` and `idn.library.proxy` from this library then answer
    /// `{"url", "expires"}` (`"size"` too for a recording's file and a copy), and
    /// `Library::link`, `recording_link` and `proxy_link` work. A link is
    /// `BASE/lib/TOKEN/NAME`, `base_url` (`http://HOST:PORT` as clients reach the listener;
    /// a path after it too) its start, its token 128 random bits good for
    /// [`LINK_LIFE`](crate::LINK_LIFE), answered with byte ranges ([`crate::links`]). Until
    /// this library closes (the listener's port free then). Once a run: a second call is
    /// refused (`AlreadyExists`), as is a `base_url` that isn't `http://` or `https://`
    /// and a host (`InvalidInput`).
    pub fn serve_links(&self, listener: std::net::TcpListener, base_url: &str) -> io::Result<()> {
        let base = base_url.trim().trim_end_matches('/');
        let host = base
            .strip_prefix("http://")
            .or_else(|| base.strip_prefix("https://"));
        if host.is_none_or(|h| h.is_empty() || h.starts_with('/')) {
            return Err(idn_common::err::invalid_input(
                "base_url: http://HOST:PORT (or https://), as clients reach the listener",
            ));
        }
        let mut links = self.links.lock_ok();
        if links.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "this library serves its links already",
            ));
        }
        let l = Arc::new(crate::links::Links::new(base));
        let answers = l.clone();
        let w = idn_web::Server::default().start(
            listener,
            Arc::new(move |r: idn_web::Request| answers.answer(&r)),
            self.stop.clone(),
        )?;
        *self.links_worker.lock_ok() = Some(w);
        *links = Some(l);
        Ok(())
    }

    /// A link to the file at `path` named `name` while this library serves links
    /// ([`serve_links`](Self::serve_links)): `{"url", "expires"}`, `"size"` too when
    /// `size`.
    fn link_to(&self, name: &str, path: PathBuf, size: bool) -> Option<Value> {
        let links = self.links.lock_ok().clone()?;
        let bytes = size.then(|| std::fs::metadata(&path).map_or(0, |m| m.len()));
        let mut v = links.make(name, path);
        if let Some(b) = bytes {
            v["size"] = json!(b);
        }
        Some(v)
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
    /// in `facts.json` too at its next write (kept for ever), with the preview copies and
    /// thumbnails made here of them.
    fn drop_stale_facts(&self) {
        // (The facts locked before the index, as everywhere.)
        let mut facts = self.facts.lock_ok();
        let ix = self.index.lock_ok();
        let before = facts.len();
        facts.retain(|id, (_, _, f)| {
            let keep = ix.known(id);
            if !keep {
                forget_made_here(&self.dir, id, f);
            }
            keep
        });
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

    /// As [`id_of`](Self::id_of), and for a file that is in the library's folder but not
    /// yet in its index (put there since the last look), after a look now. Nothing is
    /// looked at for a path with no file.
    pub fn id_at(&self, path: &str) -> Option<String> {
        if let Some(id) = self.id_of(path) {
            return Some(id);
        }
        // (A path leading out of the library never has it looked at.)
        let inside = !path.split('/').any(|c| c == ".." || c.is_empty());
        let there = inside && self.index.lock_ok().full(path).is_some_and(|p| p.is_file());
        if !there {
            return None;
        }
        self.rescan();
        self.id_of(path)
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

    /// The library's size, the disk's free and total bytes, and its settings; while it
    /// makes its thumbnails here ([`make_thumbnails`](Self::make_thumbnails)),
    /// `"thumbnails": {"made_here": true, "error"?}` (`error`: the program missing).
    pub fn space(&self) -> Value {
        let (free, total) = idn_open_protocol::diag::free_space(&self.dir).unwrap_or((0, 0));
        let ix = self.index.lock_ok();
        let mut v = json!({"library_bytes": ix.bytes(), "free_bytes": free, "total_bytes": total,
            "items": ix.items().count(), "trash": ix.trash().len(),
            "trash_days": ix.trash_days(), "keep_free": KEEP_FREE,
            "previews": self.previews_json(&ix), "sync_max_mb": ix.sync_max_mb(),
            "sync": self.sync.space(&ix)});
        if let Some(r) = self.thumbnail_maker() {
            v["thumbnails"] = json!({"made_here": true});
            if let Err(e) = r {
                v["thumbnails"]["error"] = json!(e);
            }
        }
        v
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
        let font = crate::filekinds::names_if_font(&index::kind_for(&name), &tmp);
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
        let e = ix.add(&rel, sha, font)?;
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
        self.delete_for(id, by, confirm, seen, false)
    }

    /// [`delete_rev`](Self::delete_rev), for every campus when `everywhere` (sent as a
    /// delete that travels, whatever this campus's own deletes do). Who deleted it, and
    /// that, are told to the sync with the index still held: no pass sees the delete
    /// without them.
    pub(crate) fn delete_for(
        &self,
        id: &str,
        by: &str,
        confirm: Option<&str>,
        seen: crate::merge::Rev,
        everywhere: bool,
    ) -> Result<Vec<String>, String> {
        // (The facts before the index, as everywhere: for the refusal's item.)
        let held = seen.checks().then(|| (self.meta(), self.facts.lock_ok()));
        let mut ix = self.index.lock_ok();
        if let Some((meta, facts)) = &held {
            crate::merge::check_rev(&ix, id, seen, meta, facts)?;
        }
        let its = ix.resolve(id).to_owned();
        let r = match confirm {
            Some(c) => ix.delete_in_use(id, by, c),
            None => ix.delete(id, by).map(|()| Vec::new()),
        };
        if r.is_ok() {
            self.sync.deleted_by(&[its], by, everywhere);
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
    ///   given: as they are) → `{"on", "height", "kbps", "made_here"?, "error"?}`;
    /// - `sync_max_mb` `{mb?}`: the sync's size limit changed (none given: as it is) →
    ///   `{"sync_max_mb"}`;
    /// - the sync of chosen sets with other campuses, the fields of its requests:
    ///   `sync` `{}` → the sync's state ([`sync_status`](Self::sync_status)); `sync`
    ///   `{set, mode?}` (`both` when none, `publish`, `take` or `off`) and `sync` `{name?,
    ///   index_in_hours?, folder?, on_demand?}` change it (an administrator only) → its
    ///   state then; `sync_place` `{}` → `{"sets": [{"set", "name", "campuses": [{"id",
    ///   "name", "here"?}]}], "place"}`; `pins` `{holder, how, ids?, sets?, kinds?}` →
    ///   `{"count"}` (`how: "list"` → `{"count", "ids", "sets", "kinds"}`); `fetch` `{ids}`
    ///   → `{"fetching"}`; `sync_let_go` `{ids?, set?}` → `{"files", "bytes", "kept"}`;
    ///   `choose` `{id, take: "theirs"|"mine"}` → the item; `sync_now` `{wait_s?}` → the
    ///   sync's state after a pass ([`sync_now`](Self::sync_now)) (those five refused to a
    ///   viewer, but a pins list);
    /// - any other library request by its name without `idn.library.` (`sets`, `merge`,
    ///   `fonts`…), with its fields.
    ///
    /// Who the program acts for: `"as": {"role", "user"}` ([`Caller::local`]; an
    /// administrator unless it says). (`rev`: the item's revision the change was made
    /// against, refused with [`index::changed_elsewhere`] when it changed since, unless
    /// `overwrite`.)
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
                // (`everywhere`: for every campus, as over the site.)
                let ev = v["everywhere"] == true;
                self.delete_for(id, by, v["confirm"].as_str(), seen, ev)
                    .map(|held| {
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
            other => {
                let who = Caller::local(v);
                let kind = format!("idn.library.{other}");
                let admin = || {
                    if who.admin() {
                        Ok(())
                    } else {
                        Err(LOCAL_ADMIN_ONLY.to_owned())
                    }
                };
                self.sync_kinds(&who, &admin, &kind, v)
                    .or_else(|| crate::replace::request(self, None, &who, &kind, v))
                    .or_else(|| self.extended(&who, &kind, v))
                    .unwrap_or_else(|| {
                        Err(format!(
                            "op {other:?}: rescan, set, move, delete, import, previews, sync_max_mb, sync, sync_place, sync_now, pins, fetch, choose, sync_let_go or a library request's name (sets, merge…)"
                        ))
                    })
            }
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
        // (A set, entries or a folder deleted, for every campus or not: told to the sync
        // inside, with the index held.)
        let sets = crate::sets::request(self, who, kind, v);
        sets.or_else(|| crate::merge::request(self, who, kind, v))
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
    /// the copies, or this library itself, [`make_previews`](Self::make_previews)): the
    /// settings now, as [`space`](Self::space) tells them.
    pub fn set_previews(&self, v: &Value) -> Result<Value, String> {
        let mut ix = self.index.lock_ok();
        ix.set_previews(v)?;
        self.saved(&ix);
        if let Some(c) = self.copies.get() {
            self.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
        }
        Ok(self.previews_json(&ix))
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
        self.offer(from, name, folder, size, None)
    }

    /// An upload of `size` bytes offered by machine `from`, into `folder` as `name`, or
    /// for `then` ([`crate::replace`]): its token and file id, once it fits.
    pub(crate) fn offer(
        &self,
        from: &Peer,
        name: String,
        folder: String,
        size: u64,
        then: Option<crate::replace::Then>,
    ) -> Result<Value, String> {
        // (Before the room is counted: those ended don't count.)
        self.end_old_uploads(Instant::now());
        // The same file again from the same machine after a cut, or after its push stalled
        // (its program gave up on it and started the upload anew): that upload, going on
        // after what arrived (its room counted). A push still under way is not taken.
        {
            let mut ups = self.uploads.lock_ok();
            if let Some((token, u)) = ups.iter_mut().find(|(_, u)| {
                let stalled =
                    u.state == "receiving" && u.stirred.lock_ok().elapsed() >= UPLOAD_STALLED;
                (u.state == "cut" || stalled)
                    && u.from == from.fingerprint
                    && u.folder == folder
                    && u.name == name
                    && u.size == size
                    && u.then == then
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
                stirred: Arc::new(Mutex::new(Instant::now())),
                then,
                entry: None,
            },
        );
        Ok(json!({"token": token, "file_id": format!("{UPLOAD_PREFIX}{token}")}))
    }

    /// Uploads ended, their partial files with them: one still to come (or arriving)
    /// after [`UPLOAD_IDLE`] without a byte, any other a day old. One whose bytes keep
    /// coming stays, however long it takes.
    pub(crate) fn end_old_uploads(&self, now: Instant) {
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
        let mut v = json!({"state": u.state, "done": u.done.load(Ordering::Relaxed),
            "total": u.size, "item": u.item, "existing": u.existing, "error": u.error});
        // (An entry made or changed with the file: the entry, once in.)
        if let Some(e) = &u.entry {
            v["entry"] = e.clone();
        }
        Ok(v)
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
    /// not read again): taken in (or the same file found already there). The item, whether
    /// it was there already, and the entry made or changed with it.
    fn upload_arrived(
        &self,
        token: &str,
        sha: &str,
    ) -> Result<(String, bool, Option<Value>), String> {
        let u = self
            .uploads
            .lock_ok()
            .get(token)
            .cloned()
            .ok_or("no such upload")?;
        let file = self.incoming(token);
        let sha = sha.to_ascii_lowercase();
        // (An item's new bytes, or an entry's content: in as that, or dropped.)
        if let Some(then) = &u.then {
            return crate::replace::arrived(self, then, &u.name, &u.folder, &file, &sha)
                .map(|(item, entry)| (item, false, entry));
        }
        let font = crate::filekinds::names_if_font(&index::kind_for(&u.name), &file);
        // Placed under the lock: two uploads of one name at once get "NAME (2)", not one
        // file over the other. (An indexed folder's write switch turned off since the
        // offer: refused.)
        let mut ix = self.index.lock_ok();
        if let Some(e) = ix.by_sha(&sha).cloned() {
            let _ = std::fs::remove_file(&file);
            return Ok((e.id, true, None));
        }
        let (into, folder) = ix.folder_place(&u.folder)?;
        std::fs::create_dir_all(&into).map_err(|e| e.to_string())?;
        let to = index::free_place(&into, &u.name);
        crate::merge::move_file(&file, &to).map_err(|e| e.to_string())?;
        let rel = index::in_folder(&folder, &to);
        let e = ix.add(&rel, sha, font).map_err(|e| e.to_string())?;
        self.saved(&ix);
        Ok((e.id, false, None))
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
                // By its path too (`{"path"}`): how a program finds the item of a file
                // it knows was just put in the library (an export published there).
                let id = match v["path"].as_str() {
                    Some(p) => self.id_at(p),
                    None => Some(v["id"].as_str().map_or_else(text, str::to_owned)),
                };
                id.and_then(|id| self.item_json(&id))
                    .ok_or_else(|| "no such item".to_owned())
            }
            kinds::RECORDING => self.recording(v["id"].as_str().unwrap_or("")),
            kinds::RECORDING_PUT => self.recording_put(from, payload),
            kinds::RECORDING_HOLD => self.recording_hold(from, &v),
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
                // (For every campus: sent as a delete that travels.)
                let ev = v["everywhere"] == true;
                self.delete_for(id, &who, v["confirm"].as_str(), seen, ev)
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
            // The sync: a set synced or the options changed by the site's administrators
            // only, by the site token the request carries.
            kinds::SYNC
            | kinds::SYNC_PLACE
            | kinds::SYNC_LEFT
            | kinds::PINS
            | kinds::FETCH
            | kinds::SYNC_LET_GO
            | kinds::SYNC_NOW
            | kinds::CHOOSE => {
                let who = self.caller(from, &v);
                self.sync_kinds(&who, &|| self.admin_token(&v), kind, &v)?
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
            // A preview copy made here ([`make_previews`](Self::make_previews)), or served
            // by links here ([`serve_links`](Self::serve_links)): its state and size, and
            // a link while links are served. (Otherwise the IDN Node's: a link of its own.)
            kinds::PROXY if self.copies.get().is_some() || self.links.lock_ok().is_some() => {
                self.preview_answer(&v["id"].as_str().map_or_else(text, str::to_owned))
            }
            // A thumbnail made here ([`make_thumbnails`](Self::make_thumbnails)), as the
            // IDN Node answers it: the JPEG. (Otherwise the IDN Node's.)
            kinds::THUMB if self.thumbs_served.load(Ordering::Relaxed) => {
                let id = v["id"].as_str().map_or_else(text, str::to_owned);
                return Some(match self.thumb_answer(&id) {
                    Ok(b) => Reply::Ok(b),
                    Err(e) => Reply::Error(e),
                });
            }
            // Play links served here ([`serve_links`](Self::serve_links)), as the IDN Node
            // gives them. (Otherwise the IDN Node's.)
            kinds::LINK if self.links.lock_ok().is_some() => {
                let id = v["id"].as_str().map_or_else(text, str::to_owned);
                match (self.rel_path(&id), self.path_of(&id)) {
                    (Some(rel), Some(path)) => {
                        self.note_used(&id);
                        self.link_to(&rel, path, false)
                            .ok_or_else(|| "no links served".to_owned())
                    }
                    _ => Err("no such item".into()),
                }
            }
            kinds::RECORDING_LINK if self.links.lock_ok().is_some() => {
                let (id, file) = (
                    v["id"].as_str().unwrap_or(""),
                    v["file"].as_str().unwrap_or(""),
                );
                self.recording_file(id, file).and_then(|path| {
                    self.note_used(id);
                    self.link_to(file, path, true)
                        .ok_or_else(|| "no links served".to_owned())
                })
            }
            _ => {
                let who = self.caller(from, &v);
                // (An item's new bytes and entries with their files first: they may need
                // the machine that pushes.)
                crate::replace::request(self, Some(from), &who, kind, &v)
                    .or_else(|| self.extended(&who, kind, &v))?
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
        // Deleted at other campuses while it stays here: said; its bytes, not here and
        // no longer to be had from any of them, said so too.
        if let Some(g) = self.sync.gone_at(&i.id) {
            if j["state"] == "not_local"
                && j["sha256"]
                    .as_str()
                    .is_some_and(|sha| self.sync.unavailable(&i.id, sha))
            {
                j["unavailable"] = json!(true);
            }
            j["gone_at"] = g;
        }
        Some(j)
    }

    /// The sync's requests by `who` ([`kinds::SYNC`], [`kinds::SYNC_PLACE`],
    /// [`kinds::PINS`], [`kinds::FETCH`], [`kinds::SYNC_LET_GO`], [`kinds::CHOOSE`],
    /// [`kinds::SYNC_NOW`];
    /// `None`: not one of those),
    /// over the site and from a program on the library's machine ([`local`](Self::local))
    /// alike: reading is open to all; a viewer changes nothing kept here; a set synced or
    /// the options changed only once `admin` allows it (checked before anything changes).
    fn sync_kinds(
        &self,
        who: &Caller,
        admin: &dyn Fn() -> Result<(), String>,
        kind: &str,
        v: &Value,
    ) -> Option<Result<Value, String>> {
        let strings = |x: &Value| -> Vec<String> {
            x.as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        };
        let viewer = who.role == "viewer";
        Some(match kind {
            kinds::SYNC => self.sync_change(admin, v),
            // (`place` false: none yet; one given by the site's cloud remote comes within a
            // minute of this first ask: ask again then.)
            kinds::SYNC_PLACE => self.sync_in_place(),
            // (With what sync deleted here, another campus's delete taken in.)
            kinds::SYNC_LEFT => {
                let set = v["set"].as_str().unwrap_or("");
                self.sync.left(set).and_then(|l| {
                    let d = self.sync.deleted_here(set)?;
                    Ok(json!({"left": l, "deleted": d}))
                })
            }
            // (`how: "list"`: read only.)
            kinds::PINS if v["how"] == "list" => {
                Ok(self.pinned(v["holder"].as_str().unwrap_or("")))
            }
            kinds::PINS | kinds::FETCH | kinds::SYNC_LET_GO if viewer => {
                Err("a viewer doesn't change what is kept here".into())
            }
            kinds::SYNC_NOW if viewer => Err("a viewer doesn't start the sync's passes".into()),
            kinds::SYNC_NOW => {
                let wait = v["wait_s"].as_u64().unwrap_or(SYNC_NOW_WAIT.as_secs());
                self.sync_now(Duration::from_secs(wait.clamp(1, SYNC_NOW_MOST.as_secs())))
            }
            kinds::FETCH => Ok(json!({ "fetching": self.fetch_here(&strings(&v["ids"])) })),
            kinds::SYNC_LET_GO => self.sync_let_go(&strings(&v["ids"]), v["set"].as_str()),
            kinds::PINS => pin_kinds_of(&v["kinds"]).and_then(|k| {
                self.pins(
                    v["holder"].as_str().unwrap_or(""),
                    v["how"].as_str().unwrap_or(""),
                    &strings(&v["ids"]),
                    &strings(&v["sets"]),
                    &k,
                )
                .map(|n| json!({ "count": n }))
            }),
            kinds::CHOOSE if viewer => Err("a viewer doesn't change items".into()),
            kinds::CHOOSE => match v["take"].as_str() {
                Some("theirs") => Ok(true),
                Some("mine") => Ok(false),
                _ => Err("take: theirs or mine".to_owned()),
            }
            .and_then(|theirs| self.choose(v["id"].as_str().unwrap_or(""), theirs)),
            _ => return None,
        })
    }

    /// [`kinds::SYNC`]: a set synced or not (`set`, `mode`; none given: `both`), the
    /// options (`name`, `index_in_hours`, `folder`, `on_demand`), each change only once
    /// `admin` allows it. The sync as it is then.
    fn sync_change(
        &self,
        admin: &dyn Fn() -> Result<(), String>,
        v: &Value,
    ) -> Result<Value, String> {
        let options = !v["name"].is_null()
            || !v["index_in_hours"].is_null()
            || !v["folder"].is_null()
            || !v["on_demand"].is_null();
        if v["set"].is_string() || options {
            admin()?;
        }
        if let Some(set) = v["set"].as_str() {
            let child = self
                .index
                .lock_ok()
                .sets
                .get(set)
                .is_some_and(|s| s.parent.is_some());
            if child {
                // A set under a synced one: left out here, or taken along as its parent.
                let with = match v["mode"].as_str() {
                    Some("off") => false,
                    Some("with") => true,
                    _ => return Err("mode: off or with, for a set under a synced set".into()),
                };
                self.sync_child(set, with)?;
            } else {
                let deletes = match v["deletes"].as_str() {
                    None if v["deletes"].is_null() => None,
                    Some("local") => Some(true),
                    Some("travel") => Some(false),
                    _ => return Err("deletes: local or travel".into()),
                };
                // (No mode given: as it is synced now, else both.)
                let mode = match v["mode"].as_str() {
                    Some(m) => m,
                    None => self.sync.mode(set).map_or("both", crate::sync::Mode::name),
                };
                self.sync_set_with(set, mode, deletes)?;
                // (What a delete made for every campus at another one does here.)
                match v["everywhere"].as_str() {
                    None if v["everywhere"].is_null() => {}
                    Some("accept") => self.sync.take_everywhere(set, true)?,
                    Some("refuse") => self.sync.take_everywhere(set, false)?,
                    _ => return Err("everywhere: accept or refuse".into()),
                }
                if let Some(ids) = v["rejoin"].as_array() {
                    let ids: Vec<String> = ids
                        .iter()
                        .filter_map(|i| i.as_str().map(str::to_owned))
                        .collect();
                    self.sync_rejoin(set, &ids)?;
                }
            }
        }
        if options {
            self.sync_options(
                v["name"].as_str(),
                v["index_in_hours"].as_bool(),
                v["folder"].as_str(),
                v["on_demand"].as_bool(),
            )?;
        }
        Ok(self.sync_status())
    }

    /// The sync of chosen sets with other campuses, as [`kinds::SYNC`] answers it:
    /// `{"campus", "name", "index_in_hours", "folder", "on_demand", "place", "sets":
    /// [{"set", "mode", "last_pass", "campuses": [{"id", "name", "last_seen",
    /// "last_news"}], "fetching", "failed", "needs_choice": [ids]}]}`. Times in Unix ms:
    /// `last_pass`, when this campus last finished a pass of the set without an error
    /// (`null` until the first since the library started), and `last_news`, when
    /// something new from that campus was last read here, are this campus's clock;
    /// `last_seen` is that campus's own clock, as it writes it to the place at most every
    /// 15 minutes (`null` until read here). Per set too: `passes`, how many passes of it
    /// finished without an error since the library started, and `to_send` with `pending`,
    /// whether (and about how many) changes made here are not sent yet.
    pub fn sync_status(&self) -> Value {
        let seq = self.index.lock_ok().seq();
        self.sync.status_at(seq)
    }

    /// One index pass and one files pass of the sync run at once (the loops woken, never
    /// two passes of a kind at the same time), as [`kinds::SYNC_NOW`] asks: the sync's
    /// state ([`sync_status`](Self::sync_status)) once both have finished. An error when
    /// there is no place, when a pass failed, or when they haven't finished within `wait`
    /// (they go on).
    pub fn sync_now(&self, wait: Duration) -> Result<Value, String> {
        if !self.sync.has_place() {
            return Err("sync: no place to sync through yet".into());
        }
        self.sync_wake.ask(wait, &self.stop)?;
        Ok(self.sync_status())
    }

    /// Syncs top-level set `set` with the other campuses: `mode` `both`, `publish`, `take`
    /// or `off` (stops: its state forgotten, its items stay). The sync as it is now. (This
    /// program's own call: over the site, [`kinds::SYNC`] needs an administrator's token.)
    pub fn sync_set(&self, set: &str, mode: &str) -> Result<Value, String> {
        self.sync_set_with(set, mode, None)
    }

    /// As [`sync_set`](Self::sync_set), with whether deletes stay local (`Some(true)`: a
    /// delete at another campus deletes nothing here, one here nothing elsewhere;
    /// `Some(false)`: they travel; `None`: as it is, local for a set newly synced).
    pub fn sync_set_with(
        &self,
        set: &str,
        mode: &str,
        local: Option<bool>,
    ) -> Result<Value, String> {
        let mode = match mode {
            "off" => None,
            m => Some(crate::sync::Mode::of(m).ok_or("mode: both, publish, take or off")?),
        };
        self.sync
            .link_with(&self.index.lock_ok(), set, mode, local)?;
        Ok(self.sync_status())
    }

    /// Leaves set `set`, under a synced top-level set, out of the sync at this campus
    /// (`with` false: nothing of it or of the sets under it is sent or taken), or takes
    /// it along again as its parent. The sync as it is now.
    pub fn sync_child(&self, set: &str, with: bool) -> Result<Value, String> {
        {
            let mut ix = self.index.lock_ok();
            self.sync.child(&mut ix, set, with)?;
            self.sync.tell_gone(&mut ix);
            self.saved(&ix);
        }
        Ok(self.sync_status())
    }

    /// Takes again what this campus deleted in synced set `set` while deletes stayed
    /// local (`ids`: items, sets, entries), as the other campuses have it now. How many
    /// were.
    pub fn sync_rejoin(&self, set: &str, ids: &[String]) -> Result<usize, String> {
        let mut ix = self.index.lock_ok();
        let n = self.sync.rejoin(&mut ix, set, ids)?;
        self.sync.tell_gone(&mut ix);
        self.saved(&ix);
        Ok(n)
    }

    /// What this campus deleted in synced set `set` while deletes stayed local.
    pub fn sync_left(&self, set: &str) -> Result<Vec<Value>, String> {
        self.sync.left(set)
    }

    /// What sync deleted here in synced set `set`, another campus's delete taken in
    /// ([`crate::sync::SetSync::deleted_here`]).
    pub fn sync_deleted(&self, set: &str) -> Result<Vec<Value>, String> {
        self.sync.deleted_here(set)
    }

    /// The sync's options (each `None` left as it is): this campus's name (shown at the
    /// others), index changes only inside the place's hours, a plain folder as the place
    /// (a full path; `Some("")`: none, the place given with
    /// [`set_sync_place`](Self::set_sync_place) then), files held on demand only. The sync
    /// as it is now. (Over the site, an administrator's token.)
    pub fn sync_options(
        &self,
        name: Option<&str>,
        index_in_hours: Option<bool>,
        folder: Option<&str>,
        on_demand: Option<bool>,
    ) -> Result<Value, String> {
        self.sync
            .set_options(name, index_in_hours, folder, on_demand)?;
        Ok(self.sync_status())
    }

    /// The synced sets in the place, to choose one to take, as [`kinds::SYNC_PLACE`]
    /// answers it: `{"sets": [{"set", "name", "campuses": [{"id", "name", "here"?}]}],
    /// "place"}` (a campus's `name` `null` until it has said it; this campus `"here":
    /// true`; `place` false: no place yet).
    pub fn sync_in_place(&self) -> Result<Value, String> {
        self.sync
            .in_place()
            .map(|s| json!({ "sets": s, "place": self.sync.has_place() }))
            .map_err(|e| e.to_string())
    }

    /// `holder`'s pins when the library syncs on demand (kept on this machine, fetched
    /// ahead): `how` `set` (all of them, as given), `add` or `remove`, items `ids`, sets
    /// `sets` (a pinned set's items and the sets under it) and, per set, kinds of entry
    /// `kinds` (only the content of the entries of those kinds in the set and the sets
    /// under it; `remove` with no kinds for a set: all of them). The holder's count of
    /// pins.
    pub fn pins(
        &self,
        holder: &str,
        how: &str,
        ids: &[String],
        sets: &[String],
        kinds: &BTreeMap<String, Vec<String>>,
    ) -> Result<usize, String> {
        self.sync
            .pins(&self.index.lock_ok(), holder, how, ids, sets, kinds)
    }

    /// `holder`'s pins: `{"count", "ids", "sets", "kinds": {SET: [kinds]}}`.
    pub fn pinned(&self, holder: &str) -> Value {
        self.sync.pinned(holder)
    }

    /// Items here only as entries (`not_local`, `too_big` ones too) fetched now: how many
    /// are on their way.
    pub fn fetch_here(&self, ids: &[String]) -> usize {
        self.sync.fetch(&self.index.lock_ok(), ids)
    }

    /// Files of synced items let go of on this machine when the library syncs on demand,
    /// as [`kinds::SYNC_LET_GO`] answers it: items `ids` and the items of set `set` (a
    /// synced set or one under it); neither given, every synced item. `{"files", "bytes",
    /// "kept"}`. Refused when the library keeps a full copy.
    pub fn sync_let_go(&self, ids: &[String], set: Option<&str>) -> Result<Value, String> {
        let mut ix = self.index.lock_ok();
        let r = self.sync.let_go_here(&mut ix, ids, set)?;
        self.saved(&ix);
        Ok(r)
    }

    /// Settles item `id` another campus changed while this one did too (its state
    /// `needs_choice`): `theirs` takes the other campus's version, else this one's stays;
    /// either is sent on. The item as it is now, as [`kinds::CHOOSE`] answers it.
    pub fn choose(&self, id: &str, theirs: bool) -> Result<Value, String> {
        {
            let mut ix = self.index.lock_ok();
            self.sync.choose(&mut ix, id, theirs)?;
            self.saved(&ix);
            self.sync.save_state();
        }
        self.item_json(id).ok_or_else(|| "no such item".into())
    }

    /// Item `id`'s state as sync sees it: `{"state": "fetching"}` while its bytes come,
    /// `{"state": "failed", "why"}`, `{"state": "needs_choice"}`; `None`: nothing to say
    /// (whether its file is here the item says itself).
    pub fn item_state(&self, id: &str) -> Option<Value> {
        self.sync.item_state(id)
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
    /// its last use kept ([`note_used`](Self::note_used)). An item's preview copy behind
    /// `libproxy:<id>`, when it has one.
    pub fn file(&self, id: &str) -> Option<PathBuf> {
        if let Some(item) = id.strip_prefix(PROXY_PREFIX) {
            return self.preview_file(item);
        }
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
    /// "path", "recording", "files": [{"file", "bytes", "mtime_ms"}]}`, its facts in full
    /// (the catalog's item's and its `markers`) and its files by their path in it, each
    /// with its modification time (Unix milliseconds; `null` when the disk doesn't say).
    pub fn recording(&self, id: &str) -> Result<Value, String> {
        let dir = self.recording_dir(id)?;
        let it = self.item(id).ok_or("no such item")?;
        let files: Vec<Value> = crate::recording::files(&dir)
            .into_iter()
            .map(|(f, b)| {
                let ms = crate::recording::stamp(&dir, &f).map(|(_, ms)| ms);
                json!({"file": f, "bytes": b, "mtime_ms": ms})
            })
            .collect();
        let facts = crate::recording::facts(&dir);
        Ok(json!({"id": it.id, "path": it.path, "recording": facts, "files": files}))
    }

    /// The machine edit list `name` of recording `id` (in `dir`) is open on, when that is
    /// not `from`: another machine holding it ([`kinds::RECORDING_HOLD`], said within
    /// [`crate::recording::HOLD_FOR`]), or this one (a desk here has its lock).
    fn held_elsewhere(&self, from: &Peer, id: &str, name: &str, dir: &Path) -> Option<String> {
        let key = (id.to_owned(), name.to_owned());
        match self.holds.lock_ok().get(&key) {
            Some((who, by, at)) if at.elapsed() < crate::recording::HOLD_FOR => {
                return (*who != from.fingerprint).then(|| by.clone());
            }
            _ => {}
        }
        crate::recording::locked(dir)
            .iter()
            .any(|n| n == name)
            .then(|| self.name.lock_ok().clone())
    }

    /// [`kinds::RECORDING_HOLD`] from machine `from`: `{"id", "open": [names]}` →
    /// `{"held": [{"name", "by", "mine"}]}`. The lists it names are held for it (again,
    /// while it goes on saying so) unless another machine holds one or a desk on this
    /// machine has it open; those it held and names no more are let go. Each list held
    /// by another machine is marked in the recording's folder for the desks here
    /// ([`crate::recording::hold_mark`]).
    pub fn recording_hold(&self, from: &Peer, v: &Value) -> Result<Value, String> {
        use crate::recording as rec;
        let id = v["id"].as_str().unwrap_or("");
        let dir = self.recording_dir(id)?;
        let viewer = self.caller(from, v).role == "viewer";
        let open: Vec<String> = v["open"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n.as_str())
            .filter(|n| rec::edit_file(&format!("{}{n}{}", rec::EDIT_PREFIX, rec::EDIT_SUFFIX)))
            .map(str::to_owned)
            .take(64)
            .collect();
        let here = rec::locked(&dir);
        let mut holds = self.holds.lock_ok();
        // Those run out, and this machine's it names no more: let go.
        let gone: Vec<(String, String)> = holds
            .iter()
            .filter(|((i, n), (who, _, at))| {
                at.elapsed() >= rec::HOLD_FOR
                    || (i == id && *who == from.fingerprint && !open.contains(n))
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in gone {
            holds.remove(&k);
            if k.0 == id {
                rec::hold_clear(&dir, &k.1);
            } else if let Ok(d) = self.recording_dir(&k.0) {
                rec::hold_clear(&d, &k.1);
            }
        }
        if !viewer {
            for n in &open {
                let key = (id.to_owned(), n.clone());
                let free = holds
                    .get(&key)
                    .is_none_or(|(who, ..)| *who == from.fingerprint);
                if free && !here.contains(n) {
                    holds.insert(
                        key,
                        (from.fingerprint.clone(), from.name.clone(), Instant::now()),
                    );
                }
            }
        }
        let mut held: Vec<Value> = Vec::new();
        for ((i, n), (who, by, _)) in holds.iter() {
            if i == id {
                rec::hold_mark(&dir, n, by);
                held.push(json!({"name": n, "by": by, "mine": *who == from.fingerprint}));
            }
        }
        let me = self.name.lock_ok().clone();
        for n in here {
            held.push(json!({"name": n, "by": me, "mine": false}));
        }
        Ok(json!({"id": id, "held": held}))
    }

    /// [`kinds::RECORDING_PUT`] from machine `from`: its payload the JSON `{"id", "file",
    /// "token"?}`, a line end, then the file's bytes. Only a mix version's or an edit
    /// list's file of at most [`crate::recording::PUT_MAX`] bytes is taken
    /// ([`crate::recording::put`]); a read-only token's caller is refused. `{"id",
    /// "file", "bytes", "mtime_ms"}`. With `"remove": true` (and no bytes) that file is
    /// taken out of the recording instead: `{"id", "file", "removed"}`. With `"was":
    /// {"bytes", "mtime_ms"}` (as [`recording`](Self::recording) lists the file; `null`:
    /// no such file) it is refused when the recording has another copy now
    /// ([`crate::recording::CHANGED_SINCE`]). An edit list's file is refused while the
    /// list is open on another machine.
    pub fn recording_put(&self, from: &Peer, payload: &[u8]) -> Result<Value, String> {
        let at = payload
            .iter()
            .position(|&b| b == b'\n')
            .ok_or("the request: {\"id\", \"file\"}, a line end, then the file's bytes")?;
        let v: Value =
            serde_json::from_slice(&payload[..at]).map_err(|e| format!("the request: {e}"))?;
        let (id, file) = (
            v["id"].as_str().unwrap_or(""),
            v["file"].as_str().unwrap_or(""),
        );
        let bytes = &payload[at + 1..];
        crate::recording::put_ok(file, bytes.len() as u64)?;
        if self.caller(from, &v).role == "viewer" {
            return Err("a read-only token doesn't change a recording".into());
        }
        let dir = self.recording_dir(id)?;
        // An edit list open on another machine, or on this one, is that desk's alone:
        // nothing of it is written over or taken out from elsewhere.
        if let Some(name) = crate::recording::edit_name(file)
            && let Some(by) = self.held_elsewhere(from, id, name, &dir)
        {
            return Err(format!("the edit list {name} is open on {by}"));
        }
        // One made from another copy than the one here now is not written over it
        // (`"was"`: the copy it was made from, `null`: none). Checked and written in one
        // turn.
        let _turn = self.put_turn.lock_ok();
        if let Some(was) = v.get("was") {
            let was = was["bytes"].as_u64().zip(was["mtime_ms"].as_u64());
            if crate::recording::stamp(&dir, file) != was {
                return Err(format!("{file}: {}", crate::recording::CHANGED_SINCE));
            }
        }
        // (`"remove": true`: the file taken out of the recording.)
        if v["remove"] == true {
            let removed = crate::recording::take_out(&dir, file)?;
            return Ok(json!({"id": id, "file": file, "removed": removed}));
        }
        crate::recording::put(&dir, file, bytes)?;
        let ms = crate::recording::stamp(&dir, file).map(|(_, ms)| ms);
        Ok(json!({"id": id, "file": file, "bytes": bytes.len(), "mtime_ms": ms}))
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
        *u.stirred.lock_ok() = Instant::now();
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
            stirred: u.stirred.clone(),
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
                Ok((id, existing, entry)) => {
                    (u.state, u.item, u.existing, u.entry) = ("done", Some(id), existing, entry)
                }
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
/// The refusal of a play link (`idn.library.link`, `recording_link`, `proxy`) by a library
/// a program serves itself without [`LibraryServer::serve_links`]: there is a library,
/// it gives no links (no IDN Node behind it gives them either).
pub const NO_LINKS: &str = "this library serves no play links";

impl LibraryServer {
    /// The answer to a request of `from` when the program serves this library itself
    /// (its channel, [`serve`](Self::serve), or its streams): [`request`](Self::request)'s,
    /// a play link refused with [`NO_LINKS`] while none are served, anything else this
    /// library doesn't answer [`Reply::Unknown`].
    pub fn answer(&self, from: &Peer, kind: &str, payload: &[u8]) -> Reply {
        match self.request(from, kind, payload) {
            Some(r) => r,
            None if matches!(kind, kinds::LINK | kinds::RECORDING_LINK | kinds::PROXY) => {
                Reply::Error(NO_LINKS.into())
            }
            None => Reply::Unknown,
        }
    }
}

impl Handler for LibraryServer {
    fn on_request(&self, from: &Peer, kind: &str, payload: Vec<u8>) -> Reply {
        self.answer(from, kind, &payload)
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
    /// When a byte was last written ([`Upload::stirred`]).
    stirred: Arc<Mutex<Instant>>,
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
        *self.stirred.lock_ok() = Instant::now();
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

/// A change as the feed sends it: `{"seq", "kind", "id"}` and its detail's fields; a
/// set's change names its set as `"set"` too.
pub(crate) fn event_json(c: &index::Change) -> Value {
    let mut v = json!({"seq": c.seq, "kind": c.kind, "id": c.id});
    if c.kind == "set_changed" {
        v["set"] = json!(c.id);
    }
    if let Some(Value::Object(d)) = &c.detail {
        for (k, x) in d {
            if !matches!(k.as_str(), "seq" | "kind" | "id") {
                v[k] = x.clone();
            }
        }
    }
    v
}

/// A pins request's `kinds`: `{SET: [kinds]}` (none given: none).
fn pin_kinds_of(v: &Value) -> Result<BTreeMap<String, Vec<String>>, String> {
    const WHAT: &str = "kinds: {SET: [an entry's kind, …]}";
    match v {
        Value::Null => Ok(BTreeMap::new()),
        Value::Object(m) => m
            .iter()
            .map(|(s, k)| -> Result<(String, Vec<String>), &'static str> {
                let k = k.as_array().ok_or(WHAT)?;
                let k = k
                    .iter()
                    .map(|x| x.as_str().map(str::to_owned).ok_or(WHAT))
                    .collect::<Result<Vec<String>, &str>>()?;
                Ok((s.clone(), k))
            })
            .collect::<Result<_, &str>>()
            .map_err(str::to_owned),
        _ => Err(WHAT.into()),
    }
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
/// (`files`). A place out of reach is tried again a little later, said once. A pass asked
/// for at once ([`SyncWake`]) runs at once, whatever the times say: the files' after the
/// index's.
fn sync_loop(
    lib: std::sync::Weak<LibraryServer>,
    stop: Arc<AtomicBool>,
    files: bool,
    wake: &SyncWake,
) {
    let mut last_look: Option<Instant> = None;
    let mut sent_seq = 0;
    let mut pending: Option<Instant> = None;
    let mut not_before = Instant::now();
    let mut said = String::new();
    while !stop.load(Ordering::Relaxed) {
        let asked = wake.wait(files, Duration::from_millis(500));
        let Some(s) = lib.upgrade() else { return };
        if asked.is_none() && Instant::now() < not_before {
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
            let due = asked.is_some()
                || last_look.is_none_or(|t| t.elapsed() >= crate::sync::LOOK_EVERY)
                || pending.is_some_and(|t| t.elapsed() >= crate::sync::SEND_AFTER);
            if !due {
                continue;
            }
            pending = None;
            sent_seq = seq;
            last_look = Some(Instant::now());
            s.sync.step(&s.index, &|ix| s.saved(ix))
        };
        if let Some(n) = asked {
            wake.done(files, n, r.as_ref().err().map(ToString::to_string));
        }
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

/// Passes of the sync asked for at once ([`LibraryServer::sync_now`]), and how far the
/// sync's two loops have come with them.
#[derive(Default)]
struct SyncWake {
    now: Mutex<NowAsked>,
    moved: Condvar,
}

/// [`SyncWake`]'s numbers: each ask is numbered; a loop's pass serves every ask made
/// before it started.
#[derive(Default)]
struct NowAsked {
    /// The newest ask's number.
    asked: u64,
    /// The newest ask an index pass, and a files pass after it, has been run for.
    index: u64,
    files: u64,
    /// The last failed pass run for an ask: the ask's number and why.
    failed: Option<(u64, String)>,
}

impl SyncWake {
    /// Waits up to `most` for a pass asked of this loop (`files`: the files', which comes
    /// once the index's for the same ask has run); the newest ask it serves, if one waits.
    fn wait(&self, files: bool, most: Duration) -> Option<u64> {
        let due = |n: &NowAsked| {
            let (done, upto) = if files {
                (n.files, n.index)
            } else {
                (n.index, n.asked)
            };
            (upto > done).then_some(upto)
        };
        let mut n = self.now.lock_ok();
        if due(&n).is_none() {
            n = self
                .moved
                .wait_timeout(n, most)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        due(&n)
    }

    /// A pass of this loop (`files`) run for the asks up to `upto` finished (`failed`:
    /// why it didn't).
    fn done(&self, files: bool, upto: u64, failed: Option<String>) {
        let mut n = self.now.lock_ok();
        if files {
            n.files = n.files.max(upto);
        } else {
            n.index = n.index.max(upto);
        }
        if let Some(e) = failed {
            n.failed = Some((upto, e));
        }
        self.moved.notify_all();
    }

    /// Asks for a pass of each loop at once and waits up to `most` for both: `Ok` once
    /// they finished, else why not (one failed, or not finished in time).
    fn ask(&self, most: Duration, stop: &AtomicBool) -> Result<(), String> {
        let end = Instant::now() + most;
        let mut n = self.now.lock_ok();
        n.asked += 1;
        let want = n.asked;
        self.moved.notify_all();
        loop {
            if let Some((at, e)) = &n.failed
                && *at >= want
            {
                return Err(format!("sync: {e}"));
            }
            if n.files >= want {
                return Ok(());
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || stop.load(Ordering::Relaxed) {
                return Err(format!(
                    "sync_now: the pass hadn't finished within {} s (it goes on)",
                    most.as_secs()
                ));
            }
            n = self
                .moved
                .wait_timeout(n, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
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
    let mut no_names: std::collections::BTreeSet<String> = Default::default();
    // (Files probed since the preview copies were last told: told once all are.)
    let mut probed = false;
    let mut probe_waits = make::ProbeWaits::default();
    // (When the programs thumbnails need were last looked for.)
    let mut thumbs_looked: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let Some(s) = lib.upgrade() else { return };
        if last_scan.elapsed() >= RESCAN_EVERY {
            // Recordings a killed desk left: their headers put right first, so the look
            // takes in their whole length.
            for line in crate::recording::finish_abandoned_in(&s.dir) {
                idn_open_protocol::log::log(&format!("library: {line}"));
            }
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
            probe_waits.retain(|id| ix.known(id));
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
        // A font that has no names yet (one added before they were read at once): read
        // from its file, one at a time, outside the lock. One that can't be read is not
        // tried again while this runs.
        let nameless = s
            .index
            .lock_ok()
            .items()
            .find(|e| e.kind == "font" && e.font.is_none() && !e.away && !no_names.contains(&e.id))
            .map(|e| (e.id.clone(), e.path.clone(), e.size, e.mtime));
        if let Some((id, path, size, mtime)) = nameless {
            let file = s.index.lock_ok().full(&path).unwrap_or_default();
            match crate::filekinds::font_names(&file) {
                Some(n) => {
                    let mut ix = s.index.lock_ok();
                    if let Some(e) = ix.items.get_mut(&id)
                        && (e.size, e.mtime) == (size, mtime)
                        && e.font.is_none()
                    {
                        e.font = Some(n);
                        ix.note("changed", &id);
                        s.touched(&ix);
                    }
                }
                None => {
                    no_names.insert(id);
                }
            }
            continue;
        }
        // One file probed at a time (a host that reads facts), outside the locks. One whose
        // `ffprobe` ran out of time (a slow share, a disk spinning up) waits, longer each
        // time, rather than being kept without details.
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
                            && !probe_waits.waiting(&e.id, (e.size, e.mtime))
                    })
                    .map(|e| (e.id.clone(), e.path.clone(), e.size, e.mtime))
            };
            if let Some((id, path, size, mtime)) = todo {
                let file = s.index.lock_ok().full(&path).unwrap_or_default();
                drop(s);
                make::forget_probe_timeout();
                let got = p(&file);
                let timed_out = got.is_none() && make::probe_timed_out();
                let Some(s) = lib.upgrade() else { return };
                if timed_out {
                    probe_waits.timed_out(&id, (size, mtime));
                    continue;
                }
                probe_waits.probed(&id);
                let f = got.unwrap_or(Value::Null);
                {
                    let mut facts = s.facts.lock_ok();
                    // A preview copy and a thumbnail of the file as it was: gone (under
                    // the same hold as a copy made here is put in place).
                    if let Some((_, _, o)) = facts.insert(id.clone(), (size, mtime, f)) {
                        forget_made_here(&s.dir, &id, &o);
                    }
                }
                s.facts_dirty.store(true, Ordering::Relaxed);
                // (Written with the index, at most every SAVE_EVERY.)
                if s.saved_at.lock_ok().elapsed() >= SAVE_EVERY {
                    s.save_facts();
                }
                let mut ix = s.index.lock_ok();
                ix.note_changed(&id);
                s.touched(&ix);
                probed = true;
                continue;
            }
        }
        // One thumbnail made at a time once the files are probed (a host that makes them,
        // [`LibraryServer::make_thumbnails`]), outside the locks; the programs looked for
        // again every RESCAN_EVERY.
        if s.thumbs_on.load(Ordering::Relaxed) {
            if s.thumbs_recheck.swap(false, Ordering::Relaxed)
                || thumbs_looked.is_none_or(|t| t.elapsed() >= RESCAN_EVERY)
            {
                thumbs_looked = Some(Instant::now());
                let _ = s.thumbs_ready();
            }
            let next = if s.thumbs_waiting.lock_ok().is_none() {
                s.next_thumb()
            } else {
                None
            };
            if let Some(j) = next {
                let to = super::thumb_file(&s.dir, &j.id);
                let maker = s.thumb_maker.lock_ok().clone();
                drop(s);
                let made = match maker {
                    Some(m) => m(j.path.as_path(), j.kind, j.duration, to.as_path(), &stop),
                    None => make::thumbnail(&j.path, j.kind, j.duration, &to, &stop),
                };
                let Some(s) = lib.upgrade() else { return };
                // (Stopped part way: made at the next start.)
                if !stop.load(Ordering::Relaxed) {
                    s.thumb_made(&j.id, j.file, made);
                }
                continue;
            }
        }
        // Files probed: the preview copies made here planned again now, not at their next
        // look.
        if std::mem::take(&mut probed)
            && let Some(c) = s.copies.get()
        {
            s.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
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

/// An item whose thumbnail is to be made here ([`LibraryServer::make_thumbnails`]): its
/// id, its file, its kind (by its file's ending), its length, and the file it was probed
/// as (size, time).
struct ThumbJob {
    id: String,
    path: PathBuf,
    kind: &'static str,
    duration: Option<f64>,
    file: (u64, u64),
}

/// What was made here of item `id` whose facts were `f` (a preview copy, a thumbnail),
/// removed: the item gone, or its file changed (its facts read again).
fn forget_made_here(dir: &Path, id: &str, f: &Value) {
    if !f["proxy"].is_null() {
        let _ = std::fs::remove_file(super::proxy_file(dir, id));
    }
    if f["thumb"] == true {
        let _ = std::fs::remove_file(super::thumb_file(dir, id));
    }
}

/// The prober's facts of a file of `size` bytes and time `mtime`, as a [`CopyStore`] gives
/// them: `{"size", "modified", …}`.
fn copy_facts(size: u64, mtime: u64, f: &Value) -> Value {
    let mut v = if f.is_object() { f.clone() } else { json!({}) };
    v["size"] = json!(size);
    v["modified"] = json!(mtime);
    v
}

/// The facts of a library making its preview copies here: the prober's, a copy's state
/// kept with them (in `facts.json`, gone with them when the file changes). Held weakly:
/// a library dropped while a copy is made isn't kept open by it.
struct HostFacts(Weak<LibraryServer>);

impl CopyStore for HostFacts {
    fn facts(&self, id: &str) -> Value {
        let Some(s) = self.0.upgrade() else {
            return Value::Null;
        };
        let facts = s.facts.lock_ok();
        facts
            .get(id)
            .map_or(Value::Null, |(size, mtime, f)| copy_facts(*size, *mtime, f))
    }

    fn set_proxy(
        &self,
        id: &str,
        file: (u64, u64),
        v: Value,
        place: Option<make::Place<'_>>,
    ) -> bool {
        let Some(s) = self.0.upgrade() else {
            return false;
        };
        {
            let mut facts = s.facts.lock_ok();
            let Some((size, mtime, f)) = facts.get_mut(id) else {
                return false;
            };
            if (*size, *mtime) != file {
                return false;
            }
            if !f.is_object() {
                *f = json!({});
            }
            f["proxy"] = make::placed(v, place);
        }
        s.facts_dirty.store(true, Ordering::Relaxed);
        // (Told on the feed and in the catalog as the facts are; written with them.)
        let mut ix = s.index.lock_ok();
        ix.note_changed(id);
        s.touched(&ix);
        true
    }
}

/// The preview copies made here ([`LibraryServer::make_previews`]): while on, the programs
/// looked for and the videos planned every [`RESCAN_EVERY`] (at once when the settings
/// change), then made one at a time; until the library closes.
fn previews_loop(lib: Weak<LibraryServer>, copies: Arc<Copies>) {
    copies.sweep_parts();
    let store = HostFacts(lib.clone());
    let mut planned: Option<Instant> = None;
    loop {
        let Some(s) = lib.upgrade() else { return };
        if s.stop.load(Ordering::Relaxed) {
            return;
        }
        if !s.previews_on.load(Ordering::Relaxed) {
            drop(s);
            planned = None;
            copies.clear();
            copies.idle(Duration::from_secs(1));
            continue;
        }
        if s.previews_replan.swap(false, Ordering::Relaxed) {
            planned = None;
        }
        if planned.is_none_or(|t| t.elapsed() >= RESCAN_EVERY) {
            planned = Some(Instant::now());
            if s.previews_ready(&copies).is_ok() {
                s.plan_previews(&copies, &store);
            } else {
                copies.clear();
            }
        }
        drop(s);
        if !copies.next(&store) {
            copies.idle(Duration::from_secs(1));
        }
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
        // (What the background found is written by the end at the latest: the end comes
        // on a background thread when that held the last reference just then.)
        idn_common::testing::wait_for("the facts' file", Duration::from_secs(5), || {
            dir.join(META_DIR).join(FACTS_FILE).is_file()
        });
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
    /// again by the same machine is that upload (so is one whose push stalled, not one
    /// still arriving), a newer push takes over from one not yet ended, and a failure of
    /// the library's own side is not a cut.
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

        // Still receiving, its push alive: the same file offered again is an upload of its
        // own. Its push stalled (no byte for a while): that upload, from its 500 bytes.
        assert_ne!(offer(&a, 1000), token);
        {
            let mut ups = s.uploads.lock_ok();
            let u = ups.get_mut(&token).unwrap();
            *u.stirred.lock_ok() = Instant::now()
                .checked_sub(UPLOAD_STALLED + Duration::from_secs(1))
                .unwrap();
        }
        assert_eq!(offer(&a, 1000), token);
        assert_eq!(at(), ("waiting".to_owned(), Some(500)));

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

    /// What a test's prober says: 60 s at 1080 lines, a short one 480 lines, a picture no
    /// length.
    fn test_prober() -> Prober {
        Arc::new(|p: &Path| {
            Some(match p.file_name()?.to_str()? {
                "Short.mp4" => json!({"duration": 60.0, "width": 640, "height": 480}),
                "Slide.png" => json!({"width": 1920, "height": 1080}),
                _ => json!({"duration": 60.0, "width": 1920, "height": 1080}),
            })
        })
    }

    /// A stand-in for ffmpeg: writes "copy", or fails as told, or (`hold`) waits until it
    /// is told to stop; counts its runs.
    struct StandIn {
        runs: Arc<AtomicU64>,
        fail: Arc<Mutex<Option<make::CopyFailed>>>,
        hold: Arc<AtomicBool>,
        held: Arc<AtomicBool>,
    }

    fn stand_in(s: &Arc<LibraryServer>) -> StandIn {
        let si = StandIn {
            runs: Arc::default(),
            fail: Arc::default(),
            hold: Arc::default(),
            held: Arc::default(),
        };
        let (runs, fail, hold, held) = (
            si.runs.clone(),
            si.fail.clone(),
            si.hold.clone(),
            si.held.clone(),
        );
        let maker: make::CopyMaker = Arc::new(
            move |_from: &Path, to: &Path, plan: &make::CopyPlan, stop: &AtomicBool| {
                runs.fetch_add(1, Ordering::SeqCst);
                assert!(plan.limit >= Duration::from_secs(300));
                if hold.load(Ordering::SeqCst) {
                    // (Part of it made so far.)
                    let _ = std::fs::write(to, b"part");
                    held.store(true, Ordering::SeqCst);
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    return Err(make::CopyFailed {
                        error: "stopped".into(),
                        again: true,
                    });
                }
                if let Some(x) = fail.lock_ok().take() {
                    return Err(x);
                }
                std::fs::write(to, b"copy").map_err(|e| make::CopyFailed {
                    error: e.to_string(),
                    again: true,
                })
            },
        );
        s.copies
            .get_or_init(|| Arc::new(Copies::new(&s.dir, s.stop.clone())))
            .set_maker(maker);
        si
    }

    /// Waits until the prober has read every item's facts.
    fn probed_all(s: &LibraryServer) {
        assert!(
            idn_common::testing::wait_until(Duration::from_secs(10), || {
                let facts = s.facts.lock_ok();
                let ix = s.index.lock_ok();
                ix.items().all(|e| {
                    facts
                        .get(&e.id)
                        .is_some_and(|(sz, mt, _)| (*sz, *mt) == (e.size, e.mtime))
                })
            }),
            "never probed"
        );
    }

    fn proxy_of(s: &LibraryServer, id: &str) -> Value {
        s.item(id)
            .and_then(|i| i.proxy)
            .map_or(Value::Null, |p| p.to_json())
    }

    /// A library a program serves itself makes its own preview copies once asked: a video
    /// higher than a copy gets one (in the catalog, answered by `idn.library.proxy` with
    /// its size, its file to serve), a small one is its own preview, a picture gets none.
    /// Made again for other settings, and when the video's file changes (the old copy gone
    /// with its facts).
    #[test]
    fn an_item_is_found_by_the_path_of_a_file_just_put_there() {
        let base = idn_common::testing::TempDir::new("lib-id-at");
        let dir = base.join("library");
        std::fs::create_dir_all(dir.join("Exports/Sunday")).unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        assert!(s.id_at("Exports/Sunday/main.wav").is_none());
        assert!(s.id_at("../outside.wav").is_none());
        std::fs::write(dir.join("Exports/Sunday/main.wav"), b"the mix").unwrap();
        // Not looked at yet: found all the same, by the item request too.
        let id = s.id_at("Exports/Sunday/main.wav").unwrap();
        assert_eq!(s.id_of("Exports/Sunday/main.wav"), Some(id.clone()));
        let peer = Peer {
            fingerprint: "f".into(),
            name: "Presenter".into(),
            kind: "app".into(),
        };
        let ask = json!({"path": "Exports/Sunday/main.wav"}).to_string();
        let Some(Reply::Ok(b)) = s.request(&peer, kinds::ITEM, ask.as_bytes()) else {
            panic!("no answer")
        };
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(
            (v["id"].as_str(), v["local_only"].as_bool()),
            (Some(id.as_str()), Some(true))
        );
        drop(s);
    }

    #[test]
    fn a_hosted_library_makes_its_own_preview_copies() {
        let base = idn_common::testing::TempDir::new("lib-host-copies");
        let dir = base.join("library");
        std::fs::create_dir_all(dir.join("Sunday")).unwrap();
        std::fs::write(dir.join("Sunday/Talk.mp4"), b"a long talk").unwrap();
        std::fs::write(dir.join("Short.mp4"), b"small").unwrap();
        std::fs::write(dir.join("Slide.png"), b"a picture").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        s.set_prober(test_prober());
        let si = stand_in(&s);
        let runs = || si.runs.load(Ordering::SeqCst);
        let (talk, short, slide) = (
            s.id_of("Sunday/Talk.mp4").unwrap(),
            s.id_of("Short.mp4").unwrap(),
            s.id_of("Slide.png").unwrap(),
        );
        probed_all(&s);
        assert!(s.preview_maker().is_none());
        s.make_previews(true).unwrap();
        assert_eq!(s.preview_maker(), Some(Ok(())));
        let ready = |height: u64| {
            idn_common::testing::wait_until(Duration::from_secs(10), || {
                let p = proxy_of(&s, &talk);
                p["state"] == "ready" && p["height"] == height
            })
        };
        assert!(ready(540), "{}", proxy_of(&s, &talk));
        assert_eq!(runs(), 1);
        assert_eq!(
            proxy_of(&s, &talk),
            json!({"state": "ready", "size": 4, "height": 540})
        );
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(5),
            || proxy_of(&s, &short) == json!({"state": "none"})
        ));
        assert!(proxy_of(&s, &slide).is_null());
        let at = s.preview_file(&talk).unwrap();
        assert_eq!(at, crate::proxy_file(&dir, &talk));
        assert_eq!(std::fs::read(&at).unwrap(), b"copy");
        assert!(s.preview_file(&short).is_none());
        // Fetched by its own file id; the item's own stays the item.
        assert_eq!(s.file(&format!("{PROXY_PREFIX}{talk}")), Some(at.clone()));
        assert!(s.file(&format!("{PROXY_PREFIX}{short}")).is_none());
        assert_eq!(
            s.file(&format!("{FILE_PREFIX}{talk}")),
            Some(dir.join("Sunday/Talk.mp4"))
        );
        // In the catalog; answered with its size, no link; the settings say who makes them.
        assert_eq!(
            s.catalog()
                .item(&talk)
                .unwrap()
                .proxy
                .as_ref()
                .unwrap()
                .state,
            "ready"
        );
        let peer = Peer {
            fingerprint: "f".into(),
            name: "Presenter".into(),
            kind: "app".into(),
        };
        let Some(Reply::Ok(b)) = s.request(&peer, kinds::PROXY, talk.as_bytes()) else {
            panic!("no answer")
        };
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v, json!({"state": "ready", "size": 4, "height": 540}));
        assert!(matches!(
            s.request(&peer, kinds::PROXY, short.as_bytes()),
            Some(Reply::Error(e)) if e.contains("no preview copy")
        ));
        assert_eq!(
            s.space()["previews"],
            json!({"on": true, "height": 540, "kbps": 1500, "made_here": true})
        );
        // Other settings: made again.
        let p = s.set_previews(&json!({"height": 720})).unwrap();
        assert_eq!(
            (p["height"].as_u64(), p["made_here"].as_bool()),
            (Some(720), Some(true))
        );
        assert!(ready(720), "{}", proxy_of(&s, &talk));
        assert_eq!(runs(), 2);
        // Its file changed: the old copy gone with its facts, made again once probed.
        std::fs::write(dir.join("Sunday/Talk.mp4"), b"a longer talk now").unwrap();
        s.rescan();
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            || runs() == 3 && proxy_of(&s, &talk)["state"] == "ready"
        ));
        assert_eq!(std::fs::read(&at).unwrap(), b"copy");
        s.close().unwrap();
        // Kept with the facts.
        assert_eq!(load_facts(&dir)[&talk].2["proxy"]["state"], "ready");
    }

    /// A copy made here removed while the library was closed is made again at the next
    /// start, not left told ready; one removed while it is open is not served, no longer
    /// told ready, and made again at once.
    #[test]
    fn a_hosted_copy_removed_is_made_again() {
        let base = idn_common::testing::TempDir::new("lib-host-copy-gone");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
        let open = || {
            let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
            s.set_prober(test_prober());
            let si = stand_in(&s);
            (s, si)
        };
        let (s, si) = open();
        let talk = s.id_of("Talk.mp4").unwrap();
        probed_all(&s);
        s.make_previews(true).unwrap();
        assert!(
            idn_common::testing::wait_until(Duration::from_secs(10), || {
                proxy_of(&s, &talk)["state"] == "ready"
            }),
            "{}",
            proxy_of(&s, &talk)
        );
        assert_eq!(si.runs.load(Ordering::SeqCst), 1);
        s.close().unwrap();
        // Removed while closed: made again at the start.
        let at = crate::proxy_file(&dir, &talk);
        std::fs::remove_file(&at).unwrap();
        let (s, si) = open();
        probed_all(&s);
        s.make_previews(true).unwrap();
        assert!(
            idn_common::testing::wait_until(Duration::from_secs(10), || {
                si.runs.load(Ordering::SeqCst) == 1 && proxy_of(&s, &talk)["state"] == "ready"
            }),
            "{}",
            proxy_of(&s, &talk)
        );
        assert_eq!(std::fs::read(&at).unwrap(), b"copy");
        // Removed while open: not served, not told ready, made again.
        std::fs::remove_file(&at).unwrap();
        assert!(s.preview_file(&talk).is_none());
        assert_ne!(
            s.facts.lock_ok()[&talk].2["proxy"]["state"],
            "ready",
            "still told ready"
        );
        assert!(
            idn_common::testing::wait_until(Duration::from_secs(10), || {
                si.runs.load(Ordering::SeqCst) == 2 && proxy_of(&s, &talk)["state"] == "ready"
            }),
            "{}",
            proxy_of(&s, &talk)
        );
        assert_eq!(s.preview_file(&talk), Some(at.clone()));
        s.close().unwrap();
    }

    /// A copy that ran out of time is failed with its wait (an hour first), made once the
    /// wait is over; one under way when the library closes is stopped at once and left
    /// `making` (made again at the next start). Copies off in the settings: none made.
    /// Turned off here: not made here, the settings say nothing of it.
    #[test]
    fn hosted_copies_wait_retry_and_stop_at_close() {
        let base = idn_common::testing::TempDir::new("lib-host-copies-stop");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Long.mp4"), b"a long one").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        s.set_prober(test_prober());
        let si = stand_in(&s);
        let runs = || si.runs.load(Ordering::SeqCst);
        let long = s.id_of("Long.mp4").unwrap();
        probed_all(&s);
        // Off in the settings: none made.
        s.set_previews(&json!({"on": false})).unwrap();
        s.make_previews(true).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(runs(), 0);
        assert!(proxy_of(&s, &long).is_null());
        // On, and out of time: failed, tried again after its wait.
        *si.fail.lock_ok() = Some(make::CopyFailed {
            error: "ffmpeg didn't finish within 390 s: stopped".into(),
            again: true,
        });
        s.set_previews(&json!({"on": true})).unwrap();
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            || proxy_of(&s, &long)["state"] == "failed"
        ));
        let p = s.facts.lock_ok()[&long].2["proxy"].clone();
        let wait = p["retry_at"].as_u64().unwrap() - idn_common::epoch::secs();
        assert!((3590..=3600).contains(&wait), "{p}");
        assert_eq!(p["tries"], 1);
        assert_eq!(
            proxy_of(&s, &long),
            json!({"state": "failed", "error": "ffmpeg didn't finish within 390 s: stopped"})
        );
        s.set_previews(&json!({})).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(runs(), 1, "waiting");
        // Its wait over (as if an hour went by): made.
        s.facts.lock_ok().get_mut(&long).unwrap().2["proxy"]["retry_at"] = json!(1);
        s.set_previews(&json!({})).unwrap();
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            || proxy_of(&s, &long)["state"] == "ready"
        ));
        assert_eq!(runs(), 2);
        // Made again for other settings, held until the library closes: stopped at once,
        // left `making`, no copy left half made.
        si.hold.store(true, Ordering::SeqCst);
        s.set_previews(&json!({"kbps": 800})).unwrap();
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            || si.held.load(Ordering::SeqCst)
        ));
        // Being made: the bytes made so far.
        assert_eq!(proxy_of(&s, &long), json!({"state": "making", "size": 4}));
        let t0 = Instant::now();
        s.close().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        let p = load_facts(&dir)[&long].2["proxy"].clone();
        assert_eq!(
            (&p["state"], &p["made_for"]),
            (&json!("making"), &json!([540, 800])),
            "{p}"
        );
        assert!(
            p["part"].as_str().is_some_and(|n| n.ends_with(".part")),
            "{p}"
        );
        let parts = std::fs::read_dir(dir.join(META_DIR).join(crate::proxy::DIR))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(parts, 0);
        // Turned off here: the settings say nothing of who makes them.
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        s.make_previews(false).unwrap();
        assert!(s.preview_maker().is_none());
        assert!(s.space()["previews"]["made_here"].is_null());
        // (Not turned on in this run: `idn.library.proxy` is left to the IDN Node.)
        let peer = Peer {
            fingerprint: "f".into(),
            name: "Presenter".into(),
            kind: "app".into(),
        };
        assert!(s.request(&peer, kinds::PROXY, long.as_bytes()).is_none());
    }

    /// Without ffmpeg on this machine: turning copies on says which program is missing,
    /// and so do the settings; none is attempted. (Nothing to check where ffmpeg is.)
    #[test]
    fn a_missing_ffmpeg_is_named_when_copies_are_turned_on() {
        if idn_common::paths::find_program("ffmpeg", true).is_some() {
            return;
        }
        let base = idn_common::testing::TempDir::new("lib-host-copies-noff");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        s.set_prober(test_prober());
        let e = s.make_previews(true).unwrap_err();
        assert!(e.starts_with("no ffmpeg in IDN's programs folder"), "{e}");
        assert_eq!(s.preview_maker(), Some(Err(e.clone())));
        let p = s.space()["previews"].clone();
        assert_eq!(
            (p["made_here"].as_bool(), p["error"].as_str()),
            (Some(true), Some(e.as_str()))
        );
        probed_all(&s);
        std::thread::sleep(Duration::from_millis(1500));
        let id = s.id_of("Talk.mp4").unwrap();
        assert!(proxy_of(&s, &id).is_null());
        // Thumbnails the same: the program named, and none attempted.
        let e = s.make_thumbnails(true).unwrap_err();
        assert!(e.starts_with("no ffmpeg in IDN's programs folder"), "{e}");
        assert_eq!(s.thumbnail_maker(), Some(Err(e.clone())));
        assert_eq!(
            s.space()["thumbnails"],
            json!({"made_here": true, "error": e})
        );
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!s.item(&id).unwrap().thumb);
        assert!(s.facts.lock_ok()[&id].2["thumb"].is_null());
    }

    /// A stand-in for ffmpeg's thumbnails: writes "jpeg"; counts its runs.
    fn thumb_stand_in(s: &LibraryServer) -> Arc<AtomicU64> {
        let runs = Arc::new(AtomicU64::new(0));
        let r = runs.clone();
        let maker: make::ThumbMaker = Arc::new(
            move |_from: &Path, kind: &str, _d: Option<f64>, to: &Path, _stop: &AtomicBool| {
                r.fetch_add(1, Ordering::SeqCst);
                assert!(kind == "video" || kind == "picture", "{kind}");
                std::fs::create_dir_all(to.parent().unwrap()).is_ok()
                    && std::fs::write(to, b"jpeg").is_ok()
            },
        );
        *s.thumb_maker.lock_ok() = Some(maker);
        runs
    }

    fn peer() -> Peer {
        Peer {
            fingerprint: "f".into(),
            name: "Presenter".into(),
            kind: "app".into(),
        }
    }

    /// A library a program serves itself makes its own thumbnails once asked: a video's
    /// and a picture's, none of a sound file without a cover; in the catalog (`thumb`),
    /// answered by `idn.library.thumb`, kept by the item's id. Made again when the item's
    /// file changes. Not asked: none, and `idn.library.thumb` is left to the IDN Node.
    #[test]
    fn a_hosted_library_makes_its_own_thumbnails() {
        let base = idn_common::testing::TempDir::new("lib-host-thumbs");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
        std::fs::write(dir.join("Slide.png"), b"a picture").unwrap();
        std::fs::write(dir.join("Song.mp3"), b"a song").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        s.set_prober(test_prober());
        let runs = thumb_stand_in(&s);
        let runs = || runs.load(Ordering::SeqCst);
        let (talk, slide, song) = (
            s.id_of("Talk.mp4").unwrap(),
            s.id_of("Slide.png").unwrap(),
            s.id_of("Song.mp3").unwrap(),
        );
        probed_all(&s);
        assert!(s.thumbnail_maker().is_none());
        assert!(s.request(&peer(), kinds::THUMB, talk.as_bytes()).is_none());
        assert!(s.space()["thumbnails"].is_null());
        s.make_thumbnails(true).unwrap();
        assert_eq!(s.thumbnail_maker(), Some(Ok(())));
        assert_eq!(s.space()["thumbnails"], json!({"made_here": true}));
        let thumbed = |id: &str| s.item(id).is_some_and(|i| i.thumb);
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            || thumbed(&talk) && thumbed(&slide)
        ));
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(runs(), 2);
        assert!(!thumbed(&song));
        let at = s.thumbnail_file(&talk).unwrap();
        assert_eq!(at, crate::thumb_file(&dir, &talk));
        assert!(s.thumbnail_file(&song).is_none());
        let Some(Reply::Ok(b)) = s.request(&peer(), kinds::THUMB, talk.as_bytes()) else {
            panic!("no thumbnail")
        };
        assert_eq!(b, b"jpeg");
        assert!(matches!(
            s.request(&peer(), kinds::THUMB, song.as_bytes()),
            Some(Reply::Error(e)) if e == "no thumbnail"
        ));
        assert!(matches!(
            s.request(&peer(), kinds::THUMB, b"no-such-id"),
            Some(Reply::Error(e)) if e == "no such item"
        ));
        // Its file changed: made again once probed.
        std::fs::write(dir.join("Talk.mp4"), b"a longer talk now").unwrap();
        s.rescan();
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            || runs() == 3 && thumbed(&talk)
        ));
        // Off: the settings say nothing of it; those made stay.
        s.make_thumbnails(false).unwrap();
        assert!(s.thumbnail_maker().is_none());
        assert!(s.space()["thumbnails"].is_null());
        assert!(at.is_file());
        s.close().unwrap();
        assert_eq!(load_facts(&dir)[&talk].2["thumb"], true);
    }

    /// A probe that runs out of time is not kept as an item without details: it waits
    /// (20 s at first, longer each time), the other files probed meanwhile.
    #[test]
    fn a_hosted_probe_out_of_time_waits() {
        let base = idn_common::testing::TempDir::new("lib-host-probe-wait");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Slow.mp4"), b"on a slow share").unwrap();
        std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let slow_asks = Arc::new(AtomicU64::new(0));
        let asks = slow_asks.clone();
        let inner = test_prober();
        s.set_prober(Arc::new(move |p: &Path| {
            if p.ends_with("Slow.mp4") {
                asks.fetch_add(1, Ordering::SeqCst);
                make::probe_ran_out();
                return None;
            }
            inner(p)
        }));
        let (slow, talk) = (s.id_of("Slow.mp4").unwrap(), s.id_of("Talk.mp4").unwrap());
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            || s.facts.lock_ok().contains_key(&talk) && slow_asks.load(Ordering::SeqCst) == 1
        ));
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(slow_asks.load(Ordering::SeqCst), 1, "asked again at once");
        assert!(!s.facts.lock_ok().contains_key(&slow));
        assert_eq!(s.item(&talk).unwrap().duration, Some(60.0));
        assert_eq!(s.item(&slow).unwrap().duration, None);
    }

    /// An HTTP request to `addr`: the answer's head (status line and headers) and body.
    fn http(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        range: Option<&str>,
    ) -> (String, Vec<u8>) {
        use std::io::{Read as _, Write as _};
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
        if let Some(r) = range {
            req.push_str(&format!("Range: {r}\r\n"));
        }
        req.push_str("Connection: close\r\n\r\n");
        c.write_all(req.as_bytes()).unwrap();
        let mut b = Vec::new();
        c.read_to_end(&mut b).unwrap();
        let at = b
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("an answer's head");
        (
            String::from_utf8_lossy(&b[..at]).into_owned(),
            b[at + 4..].to_vec(),
        )
    }

    /// With links served, `idn.library.link`, `recording_link` and `proxy` from a library
    /// a program serves itself answer links as an IDN Node's library does, played over
    /// plain HTTP with byte ranges (a range, a HEAD, past the end, a token never given).
    /// Not served: left to the IDN Node, as before. Its port free once the library closes.
    #[test]
    fn a_hosted_library_serves_play_links() {
        let base = idn_common::testing::TempDir::new("lib-host-links");
        let dir = base.join("library");
        std::fs::create_dir_all(dir.join("Sunday")).unwrap();
        let bytes: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        std::fs::write(dir.join("Sunday/Welcome Talk.mp4"), &bytes).unwrap();
        let rec = crate::recording::fake(&dir, "Sunday", 48);
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let talk = s.id_of("Sunday/Welcome Talk.mp4").unwrap();
        let take = s.id_of("Recordings/Sunday").unwrap();
        let rec_ask = json!({"id": take, "file": "01 Vox.wav"}).to_string();
        // Not served: left to the IDN Node; served by its program alone, refused as no
        // links served (not as no library).
        for (kind, payload) in [
            (kinds::LINK, talk.as_bytes()),
            (kinds::PROXY, talk.as_bytes()),
            (kinds::RECORDING_LINK, rec_ask.as_bytes()),
        ] {
            assert!(s.request(&peer(), kind, payload).is_none(), "{kind}");
            assert!(
                matches!(s.answer(&peer(), kind, payload), Reply::Error(e) if e == NO_LINKS),
                "{kind}"
            );
        }
        assert!(matches!(
            s.answer(&peer(), "idn.library.no_such_kind", b""),
            Reply::Unknown
        ));
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let spare = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert_eq!(
            s.serve_links(spare(), "ftp://somewhere")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        s.serve_links(l, &format!("http://{addr}/")).unwrap();
        assert_eq!(
            s.serve_links(spare(), &format!("http://{addr}"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        let ask = |kind: &str, payload: &[u8]| -> Value {
            match s.request(&peer(), kind, payload) {
                Some(Reply::Ok(b)) => serde_json::from_slice(&b).unwrap(),
                other => panic!("{kind}: {other:?}"),
            }
        };
        let v = ask(kinds::LINK, talk.as_bytes());
        let url = v["url"].as_str().unwrap().to_owned();
        let start = format!("http://{addr}");
        assert!(url.starts_with(&format!("{start}/lib/")), "{url}");
        assert!(url.ends_with("/Welcome%20Talk.mp4"), "{url}");
        let life = crate::LINK_LIFE.as_secs();
        assert!(
            v["expires"]
                .as_u64()
                .unwrap()
                .abs_diff(idn_common::epoch::secs() + life)
                <= 5,
            "{v}"
        );
        let path = url.strip_prefix(&start).unwrap().to_owned();
        // A range; a HEAD, the whole length; past the end.
        let (head, body) = http(addr, "GET", &path, Some("bytes=10-19"));
        assert!(head.starts_with("HTTP/1.1 206"), "{head}");
        assert!(head.contains("Content-Range: bytes 10-19/1000"), "{head}");
        assert!(head.contains("Content-Type: video/mp4"), "{head}");
        assert_eq!(body, &bytes[10..20]);
        let (head, body) = http(addr, "HEAD", &path, None);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Content-Length: 1000"), "{head}");
        assert!(body.is_empty());
        let (head, _) = http(addr, "GET", &path, Some("bytes=2000-"));
        assert!(head.starts_with("HTTP/1.1 416"), "{head}");
        let never = format!("/lib/{}/Welcome%20Talk.mp4", "0".repeat(32));
        let (head, _) = http(addr, "GET", &never, None);
        assert!(head.starts_with("HTTP/1.1 404"), "{head}");
        // A recording's file: with its size.
        let v = ask(kinds::RECORDING_LINK, rec_ask.as_bytes());
        let vox = std::fs::metadata(rec.join("01 Vox.wav")).unwrap().len();
        assert_eq!(v["size"].as_u64(), Some(vox));
        let rec_path = v["url"]
            .as_str()
            .unwrap()
            .strip_prefix(&start)
            .unwrap()
            .to_owned();
        let (head, body) = http(addr, "GET", &rec_path, Some("bytes=0-3"));
        assert!(head.contains("Content-Type: audio/wav"), "{head}");
        assert_eq!(body, b"RIFF");
        // A preview copy: none yet, then one (as IDN Data or the library itself makes it).
        assert!(matches!(
            s.request(&peer(), kinds::PROXY, talk.as_bytes()),
            Some(Reply::Error(e)) if e.contains("no preview copy")
        ));
        let copy = crate::proxy_file(&dir, &talk);
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::write(&copy, b"a small copy").unwrap();
        let v = ask(kinds::PROXY, talk.as_bytes());
        assert_eq!(
            (v["state"].as_str(), v["size"].as_u64()),
            (Some("ready"), Some(12))
        );
        let u = v["url"].as_str().unwrap();
        assert!(u.ends_with("/Welcome%20Talk.mp4"), "{u}");
        let (_, body) = http(addr, "GET", u.strip_prefix(&start).unwrap(), None);
        assert_eq!(body, b"a small copy");
        // No such item.
        assert!(matches!(
            s.request(&peer(), kinds::LINK, b"no-such-id"),
            Some(Reply::Error(e)) if e == "no such item"
        ));
        // Closed: the port free.
        s.close().unwrap();
        assert!(std::net::TcpListener::bind(addr).is_ok());
    }

    /// Both kinds of sync step, as the library's threads run them (those may run one
    /// meanwhile: each kind runs one at a time).
    fn sync_round(s: &LibraryServer) {
        s.sync.step(&s.index, &|ix| s.saved(ix)).unwrap();
        s.sync.files_step(&s.index, &|ix| s.saved(ix)).unwrap();
        s.sync.step(&s.index, &|ix| s.saved(ix)).unwrap();
    }

    /// A delete asked for every campus goes through the requests: taken where it is
    /// accepted, kept where it is refused.
    #[test]
    fn a_delete_for_every_campus_by_request() {
        let base = idn_common::testing::TempDir::new("lib-everywhere");
        let (la, lb, place) = (base.join("north"), base.join("south"), base.join("place"));
        for d in [&la, &lb, &place] {
            std::fs::create_dir_all(d).unwrap();
        }
        let folder = place.to_str().unwrap();
        let a = LibraryServer::open(&la, "North").unwrap();
        let b = LibraryServer::open(&lb, "South").unwrap();
        let top = a
            .local(&json!({"op": "set_make", "name": "Easter"}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let make = |name: &str| {
            a.local(&json!({"op": "set_entry_make", "set": top, "kind": "song", "name": name}))
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let (one, two, three) = (make("One"), make("Two"), make("Three"));
        a.local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
            .unwrap();
        b.local(&json!({"op": "sync", "name": "South campus", "folder": folder}))
            .unwrap();
        a.local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        sync_round(&a);
        let st = b
            .local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        assert_eq!(st["sets"][0]["deletes"], "local");
        assert_eq!(st["sets"][0]["everywhere"], "accept");
        sync_round(&b);
        sync_round(&a);
        let has =
            |s: &LibraryServer, id: &str| s.index.lock_ok().sets[&top].entries.contains_key(id);
        assert!(has(&b, &one) && has(&b, &two) && has(&b, &three));

        // Deleted here alone: kept there. For every campus: gone there too.
        a.local(&json!({"op": "set_entry_delete", "set": top, "ids": [one]}))
            .unwrap();
        a.local(&json!({"op": "set_entry_delete", "set": top, "ids": [two],
            "everywhere": true}))
            .unwrap();
        sync_round(&a);
        sync_round(&b);
        assert!(has(&b, &one), "a delete that stays local crossed");
        assert!(!has(&b, &two), "a delete for every campus did not cross");

        // Refused there: the next one stays.
        assert!(
            b.local(&json!({"op": "sync", "set": top, "everywhere": "sometimes"}))
                .is_err()
        );
        let st = b
            .local(&json!({"op": "sync", "set": top, "everywhere": "refuse"}))
            .unwrap();
        assert_eq!(st["sets"][0]["everywhere"], "refuse");
        assert_eq!(st["sets"][0]["mode"], "both");
        a.local(
            &json!({"op": "set_entry_delete", "set": top, "ids": [three],
            "everywhere": true}),
        )
        .unwrap();
        sync_round(&a);
        sync_round(&b);
        assert!(has(&b, &three), "a refused delete was taken");
        assert!(!has(&a, &three));
    }

    /// Two libraries syncing a set through a folder, opened in `base`: the set's id.
    fn two_syncing(base: &Path) -> (Arc<LibraryServer>, Arc<LibraryServer>, String) {
        let (la, lb, place) = (base.join("north"), base.join("south"), base.join("place"));
        for d in [&la, &lb, &place] {
            std::fs::create_dir_all(d).unwrap();
        }
        let folder = place.to_str().unwrap();
        let a = LibraryServer::open(&la, "North").unwrap();
        let b = LibraryServer::open(&lb, "South").unwrap();
        assert!(
            a.local(&json!({"op": "sync_now"})).is_err(),
            "no place to sync through yet"
        );
        let top = a
            .local(&json!({"op": "set_make", "name": "Easter"}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        a.local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
            .unwrap();
        b.local(&json!({"op": "sync", "name": "South campus", "folder": folder}))
            .unwrap();
        a.local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        (a, b, top)
    }

    /// Asks each campus in turn for a pass until, twice running, neither has anything to
    /// send nor anything on its way in. How many turns it took.
    fn settle(a: &LibraryServer, b: &LibraryServer) -> usize {
        let busy = |s: &Value| {
            s["sets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|x| x["to_send"] == true || x["fetching"] != 0)
        };
        let mut quiet = 0;
        for turn in 1..=12 {
            let sa = a.sync_now(Duration::from_secs(20)).unwrap();
            let sb = b.sync_now(Duration::from_secs(20)).unwrap();
            quiet = if busy(&sa) || busy(&sb) { 0 } else { quiet + 1 };
            if quiet == 2 {
                return turn;
            }
        }
        panic!("the two campuses never settled");
    }

    /// `sync_now` runs a pass of each kind at once and answers the sync's state after it;
    /// `to_send`, `pending` and `passes` move with the passes; two campuses settle by
    /// asking in turn. Refused without a place, and to a viewer.
    #[test]
    fn sync_now_runs_a_pass_and_reports() {
        let base = idn_common::testing::TempDir::new("lib-sync-now");
        let (a, b, top) = two_syncing(&base);
        let st = a.local(&json!({"op": "sync_now", "wait_s": 20})).unwrap();
        let set = &st["sets"][0];
        assert!(set["passes"].as_u64().unwrap() >= 1, "{set}");
        assert_eq!(set["to_send"], false, "{set}");
        assert_eq!(set["pending"], 0, "{set}");
        let passes = set["passes"].as_u64().unwrap();

        // A change here: pending until a pass sends it.
        a.local(&json!({"op": "set_entry_make", "set": top, "kind": "song", "name": "One"}))
            .unwrap();
        let set = a.sync_status()["sets"][0].clone();
        assert_eq!(set["to_send"], true, "{set}");
        assert!(set["pending"].as_u64().unwrap() >= 1, "{set}");
        let set = a.sync_now(Duration::from_secs(20)).unwrap()["sets"][0].clone();
        assert_eq!(set["to_send"], false, "{set}");
        assert!(set["passes"].as_u64().unwrap() > passes, "{set}");

        // The other campus takes the set; both settle.
        b.local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        settle(&a, &b);
        assert_eq!(b.index.lock_ok().sets[&top].entries.len(), 1);

        // An operator may; a viewer may not.
        let as_role = |role: &str| json!({"op": "sync_now", "as": {"role": role, "user": "desk"}});
        assert!(a.local(&as_role("operator")).is_ok());
        assert!(a.local(&as_role("viewer")).is_err());
    }

    /// `set_change` refuses the moves the sync can't carry, changing nothing: a synced
    /// top-level set under another set, a set of a synced tree out of it. A move inside
    /// the tree, and one into it from outside, travel. Its sync stopped, the top moves.
    #[test]
    fn set_change_refuses_moves_the_sync_cant_carry() {
        let base = idn_common::testing::TempDir::new("lib-sync-moves");
        let (a, b, top) = two_syncing(&base);
        let make = |name: &str, parent: Option<&str>| {
            a.local(&json!({"op": "set_make", "name": name, "parent": parent}))
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let (sub, inner, other) = (
            make("Sub", Some(top.as_str())),
            make("Inner", Some(top.as_str())),
            make("Elsewhere", None),
        );
        let mv = |id: &str, parent: Value| {
            a.local(&json!({"op": "set_change", "id": id, "parent": parent}))
        };
        let e = mv(&top, json!(other)).unwrap_err();
        assert!(
            e.contains(
                "\"Easter\" is synced with other campuses as a top-level set; it can't be \
                 moved under another set (stop its sync first)"
            ),
            "{e}"
        );
        let e = mv(&inner, Value::Null).unwrap_err();
        assert!(
            e.contains(
                "\"Inner\" is part of the synced set \"Easter\"; it can only be moved inside it"
            ),
            "{e}"
        );
        assert!(mv(&inner, json!(other)).is_err());
        {
            let ix = a.index.lock_ok();
            assert_eq!(ix.sets[&top].parent, None);
            assert_eq!(ix.sets[&inner].parent.as_deref(), Some(top.as_str()));
            assert!(ix.sets[&top].children.contains(&inner));
        }
        // Inside the tree; into it from outside.
        mv(&inner, json!(sub)).unwrap();
        mv(&other, json!(sub)).unwrap();
        b.local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        settle(&a, &b);
        {
            let ix = b.index.lock_ok();
            assert_eq!(ix.sets[&inner].parent.as_deref(), Some(sub.as_str()));
            assert_eq!(ix.sets[&other].parent.as_deref(), Some(sub.as_str()));
            assert_eq!(ix.sets[&sub].children, vec![inner.clone(), other.clone()]);
            assert_eq!(ix.sets[&top].children, vec![sub.clone()]);
        }
        // Its sync stopped here, the top set moves like any other.
        a.local(&json!({"op": "sync", "set": top, "mode": "off"}))
            .unwrap();
        let shelf = make("Shelf", None);
        mv(&top, json!(shelf)).unwrap();
        assert_eq!(
            a.index.lock_ok().sets[&top].parent.as_deref(),
            Some(shelf.as_str())
        );
    }

    /// A media item taken out of a synced set with `set_items` is out at this campus
    /// only where deletes stay local; with `"everywhere": true` it leaves the set at
    /// every campus. `sync_left` lists the first, and `rejoin` takes it back.
    #[test]
    fn set_items_remove_is_here_only_unless_for_every_campus() {
        let base = idn_common::testing::TempDir::new("lib-out-here");
        let (la, lb, place, files) = (
            base.join("north"),
            base.join("south"),
            base.join("place"),
            base.join("files"),
        );
        for d in [&la, &lb, &place, &files] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in ["Welcome.mp4", "Outro.mp4"] {
            std::fs::write(files.join(f), f.as_bytes()).unwrap();
        }
        let folder = place.to_str().unwrap();
        let a = LibraryServer::open(&la, "North").unwrap();
        let b = LibraryServer::open(&lb, "South").unwrap();
        b.sync.set_keep_free(0);
        let w = a.import(&files.join("Welcome.mp4"), "", true).unwrap().id;
        let o = a.import(&files.join("Outro.mp4"), "", true).unwrap().id;
        let top = a
            .local(&json!({"op": "set_make", "name": "Easter"}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        a.local(&json!({"op": "set_items", "id": top, "how": "set", "ids": [w, o]}))
            .unwrap();
        a.local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
            .unwrap();
        b.local(&json!({"op": "sync", "name": "South campus", "folder": folder}))
            .unwrap();
        a.local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        sync_round(&a);
        b.local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        let rounds = || {
            for _ in 0..3 {
                sync_round(&b);
                sync_round(&a);
            }
        };
        rounds();
        let items = |c: &LibraryServer| c.index.lock_ok().sets[&top].items.clone();
        assert_eq!(items(&b), vec![w.clone(), o.clone()]);

        let before = crate::sync::now_ms();
        a.local(
            &json!({"op": "set_items", "id": top, "how": "remove", "ids": [o],
            "as": {"user": "ann"}}),
        )
        .unwrap();
        let after = crate::sync::now_ms();
        std::thread::sleep(Duration::from_millis(20));
        rounds();
        assert_eq!(items(&a), vec![w.clone()]);
        assert_eq!(items(&b), vec![w.clone(), o.clone()]);
        let left = a.sync_left(&top).unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(
            (&left[0]["what"], &left[0]["set"], &left[0]["item"]),
            (&json!("set_item"), &json!(top), &json!(o))
        );
        // (Who took it out, and when: the call's, not the pass's.)
        assert_eq!(left[0]["by"], "ann", "{left:?}");
        let at = left[0]["at"].as_u64().unwrap();
        assert!((before..=after).contains(&at), "{before} {at} {after}");
        let key = left[0]["id"].as_str().unwrap().to_owned();
        assert_eq!(a.sync_rejoin(&top, &[key]).unwrap(), 1);
        rounds();
        assert_eq!(items(&a), vec![w.clone(), o.clone()]);
        assert!(a.sync_left(&top).unwrap().is_empty());

        a.local(
            &json!({"op": "set_items", "id": top, "how": "remove", "ids": [o],
            "everywhere": true}),
        )
        .unwrap();
        rounds();
        assert_eq!(items(&a), vec![w.clone()]);
        assert_eq!(items(&b), vec![w.clone()]);
        assert!(a.sync_left(&top).unwrap().is_empty());
        assert!(b.index.lock_ok().get(&o).is_some(), "only out of the set");
        drop(a);
        drop(b);
    }

    /// Who deleted a thing, and whether for every campus, go with the delete: an item
    /// deleted through `local` for every campus goes at the other campus too, listed in
    /// `sync_left`'s `deleted` there; an entry deleted here alone stays there, saying who
    /// deleted it and that its campus let it go. `everywhere` on an item in no synced set
    /// is taken. An entry made or changed says when.
    #[test]
    fn who_deleted_goes_with_the_delete() {
        let base = idn_common::testing::TempDir::new("lib-deleted-by");
        let (la, lb, place, files) = (
            base.join("north"),
            base.join("south"),
            base.join("place"),
            base.join("files"),
        );
        for d in [&la, &lb, &place, &files] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in ["Welcome.mp4", "Outro.mp4", "Other.mp4"] {
            std::fs::write(files.join(f), f.as_bytes()).unwrap();
        }
        let folder = place.to_str().unwrap();
        let a = LibraryServer::open(&la, "North").unwrap();
        let b = LibraryServer::open(&lb, "South").unwrap();
        b.sync.set_keep_free(0);
        let w = a.import(&files.join("Welcome.mp4"), "", true).unwrap().id;
        let o = a.import(&files.join("Outro.mp4"), "", true).unwrap().id;
        let other = a.import(&files.join("Other.mp4"), "", true).unwrap().id;
        let top = a
            .local(&json!({"op": "set_make", "name": "Easter"}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        a.local(&json!({"op": "set_items", "id": top, "how": "set", "ids": [w, o]}))
            .unwrap();
        let as_ann = |mut v: Value| {
            v["as"] = json!({"user": "ann"});
            a.local(&v)
        };
        let made =
            as_ann(json!({"op": "set_entry_make", "set": top, "kind": "song", "name": "One"}))
                .unwrap();
        assert!(made["changed"].as_u64().is_some_and(|t| t > 0), "{made}");
        let one = made["id"].as_str().unwrap().to_owned();
        let two =
            as_ann(json!({"op": "set_entry_make", "set": top, "kind": "song", "name": "Two"}))
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned();
        a.local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
            .unwrap();
        b.local(&json!({"op": "sync", "name": "South campus", "folder": folder}))
            .unwrap();
        a.local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        sync_round(&a);
        b.local(&json!({"op": "sync", "set": top, "mode": "both"}))
            .unwrap();
        sync_round(&b);
        sync_round(&a);
        assert!(b.index.lock_ok().sets[&top].entries.contains_key(&two));
        assert!(b.index.lock_ok().get(&o).is_some());

        // Changed: a later time, as listed.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let changed =
            as_ann(json!({"op": "set_entry_change", "set": top, "id": one, "name": "One again"}))
                .unwrap();
        assert!(changed["changed"].as_u64() > made["changed"].as_u64());
        let listed = a.local(&json!({"op": "set_entries", "set": top})).unwrap();
        let listed = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == one.as_str())
            .cloned()
            .unwrap();
        assert_eq!(listed["changed"], changed["changed"]);

        // For every campus through `local`; an entry here alone.
        a.local(&json!({"op": "delete", "id": o, "by": "DESK (ann)", "everywhere": true}))
            .unwrap();
        as_ann(json!({"op": "set_entry_delete", "set": top, "ids": [two]})).unwrap();
        sync_round(&a);
        sync_round(&b);
        assert!(
            b.index.lock_ok().get(&o).is_none(),
            "a delete for every campus did not cross"
        );
        let d = b.sync_deleted(&top).unwrap();
        let got = d
            .iter()
            .find(|x| x["id"] == o.as_str())
            .unwrap_or_else(|| panic!("{d:?}"));
        assert_eq!(
            (&got["what"], &got["by"], &got["everywhere"], &got["name"]),
            (
                &json!("item"),
                &json!("DESK (ann)"),
                &json!(true),
                &json!("Outro.mp4")
            )
        );
        assert_eq!(got["campus"], a.sync_status()["campus"]);
        let asked = b.local(&json!({"op": "sync_left", "set": top})).unwrap();
        assert_eq!(asked["deleted"], json!(d));
        // Kept there: who deleted it, not for every campus, its campus let it go.
        assert!(b.index.lock_ok().sets[&top].entries.contains_key(&two));
        let g = b.sync.gone_at(&two).expect("told");
        assert_eq!(
            (&g[0]["by"], &g[0]["everywhere"], &g[0]["kept"]),
            (&json!("ann"), &json!(false), &json!("let_go"))
        );
        let left = a.sync_left(&top).unwrap();
        let mine = left
            .iter()
            .find(|x| x["id"] == two.as_str())
            .unwrap_or_else(|| panic!("{left:?}"));
        assert_eq!(
            (&mine["by"], &mine["everywhere"]),
            (&json!("ann"), &json!(false))
        );

        // For every campus, an item in no synced set: taken, deleted here only.
        a.local(&json!({"op": "delete", "id": other, "by": "DESK (ann)", "everywhere": true}))
            .unwrap();
        assert!(a.index.lock_ok().get(&other).is_none());
    }

    /// A program hosting its own library drives its sync itself, with no site: through
    /// the typed calls and through `local` alike, the campus named and a folder as the
    /// place, a set synced, the state read, items pinned and fetched; an operator and a
    /// viewer refused what they may not change.
    #[test]
    fn a_host_drives_its_own_sync() {
        let base = idn_common::testing::TempDir::new("lib-host-sync");
        let (la, lb, place, files) = (
            base.join("north"),
            base.join("south"),
            base.join("place"),
            base.join("files"),
        );
        for d in [&la, &lb, &place, &files] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(files.join("Welcome.mp4"), b"welcome").unwrap();
        std::fs::write(files.join("Outro.mp4"), b"outro").unwrap();
        let folder = place.to_str().unwrap();
        let a = LibraryServer::open(&la, "North").unwrap();
        let b = LibraryServer::open(&lb, "South").unwrap();
        // (The disk's free room not looked at for the files fetched.)
        b.sync.set_keep_free(0);
        // (Imported: hashed at once.)
        let w = a.import(&files.join("Welcome.mp4"), "", true).unwrap().id;
        let o = a.import(&files.join("Outro.mp4"), "", true).unwrap().id;
        let top = a
            .local(&json!({"op": "set_make", "name": "Easter"}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        a.local(&json!({"op": "set_items", "id": top, "how": "set", "ids": [w, o]}))
            .unwrap();

        // The campus named and the folder as the place: through `local` at one, the
        // typed call at the other (on demand there: entries only until asked for).
        let st = a
            .local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
            .unwrap();
        assert_eq!(st["name"], "North campus");
        assert_eq!(st["folder"], folder);
        assert_eq!(st["place"], true);
        let st = b
            .sync_options(Some("South campus"), None, Some(folder), Some(true))
            .unwrap();
        assert_eq!(st["name"], "South campus");
        assert_eq!(st["place"], true);
        assert!(
            b.sync_options(None, None, Some("not/a/full/path"), None)
                .is_err()
        );

        // The set synced: published by the typed call, taken through `local`.
        let st = a.sync_set(&top, "publish").unwrap();
        assert_eq!(st["sets"][0]["set"], top.as_str());
        assert_eq!(st["sets"][0]["mode"], "publish");
        assert!(a.sync_set(&top, "sideways").is_err());
        let st = b
            .local(&json!({"op": "sync", "set": top, "mode": "take"}))
            .unwrap();
        assert_eq!(st["sets"][0]["mode"], "take");
        sync_round(&a);
        sync_round(&b);
        let st = b.local(&json!({"op": "sync"})).unwrap();
        assert_eq!(st["sets"][0]["campuses"][0]["name"], "North campus");
        assert_eq!(b.sync_status()["sets"][0]["set"], top.as_str());
        assert!(b.item(&w).unwrap().away && b.item(&o).unwrap().away);
        assert!(b.item_state(&w).is_none());
        // The place's sets, to choose one to take.
        let p = b.local(&json!({"op": "sync_place"})).unwrap();
        assert_eq!(p["place"], true);
        assert_eq!(p["sets"][0]["set"], top.as_str());
        assert_eq!(p["sets"][0]["name"], "Easter");
        // Each campus in it by name, this one said to be here.
        let campuses = p["sets"][0]["campuses"].as_array().unwrap().clone();
        assert_eq!(campuses.len(), 2, "{campuses:?}");
        let here: Vec<&Value> = campuses.iter().filter(|c| c["here"] == true).collect();
        assert_eq!(here.len(), 1, "{campuses:?}");
        assert_eq!(here[0]["name"], "South campus");
        assert!(
            campuses
                .iter()
                .any(|c| c["name"] == "North campus" && c["here"].is_null()),
            "{campuses:?}"
        );
        assert_eq!(b.sync_in_place().unwrap(), p);

        // Reading is open to all; a viewer changes nothing kept here, an operator not the
        // sets synced nor the options.
        let as_role = |role: &str, mut v: Value| {
            v["as"] = json!({"role": role, "user": "desk"});
            b.local(&v)
        };
        assert_eq!(
            as_role("viewer", json!({"op": "sync"})).unwrap()["sets"][0]["mode"],
            "take"
        );
        assert!(as_role("viewer", json!({"op": "sync_place"})).is_ok());
        let pin = json!({"op": "pins", "holder": "show", "how": "add", "ids": [w]});
        assert_eq!(
            as_role("viewer", pin.clone()).unwrap_err(),
            "a viewer doesn't change what is kept here"
        );
        assert_eq!(
            as_role("viewer", json!({"op": "fetch", "ids": [o]})).unwrap_err(),
            "a viewer doesn't change what is kept here"
        );
        assert_eq!(
            as_role("viewer", json!({"op": "sync_let_go", "set": top})).unwrap_err(),
            "a viewer doesn't change what is kept here"
        );
        assert_eq!(
            as_role("viewer", json!({"op": "choose", "id": w, "take": "mine"})).unwrap_err(),
            "a viewer doesn't change items"
        );
        for role in ["viewer", "operator"] {
            let off = json!({"op": "sync", "set": top, "mode": "off"});
            assert_eq!(as_role(role, off).unwrap_err(), LOCAL_ADMIN_ONLY);
            let opt = json!({"op": "sync", "on_demand": false});
            assert_eq!(as_role(role, opt).unwrap_err(), LOCAL_ADMIN_ONLY);
        }
        let st = b.sync_status();
        assert_eq!(st["sets"][0]["mode"], "take");
        assert_eq!(st["name"], "South campus");

        // An operator pins one item and asks for another: both fetched.
        assert_eq!(as_role("operator", pin).unwrap()["count"], 1);
        assert!(b.pins("show", "nope", &[], &[], &BTreeMap::new()).is_err());
        assert_eq!(
            as_role("operator", json!({"op": "fetch", "ids": [o]})).unwrap()["fetching"],
            1
        );
        sync_round(&b);
        assert!(!b.item(&w).unwrap().away && !b.item(&o).unwrap().away);
        assert!(b.item_state(&w).is_none() && b.item_state(&o).is_none());
        assert_eq!(
            std::fs::read(lb.join("Easter/Welcome.mp4")).unwrap(),
            b"welcome"
        );
        // The typed calls: nothing left to fetch; a pin let go of; no choice waiting.
        assert_eq!(b.fetch_here(std::slice::from_ref(&w)), 0);
        assert_eq!(
            b.pins(
                "show",
                "remove",
                std::slice::from_ref(&w),
                &[],
                &BTreeMap::new()
            )
            .unwrap(),
            0
        );
        assert!(b.choose(&w, true).is_err());
        assert_eq!(
            b.local(&json!({"op": "choose", "id": w, "take": "both"}))
                .unwrap_err(),
            "take: theirs or mine"
        );

        // Let go of on request, by an operator: both files, still listed; a set not
        // synced refused, and a library keeping a full copy lets go of nothing.
        let gone = as_role("operator", json!({"op": "sync_let_go", "set": top})).unwrap();
        assert_eq!(gone, json!({"files": 2, "bytes": 12, "kept": 0}));
        assert!(b.item(&w).unwrap().away && b.item(&o).unwrap().away);
        assert!(!lb.join("Easter/Welcome.mp4").exists());
        assert!(b.sync_let_go(&[], Some("0000000000000000")).is_err());
        assert_eq!(
            a.sync_let_go(&[], None).unwrap_err(),
            "the library keeps a full copy"
        );

        // Stopped: its state forgotten, its items stay.
        let st = b.sync_set(&top, "off").unwrap();
        assert!(st["sets"].as_array().unwrap().is_empty());
        assert!(b.item(&w).is_some());
        assert!(
            b.local(&json!({"op": "nothing"}))
                .unwrap_err()
                .contains("sync, sync_place, sync_now, pins, fetch, choose")
        );
        drop(a);
        drop(b);
    }
}
