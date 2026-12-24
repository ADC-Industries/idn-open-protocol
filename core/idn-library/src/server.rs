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

mod check;
mod coming;
mod from_copy;
mod items;
mod parts;
mod previews;
mod requests;
mod uploads;

pub use coming::{COMING, ComingCounts};
pub(crate) use items::entry_item;
pub use items::read_catalog;
use items::*;
use parts::*;
use previews::*;
pub use requests::{ADMIN_ENGINE, Caller, NO_LINKS};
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
/// An upload still receiving without a byte or a push begun for this long is taken as
/// stalled: the same file offered again from the same machine goes on from its bytes (its
/// program gave up on the push, as [`crate::Library::upload`] does after this long).
pub(crate) const UPLOAD_STALLED: Duration = Duration::from_secs(60);
/// An item's last use ([`Entry::used`]) is written again only once it is this old: a
/// show fetching and playing the same items all day writes nothing more.
pub const USED_EVERY: Duration = Duration::from_secs(3600);

/// What a host knows of a media file ([`LibraryServer::set_prober`]): `{"duration",
/// "width", "height", "codec", "alpha", "audio_tracks"}` (any left out unknown); `None`
/// when it can't read it. `idn_ffmpeg::media::library_facts` is one.
pub type Prober = Arc<dyn Fn(&Path) -> Option<Value> + Send + Sync>;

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
    /// Uploads, recordings' edit lists held, files put into recordings.
    inbound: Inbound,
    /// The prober, its facts, the meta file's facts.
    pub(crate) known: Known,
    /// The background thread, its stop, and its unwritten changes.
    pub(crate) work: Work,
    /// Its folder as held in [`OPEN_DIRS`] (let go at the end of its `Drop`).
    held: PathBuf,
    /// Checks the site token a change to the folders or settings carries
    /// ([`set_admin_check`](Self::set_admin_check)); `None`: no such change over the site.
    admins: Mutex<Option<Arc<idn_web::TokenCheck>>>,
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

impl Drop for LibraryServer {
    fn drop(&mut self) {
        self.work.stop.store(true, Ordering::Relaxed);
        if let Some(c) = self.previews.copies.get() {
            c.wake();
        }
        // (What the archive's location runs for it, an rclone, ends with the library.)
        self.archive.halt();
        // (No segment coded once the library is gone: those waiting are told.)
        self.playback.stop();
        // (Dropped on the worker itself, when it held the last reference: not waited for,
        // which would never end; it returns at its next look at `stop`. The same for the
        // preview copies' thread, whose copy under way is stopped, and the links' server,
        // whose port is free once it ends.)
        for w in [
            &self.work.worker,
            &self.previews.previews_worker,
            &self.play.links_worker,
            &self.archive.worker,
        ] {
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
            let waiting = self.work.index_dirty.load(Ordering::Relaxed) || ix.journal_lines() > 0;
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
        remove_old_sync(dir);
        // (An index that can't be read stops the library, rather than every item getting
        // a new id.)
        let mut ix = Index::load(dir)?;
        // Items older versions recorded as not held here (their files elsewhere): left
        // out as the index was read, and gone from its files now.
        let not_held = ix.not_held_count();
        if not_held > 0 {
            idn_open_protocol::log::log(&format!(
                "library: {not_held} items whose files were never here dropped from the index"
            ));
            ix.save_whole()?;
        }
        let mut changed = ix.rescan();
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
        let archive = crate::archive::Archive::new();
        let playback = Arc::new(crate::play::Playback::new(dir, archive.reads.clone()));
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
            work: Work {
                stop: Arc::new(AtomicBool::new(false)),
                worker: Mutex::new(None),
                index_dirty: AtomicBool::new(false),
                facts_dirty: AtomicBool::new(false),
                saved_at: Mutex::new(Instant::now()),
            },
            held,
            admins: Mutex::new(None),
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
        s.transcripts.attach(Arc::downgrade(&s));
        s.transcripts_tidy();
        let weak = Arc::downgrade(&s);
        let stop = s.work.stop.clone();
        let w = std::thread::Builder::new()
            .name("idn-library".into())
            .spawn(move || background(weak, stop))?;
        *s.work.worker.lock_ok() = Some(w);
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
        self.work.stop.store(true, Ordering::Relaxed);
        if let Some(c) = self.previews.copies.get() {
            c.wake();
        }
        self.archive.halt();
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
        *self.known.prober.lock_ok() = Some(prober);
    }

    /// The machine's name, as the catalog says it.
    pub fn set_name(&self, name: &str) {
        *self.name.lock_ok() = name.to_owned();
    }

    pub(crate) fn saved(&self, ix: &Index) {
        self.work.index_dirty.store(false, Ordering::Relaxed);
        *self.work.saved_at.lock_ok() = Instant::now();
        if let Err(e) = ix.save() {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        self.changed.notify_all();
    }

    /// A background change (a hash): told to waiters at once, written at most every
    /// [`SAVE_EVERY`] (and when the work is done, and at the end).
    pub(crate) fn touched(&self, ix: &Index) {
        self.work.index_dirty.store(true, Ordering::Relaxed);
        if self.work.saved_at.lock_ok().elapsed() >= SAVE_EVERY {
            self.saved(ix);
        } else {
            self.changed.notify_all();
        }
    }

    /// The prober's facts written, if changed since.
    fn save_facts(&self) {
        if !self.work.facts_dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let v: serde_json::Map<String, Value> = self
            .known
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
        let Some(mut look) = index::look(&dir, &roots) else {
            return false;
        };
        let (ends, at_archived) = {
            let ix = self.index.lock_ok();
            (ix.ends_to_read(&look), ix.at_archived_places(&look))
        };
        look.read_ends(ends);
        let back = self.read_at_archived(at_archived, &mut look);
        let mut ix = self.index.lock_ok();
        // (An archived item's own file put back by hand: the item is here again.)
        let back: Vec<_> = back
            .iter()
            .filter_map(|x| {
                let a = ix.back_by_hand(x)?;
                Some((x.id.clone(), a))
            })
            .collect();
        let mut changed = !back.is_empty();
        changed |= ix.apply(look, true);
        changed |= self.coming_taken(&mut ix);
        // (Their objects noted in the same write: the index no longer says where they are.)
        let place = self.archive.place();
        for (id, a) in back {
            if ix.may_delete_object(&a, &id) {
                ix.note_unneeded(a.key, place.clone());
                self.archive.jobs.lock_ok().tidy_at = None;
            }
        }
        if changed {
            self.saved(&ix);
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
        let mut holds = self.inbound.holds.lock_ok();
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
        self.inbound
            .holds
            .lock_ok()
            .iter()
            .filter(|(_, (_, _, at))| at.elapsed() < crate::recording::HOLD_FOR)
            .map(|((id, _), (_, by, _))| (id.clone(), by.clone()))
            .collect()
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
}

/// The background work: the folder looked at again every [`RESCAN_EVERY`], new files
/// hashed (at [`HASH_RATE`]), the trash emptied of what is past its days (hourly).
fn background(lib: std::sync::Weak<LibraryServer>, stop: Arc<AtomicBool>) {
    let mut last_scan = Instant::now();
    let mut last_follow = Instant::now();
    let mut last_purge: Option<Instant> = None;
    let mut failed: BTreeMap<String, Instant> = BTreeMap::new();
    // (Files whose ends couldn't be read, each as it was then: its size and time.)
    let mut no_ends: BTreeMap<String, ((u64, u64), Instant)> = BTreeMap::new();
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
            // (Transcripts of items gone for good, or of their old bytes: removed.)
            s.transcripts_tidy();
            last_purge = Some(Instant::now());
        }
        // The ends of files with no SHA-256 first (outside the lock, at the same rate): a
        // large library is soon known by them, long before all of it is hashed.
        no_ends.retain(|_, (_, at)| at.elapsed() < HASH_RETRY);
        let ends: Vec<_> = {
            let ix = s.index.lock_ok();
            ix.without_ends()
                .filter(|(id, f)| no_ends.get(*id).is_none_or(|(at, _)| *at != f.at))
                .take(ENDS_AT_ONCE)
                .map(|(id, f)| (id.to_owned(), f))
                .collect()
        };
        if !ends.is_empty() {
            drop(s);
            let mut read = Vec::new();
            for (id, f) in ends {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                read.push((id, f.at, f.read()));
                let bytes = f.at.0.min(2 * index::END_BYTES);
                std::thread::sleep(Duration::from_secs_f64(bytes as f64 / HASH_RATE as f64));
            }
            let Some(s) = lib.upgrade() else { return };
            let mut ix = s.index.lock_ok();
            for (id, at, ends) in read {
                match ends {
                    Some(ends) => ix.set_ends(&id, at, ends),
                    None => {
                        no_ends.insert(id, (at, Instant::now()));
                    }
                }
            }
            s.touched(&ix);
            continue;
        }
        // One file hashed at a time, outside the lock (one that couldn't be read is left
        // a while, the others hashed meanwhile: no spinning on it).
        failed.retain(|_, at: &mut Instant| at.elapsed() < HASH_RETRY);
        // (While the library's files are checked against their items, the SHA-256s to be
        // checked after a move wait for that: found wrong one at a time, a file is given a
        // new id before the item it is has been taken from another.)
        let checking = s.checking();
        let next = {
            let ix = s.index.lock_ok();
            ix.unhashed().into_iter().find(|(id, _)| {
                !failed.contains_key(id)
                    && !(checking && ix.items.get(id).is_some_and(|e| e.sha256.is_some()))
            })
        };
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
            .find(|e| {
                e.kind == "font"
                    && e.font.is_none()
                    && e.archived.is_none()
                    && !no_names.contains(&e.id)
            })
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
        let prober = s.known.prober.lock_ok().clone();
        if let Some(p) = prober {
            let todo = {
                let facts = s.known.facts.lock_ok();
                s.index
                    .lock_ok()
                    .items()
                    .find(|e| {
                        // (Only media is probed, and only what is in the folder.)
                        matches!(e.kind.as_str(), "video" | "picture" | "sound")
                            && e.archived.is_none()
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
                    let mut facts = s.known.facts.lock_ok();
                    // A preview copy and a thumbnail of the file as it was: gone (under
                    // the same hold as a copy made here is put in place).
                    if let Some((_, _, o)) = facts.insert(id.clone(), (size, mtime, f)) {
                        forget_made_here(&s.dir, &id, &o);
                    }
                }
                s.work.facts_dirty.store(true, Ordering::Relaxed);
                // (Written with the index, at most every SAVE_EVERY.)
                if s.work.saved_at.lock_ok().elapsed() >= SAVE_EVERY {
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
        if s.thumbs.thumbs_on.load(Ordering::Relaxed) {
            if s.thumbs.thumbs_recheck.swap(false, Ordering::Relaxed)
                || thumbs_looked.is_none_or(|t| t.elapsed() >= RESCAN_EVERY)
            {
                thumbs_looked = Some(Instant::now());
                let _ = s.thumbs_ready();
            }
            let next = if s.thumbs.thumbs_waiting.lock_ok().is_none() {
                s.next_thumb()
            } else {
                None
            };
            if let Some(j) = next {
                let to = super::thumb_file(&s.dir, &j.id);
                let maker = s.thumbs.thumb_maker.lock_ok().clone();
                drop(s);
                let made = match maker {
                    Some(m) => m(j.path.as_path(), j.kind, j.duration, to.as_path(), &stop),
                    None => make::thumbnail(&j.path, j.kind, j.duration, &to, &stop),
                };
                let Some(s) = lib.upgrade() else { return };
                // (Its program went away meanwhile: not kept as an item without one, but
                // waited for as when it was missing from the start.)
                if !made && s.thumbs_ready().is_err() {
                    continue;
                }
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
            && let Some(c) = s.previews.copies.get()
        {
            s.previews.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
        }
        // Nothing to do: what the background changed written now.
        if s.work.index_dirty.load(Ordering::Relaxed) {
            s.saved(&s.index.lock_ok());
        }
        s.save_facts();
        // Then the check of the files, when asked for: one file at a time.
        let Some(s) = check::step(s, &lib, &stop) else {
            continue;
        };
        drop(s);
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests;
