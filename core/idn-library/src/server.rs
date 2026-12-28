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
use idn_common::code::{
    Code, LIBRARY_AWAY, LIBRARY_CLOSING, LIBRARY_TOKEN, LIBRARY_UNSAVED, LIBRARY_VIEWER,
};
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::{FileInfo, FileSink, Handler, PathSink, Peer, Reply};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

mod background;
mod check;
mod coming;
mod from_copy;
mod hashing;
mod items;
mod parts;
mod previews;
mod requests;
mod uploads;

pub use coming::{COMING, COMING_LOOK_EVERY, ComingCounts, NO_SUCH_ITEM};
pub(crate) use items::entry_item;
pub use items::read_catalog;
use items::*;
use parts::*;
use previews::*;
pub use requests::{ADMIN_ENGINE, Caller, NO_DOWNLOADS, NO_LINKS, NO_THUMBS, site_user};
pub(crate) use requests::{event_json, refuse_unknown_fields};
#[cfg(test)]
use uploads::*;

/// File ids of uploads on the channel: `upload:` and the upload's token.
pub const UPLOAD_PREFIX: &str = "upload:";
/// How fast new files are hashed in the background (bytes a second): the host's disk is
/// shared with live work (a full rebuild once stalled its other services).
pub const HASH_RATE: u64 = 40 * 1024 * 1024;
/// How often the folder is looked at again (files copied in by hand, renamed, removed).
pub const RESCAN_EVERY: Duration = Duration::from_secs(20);
/// Room kept free on the library's disk: an upload that would leave less is refused.
pub const KEEP_FREE: u64 = idn_open_protocol::diag::KEEP_FREE;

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
/// How many new files' first and last bytes are read before the index is given them.
const ENDS_AT_ONCE: usize = 64;
/// An upload offered and not sent, or stopped, ends after this long without a byte
/// arriving, its room on the disk and its place among the uploads given back (an offer
/// whose push never came held both for a day).
pub(crate) const UPLOAD_IDLE: Duration = Duration::from_secs(15 * 60);
/// An upload offered whose push never began ends after this long, and the time its program
/// may need to read the file first (at [`UPLOAD_READ`] bytes a second), at most
/// [`UPLOAD_IDLE`] in all.
pub(crate) const UPLOAD_UNSENT: Duration = Duration::from_secs(2 * 60);
/// The slowest disk an uploading program is reckoned to read from.
const UPLOAD_READ: u64 = 20_000_000;
/// The most uploads offered or arriving at a time, in all and of one machine. (All ever
/// offered in a day counted, whoever offered them: one machine kept every other from
/// uploading, and the 257th file of a day was refused.)
pub(crate) const UPLOADS_MOST: usize = 256;
pub(crate) const UPLOADS_OF_ONE: usize = 64;
/// The most ended uploads whose state is still told, in all and of one machine: the oldest
/// are forgotten.
const UPLOADS_ENDED: usize = 1000;
const UPLOADS_ENDED_OF_ONE: usize = 200;
/// The part of the room left a machine may always fill, whatever other machines announced.
const ROOM_OF_ONE: u64 = 8;
/// How many bytes of an upload arrive between two looks at the room left.
const ROOM_EVERY: u64 = 64 * 1024 * 1024;
/// An upload still receiving without a byte or a push begun for this long is taken as
/// stalled: the same file offered again from the same machine goes on from its bytes (its
/// program gave up on the push, as [`crate::Library::upload`] does after this long).
pub(crate) const UPLOAD_STALLED: Duration = Duration::from_secs(60);
/// An item's last use ([`Entry::used`]) is written again only once it is this old: a
/// show fetching and playing the same items all day writes nothing more.
pub const USED_EVERY: Duration = Duration::from_secs(3600);

/// What a host knows of a media file ([`LibraryServer::set_prober`]): `{"duration",
/// "width", "height", "codec", "alpha", "audio_tracks", "sound_tracks"}` (any left out
/// unknown; `sound_tracks`: each one's `{"language", "title"}`, in the file's order); `None`
/// when it can't read it. [`make::probe`] is one, through the media worker
/// ([`idn_common::media_worker`]).
pub type Prober = Arc<dyn Fn(&Path) -> Option<Value> + Send + Sync>;

/// IDN Data's facts as last read, and their file's stamp then (`None`: no file).
type KeptMeta = (Option<Stamp>, Arc<BTreeMap<String, Value>>);

/// The edit lists held: (recording's id, list's name) → the machine it is open on (its
/// fingerprint, its name) and when it last said so.
type Holds = BTreeMap<(String, String), (String, String, Instant)>;

/// Whether what is held by the key `who` is `from`'s. (Never with no key: two callers nobody
/// knows aren't one.)
fn held_by_them(who: &str, from: &Peer) -> bool {
    !who.is_empty() && who == from.fingerprint
}

/// The recordings with a list among `holds` still held, and the name of a machine it is open
/// on.
fn held_open(holds: &Holds) -> BTreeMap<String, String> {
    holds
        .iter()
        .filter(|(_, (_, _, at))| at.elapsed() < crate::recording::HOLD_FOR)
        .map(|((id, _), (_, by, _))| (id.clone(), by.clone()))
        .collect()
}

/// The library's machine side; dropping it stops its background work.
pub struct LibraryServer {
    pub(crate) dir: PathBuf,
    pub(crate) name: Mutex<String>,
    pub(crate) index: Mutex<Index>,
    /// Told when the index changes (`changes` waiters).
    pub(crate) changed: Condvar,
    /// Uploads, recordings' edit lists held, files put into recordings.
    inbound: Inbound,
    /// The prober, its facts, the meta file's facts.
    pub(crate) known: Known,
    /// The background threads, their stop, and their unwritten changes.
    pub(crate) work: Work,
    /// The looks at its folder.
    looks: Looks,
    /// Its folder as held in [`OPEN_DIRS`] (let go at the end of its `Drop`).
    held: PathBuf,
    /// Its folder as held against other programs ([`hold_folder`]; let go with `held`).
    folder_lock: Option<std::fs::File>,
    /// Checks the site token a change to the folders or settings carries
    /// ([`set_admin_check`](Self::set_admin_check)); `None`: no such change over the site.
    admins: Mutex<Option<Arc<idn_web::TokenCheck>>>,
    /// The folders no administrator of the site has indexed
    /// ([`set_kept_out`](Self::set_kept_out)).
    kept_out: Mutex<Vec<PathBuf>>,
    /// Preview copies made here.
    previews: PreviewCopies,
    /// Thumbnails made here.
    thumbs: Thumbs,
    /// Play links served here.
    play: PlayLinks,
    /// The archive tier: its bucket, jobs and reads ([`crate::archive`]), and the
    /// listened-to log.
    pub(crate) archive: crate::archive::Archive,
    /// Recordings played in browsers: the tokens given, the segments kept and their
    /// coding ([`crate::play`]). Shared with the links' server.
    pub(crate) playback: Arc<crate::play::Playback>,
    /// Transcripts made on request: the transcriber, its jobs and what is kept
    /// ([`crate::transcripts`]).
    pub(crate) transcripts: crate::transcripts::Transcripts,
    /// Items a restore is bringing back, listed before their files are here (locked after
    /// the index).
    coming: Mutex<coming::ComingItems>,
    /// The check of the files against their items (no other lock is taken while it is
    /// held).
    check: Mutex<check::Check>,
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

/// The file in the library's [`META_DIR`] that is locked while a program has the library open.
/// It stays there, empty, once it isn't.
const OPEN_LOCK: &str = "open.lock";
/// How long `open` waits for another program to let go of the folder (one that is closing).
const PROGRAM_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    OPEN_WAIT
};

/// The library's folder `dir` held for this program until what this gives is dropped, or the
/// program ends however it does (the system lets go of a file lock then); refused
/// ([`Code::InUse`]) while another program has the library open. (Two programs each wrote the
/// index as they had it, over the other's.) `None`: files there can't be locked (not every
/// share takes it), said in the log, and the library opens without.
fn hold_folder(dir: &Path) -> io::Result<Option<std::fs::File>> {
    use std::fs::{File, OpenOptions, TryLockError};
    let path = dir.join(META_DIR).join(OPEN_LOCK);
    if !idn_common::fsutil::stays_inside(dir, &path) {
        return Err(led_out(&path));
    }
    let without = |e: io::Error| {
        idn_open_protocol::log::log(&format!(
            "library: {}: can't be locked ({e}): another program opening the library too isn't \
             refused",
            path.display()
        ));
    };
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(false);
    // (Made by another user's program: read, it can be locked as well.)
    let file = match o.open(&path).or_else(|e| File::open(&path).map_err(|_| e)) {
        Ok(f) => f,
        Err(e) => {
            without(e);
            return Ok(None);
        }
    };
    let end = Instant::now() + PROGRAM_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(Code::InUse.io(format!(
                    "the library at {} is open in another program (close it there first)",
                    dir.display()
                )));
            }
            Err(TryLockError::Error(e)) => {
                without(e);
                return Ok(None);
            }
        }
    }
}

/// Waits until no library is open in `dir` or below it: for a test's folder to be removed,
/// which a library still closing on its own thread would write into again.
#[cfg(test)]
pub(crate) fn wait_closed_in(dir: &Path) {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
    drop(open_dirs_wait(OPEN_WAIT, |o| {
        !o.iter().any(|open| open.starts_with(&dir))
    }));
}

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

/// What older versions kept in the library's [`META_DIR`] to share sets with libraries at
/// other sites: no longer read, removed at the open ([`remove_old_sync`]).
const OLD_SYNC: [&str; 2] = ["sync.json", "sync-incoming"];

/// The facts of a copy of the library (a backup's) put in the library's [`META_DIR`] while
/// it is open: taken in and removed by [`LibraryServer::sidecars_changed`].
const COPY_FACTS_FILE: &str = "facts.copy.json";

/// [`OLD_SYNC`] removed from the library at `dir`, said once in the log when there was
/// any.
fn remove_old_sync(dir: &Path) {
    let meta = dir.join(META_DIR);
    let mut removed = Vec::new();
    for name in OLD_SYNC {
        let path = meta.join(name);
        let gone = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&path),
            Ok(_) => std::fs::remove_file(&path),
            Err(e) => Err(e),
        };
        match gone {
            Ok(()) => removed.push(format!("{META_DIR}/{name}")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => idn_open_protocol::log::log(&format!(
                "library: {}: not removed: {e}",
                path.display()
            )),
        }
    }
    if !removed.is_empty() {
        idn_open_protocol::log::log(&format!(
            "library: removed {} (sync between sites, no longer part of the library)",
            removed.join(" and ")
        ));
    }
}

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
    facts_in(&dir.join(META_DIR).join(FACTS_FILE))
}

/// The facts in `file` ([`load_facts`]).
fn facts_in(file: &Path) -> BTreeMap<String, (u64, u64, Value)> {
    idn_common::fsutil::load_saved(file, |b| serde_json::from_slice::<Value>(b).ok())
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

/// A thread of the library's, where it is kept.
type Thread = Mutex<Option<std::thread::JoinHandle<()>>>;

/// Takes out each of the named `threads` and waits for their ends, `limit` at the longest
/// for all of them together: the names of those that hadn't ended, left to end by
/// themselves. The calling thread, when it is one of them, isn't waited for.
fn join_all_within<const N: usize>(
    threads: [(&'static str, &Thread); N],
    limit: Duration,
) -> Vec<&'static str> {
    let end = Instant::now() + limit;
    let mut left = Vec::new();
    for (name, slot) in threads {
        let t = slot.lock_ok().take();
        if let Some(t) = t
            && t.thread().id() != std::thread::current().id()
            && !idn_common::worker::join_within(t, end.saturating_duration_since(Instant::now()))
        {
            left.push(name);
        }
    }
    left
}

impl Drop for LibraryServer {
    fn drop(&mut self) {
        self.stop();
        // (No segment coded once the library is gone: those waiting are told.)
        self.playback.stop();
        // (Dropped on the worker itself, when it held the last reference: not waited for,
        // which would never end; it returns at its next look at `stop`. The same for the
        // preview copies' thread, whose copy under way is stopped, and the links' server,
        // whose port is free once it ends.)
        // (Nor for as long as a read of a share that is gone hangs: such a thread no longer
        // reaches the library, and ends by itself once it can. The close hung with it.)
        let left = join_all_within(
            [
                ("background work", &self.work.worker),
                ("following of shares", &self.work.follower),
                ("preview copies", &self.previews.previews_worker),
                ("play links", &self.play.links_worker),
                ("archive", &self.archive.worker),
                ("archive's restores", &self.archive.restorer),
                ("reading of files", &self.work.hasher),
            ],
            OPEN_WAIT,
        );
        if !left.is_empty() {
            idn_open_protocol::log::log(&format!(
                "library: closed with work still under way, left to end by itself: {} (its \
                 disk doesn't answer)",
                left.join(", ")
            ));
        }
        // What the background changed and hadn't written yet, and the journal folded
        // into the index's file.
        let waiting = {
            let ix = self.index.lock_ok();
            let waiting = self.work.index_dirty.load(Ordering::Relaxed) || ix.journal_lines() > 0;
            if waiting && let Err(e) = ix.save_whole() {
                idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
            }
            waiting
        };
        self.ask_shares(true);
        // (What was kept here for a share that has it now goes from the library's own files.)
        self.work.index_dirty.store(false, Ordering::Relaxed);
        self.follow_shares(waiting, index::shared::Wait::Yes);
        if self.work.index_dirty.load(Ordering::Relaxed)
            && let Err(e) = self.index.lock_ok().save_whole()
        {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        self.save_facts();
        // Its folder free for the next instance (all written first), and for other programs.
        drop(self.folder_lock.take());
        OPEN_DIRS.lock_ok().remove(&self.held);
        OPEN_DIRS_CHANGED.notify_all();
    }
}

/// The whole `work` of one of the library's threads (`what`), begun again after a wait when it
/// panicked (longer each time), until it returns or `stop` is set. (One bad file ended that
/// work until the program was started again, with nobody told.)
pub(crate) fn kept_running(what: &str, stop: &AtomicBool, mut work: impl FnMut()) {
    /// Work that went on this long before a panic is begun again after the first wait.
    const STEADY: Duration = Duration::from_secs(600);
    let mut waits =
        idn_common::backoff::Backoff::new(Duration::from_secs(1), Duration::from_secs(300));
    while !stop.load(Ordering::Relaxed) {
        let began = Instant::now();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut work)).is_ok() {
            return;
        }
        if began.elapsed() >= STEADY {
            waits.reset();
        }
        let wait = waits.next();
        idn_open_protocol::log::log(&format!(
            "library: its {what} ended by a fault of its own (a panic): begun again in {} s",
            wait.as_secs()
        ));
        let until = Instant::now() + wait;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// `f` (a host's maker or prober), a panic in it taken as `None`.
fn unharmed<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    if r.is_err() {
        idn_open_protocol::log::log(&format!("library: {what}: a panic: passed over"));
    }
    r.ok()
}

/// `why` something of the library fails now (`None`: it doesn't), kept in `last`, and said in
/// the log after `what` when it is news.
fn say_once(last: &Mutex<Option<String>>, what: &str, why: Option<String>) {
    let mut last = last.lock_ok();
    if let Some(w) = why.as_ref().filter(|w| last.as_ref() != Some(*w)) {
        idn_open_protocol::log::log(&format!("library: {what}{w}"));
    }
    *last = why;
}

/// A file name made safe for the library: [`super::safe_file_name`], and one the library
/// takes ([`crate::filekinds::upload_name_ok`]).
fn safe_file_name(name: &str) -> Option<String> {
    super::safe_file_name(name).filter(|s| crate::filekinds::upload_name_ok(s))
}

/// The error for the folder `dir` of the library that a link leads out of it.
fn led_out(dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{}: a link leads out of the library's folder",
            dir.display()
        ),
    )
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
    /// open (or ending), this waits up to 10 s for its end, then refuses. So too while
    /// another program on this machine has it open, where files in the folder can be locked;
    /// both with [`Code::InUse`]. (On a share it depends on the share whether another
    /// machine's counts.)
    /// Its own folder in it ([`META_DIR`]) must be there itself, not a link out of `dir`.
    pub fn open(dir: &Path, name: &str) -> io::Result<Arc<LibraryServer>> {
        let own = dir.join(META_DIR);
        if !idn_common::fsutil::stays_inside(dir, &own) {
            return Err(led_out(&own));
        }
        std::fs::create_dir_all(own)?;
        let held = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
        {
            let mut open = open_dirs_wait(OPEN_WAIT, |o| !o.contains(&held));
            if !open.insert(held.clone()) {
                return Err(Code::InUse.io(format!(
                    "the library at {} is still open in this program (close the other first)",
                    dir.display()
                )));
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
        // (Before anything in it is touched: the uploads under way may be another program's.)
        let folder_lock = hold_folder(dir)?;
        // Uploads left by an earlier run: their tokens ended with it.
        let _ = std::fs::remove_dir_all(dir.join(META_DIR).join(INCOMING_DIR));
        remove_old_sync(dir);
        // (An index that can't be read stops the library, rather than every item getting
        // a new id.)
        let mut ix = Index::load(dir)?;
        // (From here on the shares' own files are written by the thread that follows them, and
        // the shares are as that read found them: the open never waits for one that hangs.)
        ix.shares_apart = true;
        // Items older versions recorded as not held here (their files elsewhere): left
        // out as the index was read, and gone from its files now.
        let not_held = ix.not_held_count();
        if not_held > 0 {
            idn_open_protocol::log::log(&format!(
                "library: {not_held} items whose files were never here dropped from the index"
            ));
            ix.save_whole()?;
        }
        // (Before the look: what a stop left in the trash unlisted, or put back from it.)
        let mut changed = ix.take_in_aside_note();
        changed |= ix.take_in_trash_left(None);
        changed |= ix.take_in_put_back(None);
        changed |= ix.rescan();
        // Items a restore this program ended under was bringing back: listed as coming
        // then, not any more (told, for those that go by the changes).
        let ended: Vec<String> = ix
            .gone
            .iter()
            .filter(|(e, _, back)| *back && !ix.items.contains_key(&e.id))
            .map(|(e, ..)| e.id.clone())
            .collect();
        for id in &ended {
            ix.note("removed", id);
            changed = true;
        }
        if changed {
            ix.save()?;
        }
        ix.forget_aside_note();
        let archive = crate::archive::Archive::new();
        // (One stop for the threads and the long requests, those in the index too.)
        let stop = Arc::new(AtomicBool::new(false));
        ix.stop = stop.clone();
        let playback = crate::play::Playback::new(dir, archive.reads.clone(), stop.clone());
        let playback = Arc::new(playback);
        let s = Arc::new(LibraryServer {
            dir: dir.to_owned(),
            name: Mutex::new(name.to_owned()),
            index: Mutex::new(ix),
            changed: Condvar::new(),
            inbound: Inbound {
                uploads: Mutex::new(BTreeMap::new()),
                holds: Mutex::new(BTreeMap::new()),
                put_turn: Mutex::new(()),
            },
            known: Known {
                prober: Mutex::new(None),
                // (One that can't be read is set aside and said, not saved over.)
                facts: Mutex::new(load_facts(dir)),
                meta: Mutex::new(None),
            },
            work: Work::new(stop),
            looks: Looks::default(),
            held,
            folder_lock,
            admins: Mutex::new(None),
            kept_out: Mutex::default(),
            previews: PreviewCopies {
                copies: OnceLock::new(),
                previews_on: AtomicBool::new(false),
                previews_replan: AtomicBool::new(false),
                previews_waiting: Mutex::new(None),
                previews_worker: Mutex::new(None),
            },
            thumbs: Thumbs {
                thumbs_on: AtomicBool::new(false),
                thumbs_served: AtomicBool::new(false),
                thumbs_recheck: AtomicBool::new(false),
                thumbs_waiting: Mutex::new(None),
                thumb_maker: Mutex::new(None),
            },
            play: PlayLinks {
                links: Mutex::new(None),
                links_worker: Mutex::new(None),
            },
            archive,
            playback,
            transcripts: crate::transcripts::Transcripts::new(),
            coming: Mutex::default(),
            check: Mutex::default(),
        });
        // (Held by the instance from now on: its `Drop` lets go.)
        holding.0 = None;
        s.work.shares_due.store(changed, Ordering::Relaxed);
        s.transcripts.attach(Arc::downgrade(&s));
        s.transcripts_tidy();
        let weak = Arc::downgrade(&s);
        let stop = s.work.stop.clone();
        let w = std::thread::Builder::new()
            .name("idn-library".into())
            .spawn(move || {
                kept_running("background work", &stop, || {
                    background::run(weak.clone(), stop.clone());
                });
            })?;
        *s.work.worker.lock_ok() = Some(w);
        let weak = Arc::downgrade(&s);
        let stop = s.work.stop.clone();
        let w = std::thread::Builder::new()
            .name("idn-library-shares".into())
            .spawn(move || {
                kept_running("following of shares", &stop, || {
                    background::follow(&weak, &stop);
                });
            })?;
        *s.work.follower.lock_ok() = Some(w);
        let weak = Arc::downgrade(&s);
        let stop = s.work.stop.clone();
        let w = std::thread::Builder::new()
            .name("idn-library-hash".into())
            .spawn(move || {
                kept_running("reading of files", &stop, || {
                    hashing::run(weak.clone(), stop.clone());
                });
            })?;
        *s.work.hasher.lock_ok() = Some(w);
        Ok(s)
    }

    /// Closes this library and returns once its work has stopped and everything is saved,
    /// so the folder can be opened again at once. Other handles
    /// to it still held: waits up to 10 s for them to go, then says so (it ends with the
    /// last of them). Its background work (rescans, hashing new files, emptying the trash)
    /// stops at once either way: a handle still serving it (a channel's) answers from what
    /// it has until dropped, so drop those first. A long request under way (files hashed,
    /// copied, fetched or walked) ends at its next step, with
    /// [`LIBRARY_CLOSING`](idn_common::code::LIBRARY_CLOSING). Another handle may close it
    /// too, before or after. Called from one of its own requests it waits in vain for that
    /// request's handle: [`stop`](Self::stop) there.
    pub fn close(self: Arc<Self>) -> io::Result<()> {
        let held = self.held.clone();
        self.stop();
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

    /// [`close`](Self::close) begun, and not waited for: its background work and the long
    /// requests under way end at their next step, for good; it is closed, all saved, once the
    /// last handle to it is dropped. From any thread, one of its own requests' too, and as
    /// often as wanted. For a host that waits for its own threads, which may hold the
    /// library, before it closes it.
    pub fn stop(&self) {
        self.work.stop.store(true, Ordering::Relaxed);
        if let Some(c) = self.previews.copies.get() {
            c.wake();
        }
        // (What the archive's location runs for it, an rclone, ends with the library.)
        self.archive.halt();
        // (Those waiting for a change are answered now.)
        self.changed.notify_all();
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
        *self.known.prober.lock_ok() = Some(prober);
        self.work.changed();
    }

    /// The machine's name, as the catalog says it.
    pub fn set_name(&self, name: &str) {
        *self.name.lock_ok() = name.to_owned();
    }

    pub(crate) fn saved(&self, ix: &Index) {
        self.saved_whether(ix);
    }

    /// [`saved`](Self::saved): whether it was written. When not, said in the log (once while
    /// it stays so), and the background tries again every [`SAVE_EVERY`]. (It was left until
    /// something else changed, and lost when nothing did.)
    pub(crate) fn saved_whether(&self, ix: &Index) -> bool {
        self.work.changed();
        self.work.index_dirty.store(false, Ordering::Relaxed);
        *self.work.saved_at.lock_ok() = Instant::now();
        let why = ix.save().err().map(|e| e.to_string());
        self.work.shares_due.store(true, Ordering::Relaxed);
        let wrote = why.is_none();
        if wrote {
            // (Written to its own folder again: it is back, known before the next look.)
            if self.away() && ix.folder_is_same() {
                *self.work.folder_error.lock_ok() = None;
            }
        } else {
            self.work.index_dirty.store(true, Ordering::Relaxed);
            // (Its disk gone since the last look: known from here on.)
            if !ix.folder_is_same() {
                self.work.folder_error.lock_ok().clone_from(&why);
            }
        }
        say_once(&self.work.save_error, "saving its index: ", why);
        self.changed.notify_all();
        wrote
    }

    /// Whether the library's folder wasn't its own when last looked at: its disk gone, or not
    /// to be read. As the last look left it, not looked at now: up to [`RESCAN_EVERY`] old, or
    /// since a write that failed for it.
    pub(crate) fn away(&self) -> bool {
        self.work.folder_error.lock_ok().is_some()
    }

    /// Refused while the library is [`away`](Self::away): a change taken then was lost when
    /// another disk came in its place. Refused too when its index couldn't be written last
    /// time and can't be now (a full disk): a change answered as done then was gone at the
    /// next start. (Not to be called with the index held.)
    pub(crate) fn may_change(&self) -> Result<(), String> {
        self.not_away()?;
        if self.index_unsaved() && !self.saved_whether(&self.index.lock_ok()) {
            self.not_away()?;
            let why = self.work.save_error.lock_ok().clone().unwrap_or_default();
            return Err(format!("{LIBRARY_UNSAVED}: {why}"));
        }
        Ok(())
    }

    /// Refused while the library is [`away`](Self::away) only: for what makes room.
    pub(crate) fn not_away(&self) -> Result<(), String> {
        if self.away() {
            return Err(LIBRARY_AWAY.into());
        }
        Ok(())
    }

    /// Refused while an indexed folder one of the items `ids` is in is out of reach
    /// ([`LIBRARY_FOLDER_AWAY`](idn_common::code::LIBRARY_FOLDER_AWAY)), asked now: one gone
    /// since the last look took changes that were never written there. Ids of no item are
    /// passed over. (Not to be called with the index held.)
    pub(crate) fn items_there(&self, ids: &[&str]) -> Result<(), String> {
        let roots: BTreeMap<String, index::Root> = {
            let ix = self.index.lock_ok();
            ids.iter().filter_map(|id| ix.root_of_item(id)).collect()
        };
        self.roots_there(&roots)
    }

    /// Refused while one of the indexed folders `roots` is out of reach, asked now.
    pub(crate) fn roots_there(&self, roots: &BTreeMap<String, index::Root>) -> Result<(), String> {
        if self.ask_roots(roots) {
            // (One back has its own index read before anything of it is changed.)
            self.follow_shares(false, index::shared::Wait::No);
        }
        self.settle_late();
        let ix = self.index.lock_ok();
        roots.keys().try_for_each(|n| ix.root_in_reach(n))
    }

    /// `v` with why the library's folder is out of reach (`"away"`) and why its index
    /// couldn't be written last time (`"unsaved"`), while either is so.
    pub(super) fn with_trouble(&self, mut v: Value) -> Value {
        for (k, at) in [
            ("away", &self.work.folder_error),
            ("unsaved", &self.work.save_error),
        ] {
            if let Some(why) = &*at.lock_ok() {
                v[k] = json!(why);
            }
        }
        v
    }

    /// Refused once the library closes: asked between the steps of a long request.
    pub(crate) fn go_on(&self) -> Result<(), String> {
        if self.work.stop.load(Ordering::Relaxed) {
            return Err(LIBRARY_CLOSING.into());
        }
        Ok(())
    }

    /// `e`, or why a step given up as the library closes ended.
    pub(crate) fn or_closing(&self, e: io::Error) -> io::Error {
        if self.go_on().is_err() {
            return Code::NotRunning.io(LIBRARY_CLOSING);
        }
        e
    }

    /// Whether the index's last write failed: its files don't have what it says.
    pub(crate) fn index_unsaved(&self) -> bool {
        self.work.save_error.lock_ok().is_some()
    }

    /// A background change (a hash): told to waiters at once, written at most every
    /// [`SAVE_EVERY`] (and when the work is done, and at the end).
    pub(crate) fn touched(&self, ix: &Index) {
        self.work.changed();
        self.work.index_dirty.store(true, Ordering::Relaxed);
        if self.work.saved_at.lock_ok().elapsed() >= SAVE_EVERY {
            self.saved(ix);
        } else {
            self.changed.notify_all();
        }
    }

    /// The prober's facts written, if changed since: their file's bytes (`None`: not
    /// written).
    fn save_facts(&self) -> Option<usize> {
        if !self.work.facts_dirty.load(Ordering::Relaxed) {
            return None;
        }
        // (Not over those of another library, whose disk is mounted there now: kept until
        // the folder is this one's again, or that library is taken in.)
        if !self.index.lock_ok().folder_is_same() {
            return None;
        }
        self.work.facts_dirty.store(false, Ordering::Relaxed);
        let v: serde_json::Map<String, Value> = self
            .known
            .facts
            .lock_ok()
            .iter()
            .map(|(k, (sz, mt, f))| (k.clone(), json!({"size": sz, "mtime": mt, "facts": f})))
            .collect();
        let text = Value::Object(v).to_string();
        if let Err(e) = idn_common::fsutil::write_private(
            &self.dir.join(META_DIR).join(FACTS_FILE),
            text.as_bytes(),
        ) {
            idn_open_protocol::log::log(&format!("library: saving its facts: {e}"));
        }
        Some(text.len())
    }

    /// The folder looked at again now (a file copied in by hand): whether anything changed.
    ///
    /// When the folder has another index than the one held (the library's disk was mounted
    /// there after this opened), that library is taken in, in place of the one held; while
    /// the index is gone from it (its disk is away), nothing changes.
    ///
    /// One look at a time: a caller that comes while one is under way has the next, with
    /// all others that wait.
    pub fn rescan(&self) -> bool {
        self.looks.look(false, || self.look_now())
    }

    /// [`rescan`](Self::rescan)'s look, whatever others are under way.
    fn look_now(&self) -> bool {
        let Some(another) = self.follow_folder() else {
            return false;
        };
        let changed = self.look_again(another);
        if another {
            // What is kept beside the index is the other library's: read again.
            self.thumbs.thumbs_recheck.store(true, Ordering::Relaxed);
            if let Some(c) = self.previews.copies.get() {
                self.previews.previews_replan.store(true, Ordering::Relaxed);
                c.wake();
            }
            self.transcripts_tidy();
        }
        changed || another
    }

    /// The index and the facts read again when the folder has another library's now
    /// ([`Index::folder_now`]): whether it had. `None`: the folder is out of reach, or its
    /// index can't be read (said in the log once): not to be looked at.
    fn follow_folder(&self) -> Option<bool> {
        let out = |why: String| {
            say_once(&self.work.folder_error, "", Some(why));
            None
        };
        let is_another = |ix: &Index| match ix.folder_now() {
            Ok(index::FolderNow::Same) => Ok(false),
            Ok(index::FolderNow::Another) => Ok(true),
            Ok(gone @ index::FolderNow::Gone) => Err(gone.refusal(&self.dir).unwrap_or_default()),
            Err(e) => Err(e.to_string()),
        };
        match is_another(&self.index.lock_ok()) {
            Ok(false) => {
                *self.work.folder_error.lock_ok() = None;
                return Some(false);
            }
            Ok(true) => {}
            Err(why) => return out(why),
        }
        // (The facts locked before the index, as everywhere.)
        let mut facts = self.known.facts.lock_ok();
        let mut ix = self.index.lock_ok();
        match is_another(&ix) {
            Ok(true) => {}
            // (Taken in meanwhile, by another look.)
            Ok(false) => return Some(false),
            Err(why) => return out(why),
        }
        let mut now = match ix.read_anew() {
            Ok(now) => now,
            Err(e) => {
                return out(format!(
                    "another index is in the library's folder now, and it can't be taken in: {e}"
                ));
            }
        };
        if let Some(place) = self.archive.place() {
            now.place_unneeded(&place);
            now.archive_place = Some(place);
        }
        now.restoring = ix.restoring;
        idn_open_protocol::log::log(&format!(
            "library: {}: another index is in the library's folder now (a disk mounted there \
             since the start?): taken in, {} items, in place of the one held, {} items",
            self.dir.display(),
            now.items.len(),
            ix.items.len()
        ));
        *ix = now;
        *facts = load_facts(&self.dir);
        self.work.facts_dirty.store(false, Ordering::Relaxed);
        *self.work.folder_error.lock_ok() = None;
        Some(true)
    }

    /// The indexed folders asked whether they answer, with the index let go (`shared`: only
    /// those whose index is kept on them), and are mounted: one that doesn't, or isn't, is
    /// left alone until it is ([`index::Index::out`]). Whether one is back.
    fn ask_shares(&self, shared: bool) -> bool {
        let (_, mut roots) = self.index.lock_ok().look_at();
        roots.retain(|_, r| r.shared_index || !shared);
        self.ask_roots(&roots)
    }

    /// The indexed folders `roots` asked, with the index let go. Whether one is back.
    fn ask_roots(&self, roots: &BTreeMap<String, index::Root>) -> bool {
        if roots.is_empty() {
            return false;
        }
        let answers = index::reach::ask(roots);
        self.index.lock_ok().answered(&answers)
    }

    /// What changes given up on a folder that hung did after all taken up, where it answers
    /// again ([`Index::settle_late`]). (Asked before.)
    fn settle_late(&self) {
        let mut ix = self.index.lock_ok();
        if !ix.has_late() {
            return;
        }
        let changed = ix.settle_late();
        // (A note kept for them is needed no more once that is written.)
        if (!changed || self.saved_whether(&ix)) && !ix.has_late() && !self.index_unsaved() {
            ix.forget_aside_note();
        }
    }

    /// The index files on the shares read again where others changed them, what they changed
    /// taken in, and what this server changed since written there (`whole`: whole; `wait`:
    /// how for another server writing now). The disks are read and written with the index
    /// let go, each share's for a few seconds at most: one that takes longer is taken up at
    /// a later turn.
    fn follow_shares(&self, whole: bool, wait: index::shared::Wait) {
        use index::reach::ANSWER_WAIT;
        use index::shared::{LOCK_WAIT, Wait, wait_for};
        let begun = self.index.lock_ok().begin_reads();
        wait_for(begun, ANSWER_WAIT);
        let begun = {
            let mut ix = self.index.lock_ok();
            if ix.take_done() {
                self.saved(&ix);
            }
            if self.work.shares_due.swap(false, Ordering::Relaxed) {
                ix.shares_changed();
            }
            ix.begin_writes(whole, wait)
        };
        if begun.is_empty() {
            self.note_paid();
            return;
        }
        let locked = if wait == Wait::Yes {
            LOCK_WAIT
        } else {
            Duration::ZERO
        };
        wait_for(begun, ANSWER_WAIT + locked);
        self.index.lock_ok().take_done();
        self.note_paid();
    }

    /// The library's own files to be written again when what they kept for a share is in the
    /// share's by now ([`Index::owed_paid`]).
    fn note_paid(&self) {
        if self.index.lock_ok().owed_paid.take() {
            self.work.index_dirty.store(true, Ordering::Relaxed);
        }
    }

    /// [`rescan`](Self::rescan)'s look. `write`: the index is written though the look
    /// changes nothing (one just taken in).
    fn look_again(&self, write: bool) -> bool {
        // (The folders walked without the index held: a big library or a slow share
        // takes a while, and every request waits on the index.)
        if self.ask_shares(false) {
            // (One back has its own index read before its files are looked at.)
            self.follow_shares(false, index::shared::Wait::No);
        }
        self.settle_late();
        let ((dir, roots), out) = {
            let ix = self.index.lock_ok();
            (ix.look_at(), ix.outs())
        };
        let Some(mut look) = index::look_until(&dir, &roots, &out, &self.work.stop) else {
            return false;
        };
        let (ends, at_archived, sound) = {
            let ix = self.index.lock_ok();
            (
                ix.ends_to_read(&look),
                ix.at_archived_places(&look),
                ix.sound_there(),
            )
        };
        look.read_ends(ends, &roots);
        let back = self.read_at_archived(at_archived, &mut look);
        let sound = self.read_sound(sound);
        let mut ix = self.index.lock_ok();
        // (Another disk there since the folder was looked at, or none: what was found says
        // nothing of these items.)
        if !ix.folder_is_same() {
            return false;
        }
        let was = ix.files_gone;
        // (An archived item's own file put back by hand: the item is here again, its object
        // kept as its copy.)
        let mut changed = false;
        for x in &back {
            changed |= ix.back_by_hand(x);
        }
        for x in &sound {
            changed |= ix.sound_back(x);
        }
        changed |= ix.apply(look, true);
        changed |= self.coming_taken(&mut ix);
        self.say_files_gone(&ix, was);
        if (changed || write) && self.saved_whether(&ix) && write {
            ix.forget_aside_note();
        }
        changed
    }

    /// Recording `id` ([`crate::recording`]) as [`kinds::RECORDING`] answers it: `{"id",
    /// "path", "recording", "files": [{"file", "bytes", "mtime_ms"}]}`, its facts in full
    /// (the catalog's item's and its `markers`) and its files by their path in it, each
    /// with its modification time (Unix milliseconds; `null` when the disk doesn't say).
    ///
    /// An archived recording ([`crate::archive`]) answers `"archived": true`, its facts as
    /// they were when it was archived (its markers as they are), and its files in the
    /// bucket listed too, each with `"archived": true` (fetching one brings the recording
    /// back, [`LibraryServer::file_for`]; a link plays it from the bucket).
    pub fn recording(&self, id: &str) -> Result<Value, String> {
        let dir = self.recording_dir(id)?;
        let it = self.item(id).ok_or("no such item")?;
        let mut files: Vec<Value> = crate::recording::files(&dir)
            .into_iter()
            .map(|(f, b)| {
                let ms = crate::recording::stamp(&dir, &f).map(|(_, ms)| ms);
                json!({"file": f, "bytes": b, "mtime_ms": ms})
            })
            .collect();
        let mut facts = crate::recording::facts(&dir);
        let archived = self
            .index
            .lock_ok()
            .get(id)
            .and_then(|e| e.archived.clone());
        if let Some(a) = &archived
            && !a.files.is_empty()
        {
            let markers = facts["markers"].take();
            let count = facts["marker_count"].take();
            facts = a.facts.clone();
            facts["markers"] = markers;
            facts["marker_count"] = count;
            facts["growing"] = json!(false);
            for f in &a.files {
                files.push(json!({"file": f.file, "bytes": f.size,
                    "mtime_ms": f.mtime.saturating_mul(1000), "archived": true}));
            }
            files.sort_by(|x, y| x["file"].as_str().cmp(&y["file"].as_str()));
        }
        self.annotate_recording_facts(&it.id, &mut facts);
        Ok(
            json!({"id": it.id, "path": it.path, "recording": facts, "files": files,
            "archived": archived.is_some()}),
        )
    }

    /// The machine edit list `name` of recording `id` (in `dir`) is open on, when that is
    /// not `from`: another machine holding it ([`kinds::RECORDING_HOLD`], said within
    /// [`crate::recording::HOLD_FOR`]), or this one (a desk here has its lock).
    fn held_elsewhere(&self, from: &Peer, id: &str, name: &str, dir: &Path) -> Option<String> {
        let key = (id.to_owned(), name.to_owned());
        match self.inbound.holds.lock_ok().get(&key) {
            Some((who, by, at)) if at.elapsed() < crate::recording::HOLD_FOR => {
                return (!held_by_them(who, from)).then(|| by.clone());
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
    /// ([`crate::recording::hold_mark`]). Each user of the Site Manager ([`site_user`]) is
    /// one of their own here; a caller with no key holds nothing.
    pub fn recording_hold(&self, from: &Peer, v: &Value) -> Result<Value, String> {
        use crate::recording as rec;
        self.may_change()?;
        let viewer = self.caller(from, v)?.role == "viewer";
        let id = v["id"].as_str().unwrap_or("");
        let dir = self.recording_dir(id)?;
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
        let mut holds = self.inbound.holds.lock_ok();
        // Those run out, and this machine's it names no more: let go.
        let gone: Vec<(String, String)> = holds
            .iter()
            .filter(|((i, n), (who, _, at))| {
                at.elapsed() >= rec::HOLD_FOR
                    || (i == id && held_by_them(who, from) && !open.contains(n))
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
        if !viewer && !from.fingerprint.is_empty() {
            for n in &open {
                let key = (id.to_owned(), n.clone());
                let free = holds
                    .get(&key)
                    .is_none_or(|(who, ..)| held_by_them(who, from));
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
                held.push(json!({"name": n, "by": by, "mine": held_by_them(who, from)}));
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
        self.may_change()?;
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
        if self.caller(from, &v)?.role == "viewer" {
            return Err(LIBRARY_VIEWER.into());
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
        let _turn = self.inbound.put_turn.lock_ok();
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
    /// Its files' reads are noted: a recording read lately is not archived meanwhile
    /// ([`crate::archive`]). A file of an archived recording that is in the bucket is
    /// refused with [`crate::ARCHIVED`] ([`LibraryServer::archived_track`] reads it there).
    pub fn recording_file(&self, id: &str, file: &str) -> Result<PathBuf, String> {
        let dir = self.recording_dir(id)?;
        let real = self
            .index
            .lock_ok()
            .get(id)
            .map_or_else(|| id.to_owned(), |e| e.id.clone());
        self.archive.note_read(&real);
        if self.archived_file(&real, file) {
            return Err(crate::archive::archived_refusal());
        }
        crate::recording::file_in(&dir, file)
            .ok_or_else(|| format!("no file {file:?} in the recording"))
    }

    /// The recordings with an edit list held open by a machine now (their ids, and that
    /// machine's name): for the archive, which leaves them.
    pub(crate) fn edit_holds(&self) -> BTreeMap<String, String> {
        held_open(&self.inbound.holds.lock_ok())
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

    /// Item `id` used now (fetched, a link made to play it, or its file held): kept as its last
    /// use ([`Entry::used`], in `duplicates` and the catalog), written only once the one kept
    /// is [`USED_EVERY`] old. Not a change to the item: its `rev` stays, nothing on the
    /// feed. (Also while the library's disk is away: kept in memory, and written once it is
    /// back.)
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
}

#[cfg(test)]
mod tests;
