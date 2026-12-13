//! Large files over the link at the Site Manager (idn-link.md §L.9.2), kept in
//! `<data_dir>/files/` (not copied into a Postgres store):
//!
//! - **From a machine:** its `OP_FILE` offer (`idn.file`, `{"id", "name", "size",
//!   "sha256"}`) is kept as `<id>.offer.json` and acknowledged; the file is then fetched
//!   over the machine's link (`OP_FETCH`) into `<id>.part`, resumed after drops (again
//!   whenever the machine is next online), its SHA-256 checked, kept as `<id>`, and only
//!   then is the file event (`idn.file`, `{"id", "name", "size", "sha256", "download"}`)
//!   stored in the inbox for the application (MQTT `idn/<machine>/f/idn.file`, the
//!   sidecar's event stream).
//! - **To a machine:** an application's upload or a machine's file, offered with
//!   [`SiteManager::offer_file`] (a message `idn.file.offer` sent down, store and forward);
//!   the machine fetches it, and only machines it was offered to may (`<id>.to.json`).
//!
//! Limits ([`Config`]): the largest file, the store's total (a new upload or fetch that
//! doesn't fit is refused, nothing deleted for it), a byte rate each way, fetches at once
//! per machine each way.
//!
//! What the folder holds and promises (asked before every upload, offer and fetch) and the
//! offers waiting in it come from an index kept in memory ([`FolderIndex`]), not a walk of
//! the folder each time: with thousands of files that walk was slow (side note N161).

use super::files_watch::{self as fw, Heard, Watch};
use super::*;
use idn_link::files::{self as lf, Budget, FileInfo, Folder, Offer, Pacer};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

/// An offer from a machine waiting to be fetched (`<id>.offer.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pending {
    /// The machine.
    fp: String,
    /// The offer item's id (hex) and time: the file event is stored under them.
    item: String,
    time_ms: i64,
    offer: Offer,
}

/// How often a machine's offers still to fetch are tried again while it is online.
const RETRY: Duration = Duration::from_secs(30);

/// The file store and the fetches under way.
pub(super) struct State {
    folder: Folder,
    max: u64,
    cap: u64,
    rate: Option<u64>,
    per_link: usize,
    /// What the folder holds and promises, kept in memory.
    index: Arc<FolderIndex>,
    /// The store's room, with what uploads and fetches under way have reserved.
    budget: Budget,
    /// Ids being uploaded now (how many uploads each): a machine's offer of one is refused.
    uploads: Mutex<HashMap<String, usize>>,
    /// File ids being fetched from machines now.
    fetching: Mutex<HashSet<String>>,
    /// Fetches from each machine at once, and each machine's fetches from here.
    fetches: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
    serving: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
    /// Each machine's link's cap, each way (`IDN_FILE_RATE`): up (its files fetched
    /// here) and down (its fetches from here), shared by that link's transfers.
    up: Mutex<HashMap<String, Arc<Pacer>>>,
    down: Mutex<HashMap<String, Arc<Pacer>>>,
    /// One change to the `<id>.to.json` lists at a time: two offers at once each read the
    /// old list, and the second written lost the first's machine (bug run 2026-12).
    offering: Mutex<()>,
}

/// The offer `id` waiting in `folder` to be fetched.
fn pending_in(folder: &Folder, id: &str) -> Option<Pending> {
    let at = folder.dir().join(format!("{id}.offer.json"));
    serde_json::from_slice(&std::fs::read(at).ok()?).ok()
}

/// Every offer waiting in `folder` to be fetched, by a walk of the folder: the answer
/// [`FolderIndex::pending`] gives from memory (in no set order either way). Walked only when
/// the folder has more names than the index holds (and by the tests, to check the index).
fn all_pending_in(folder: &Folder) -> Vec<Pending> {
    let Ok(rd) = std::fs::read_dir(folder.dir()) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| {
            let n = e.file_name();
            let id = n.to_str()?.strip_suffix(".offer.json")?.to_owned();
            lf::valid_id(&id).then(|| pending_in(folder, &id)).flatten()
        })
        .collect()
}

/// Bytes of `folder` held and promised (offers accepted, not yet fetched whole), by a walk
/// of the folder: the answer [`FolderIndex`] gives from memory. Walked only when the folder
/// has more names than the index holds (and by the tests, to check the index).
fn committed_in(folder: &Folder) -> u64 {
    let promised: u64 = all_pending_in(folder)
        .iter()
        .map(|p| p.offer.size.saturating_sub(part_len(folder, &p.offer.id)))
        .sum();
    folder.bytes() + promised
}

/// What a fetch of file `id` holds now.
fn part_len(folder: &Folder, id: &str) -> u64 {
    folder
        .part(id)
        .and_then(|x| std::fs::metadata(x).ok())
        .map_or(0, |m| m.len())
}

// ---- what the folder holds and promises, kept in memory (side note N161)

/// Until the folder has been still this long, its modified time alone isn't trusted: a
/// change in the same tick of the file system's clock (a second or two on some) leaves the
/// time as it was, so until then the folder is listed again at every ask (not needed while
/// the folder is watched). The default of `IDN_FILE_INDEX_STILL_MS`.
pub(super) const STILL_FOR: Duration = Duration::from_secs(2);

/// The index is made again from a full walk when asked this long after the last one: what
/// no time of the folder shows (a program outside writing into a kept file in place, a
/// file system that keeps no folder times) and no watch heard is counted from then on. The
/// default of `IDN_FILE_INDEX_REWALK_S`.
pub(super) const REWALK: Duration = Duration::from_secs(60);

/// The most names the index holds: each takes at most about 320 bytes with the names this
/// store makes (500 with a 255-byte name), so 32 MB for this many (50 MB were every name
/// 255 bytes long). A folder with more is walked at every ask, as before the index, and
/// indexed again [`REWALK`] later. The default of `IDN_FILE_INDEX_NAMES`.
pub(super) const MAX_NAMES: usize = 100_000;

/// The most file ids changed here (and names the watch heard) between two asks that are
/// kept to look at again; past that, the next ask walks the folder whole instead. The
/// default of `IDN_FILE_INDEX_CHANGED`.
pub(super) const MAX_TOUCHED: usize = 4096;

/// A number setting of the index: its name, lowest and highest values, and what it counts
/// (for the refusal).
struct Bounds {
    name: &'static str,
    lo: u64,
    hi: u64,
    what: &'static str,
}

impl Bounds {
    /// `v` as this setting takes it, or why not.
    fn parse(&self, v: &str) -> io::Result<u64> {
        match v.trim().parse::<u64>() {
            Ok(n) if (self.lo..=self.hi).contains(&n) => Ok(n),
            _ => Err(idn_common::err::invalid_input(format!(
                "{}: {v}: a number of {}, {} to {}",
                self.name, self.what, self.lo, self.hi
            ))),
        }
    }

    /// `n` brought within the bounds (a program's own setting).
    fn clamp(&self, n: u64) -> u64 {
        n.clamp(self.lo, self.hi)
    }
}

/// `IDN_FILE_INDEX_STILL_MS`: below 100 ms a change in one tick of a coarse clock is missed.
const STILL_MS: Bounds = Bounds {
    name: "IDN_FILE_INDEX_STILL_MS",
    lo: 100,
    hi: 60_000,
    what: "milliseconds",
};

/// `IDN_FILE_INDEX_REWALK_S`: a full walk at most a day apart.
const REWALK_S: Bounds = Bounds {
    name: "IDN_FILE_INDEX_REWALK_S",
    lo: 5,
    hi: 86_400,
    what: "seconds",
};

/// `IDN_FILE_INDEX_NAMES`: 5 000 000 names are up to about 1.6 GB (2.5 GB with 255-byte
/// names).
const NAMES: Bounds = Bounds {
    name: "IDN_FILE_INDEX_NAMES",
    lo: 100,
    hi: 5_000_000,
    what: "names",
};

/// `IDN_FILE_INDEX_CHANGED`.
const CHANGED: Bounds = Bounds {
    name: "IDN_FILE_INDEX_CHANGED",
    lo: 16,
    hi: 1_000_000,
    what: "file ids",
};

/// `IDN_FILE_INDEX_WATCH` as typed: `auto` (`None`), else on or off; `on` refused where
/// this system has no folder watch.
fn watch_setting(v: &str) -> io::Result<Option<bool>> {
    if v.trim().eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    match idn_common::text::parse_on_off(v) {
        Some(true) if !fw::AVAILABLE => Err(idn_common::err::invalid_input(format!(
            "IDN_FILE_INDEX_WATCH: {v}: this system has no folder watch here (Linux only so \
             far; the folder's time and a full walk every IDN_FILE_INDEX_REWALK_S are used); \
             auto or off"
        ))),
        Some(on) => Ok(Some(on)),
        None => Err(idn_common::err::invalid_input(format!(
            "IDN_FILE_INDEX_WATCH: {v}: auto, on or off"
        ))),
    }
}

/// The index's settings ([`Config`]'s `file_index_…`).
#[derive(Debug, Clone, Copy)]
struct IndexSettings {
    still: Duration,
    rewalk: Duration,
    /// The most names held.
    names: usize,
    /// The most file ids (and names heard) kept to look at again.
    changed: usize,
    /// `None`: watched where it can be; `Some(true)`: said when it can't; `Some(false)`: not.
    watch: Option<bool>,
}

impl IndexSettings {
    /// From `cfg`, each brought within its bounds.
    fn of(cfg: &Config) -> IndexSettings {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        IndexSettings {
            still: Duration::from_millis(STILL_MS.clamp(ms(cfg.file_index_still))),
            rewalk: Duration::from_secs(REWALK_S.clamp(cfg.file_index_rewalk.as_secs())),
            names: NAMES.clamp(cfg.file_index_names as u64) as usize,
            changed: CHANGED.clamp(cfg.file_index_changed as u64) as usize,
            watch: cfg.file_index_watch,
        }
    }

    /// Whether to watch the folder.
    fn watching(&self) -> bool {
        fw::AVAILABLE && self.watch != Some(false)
    }
}

/// What a name in the folder is, as a walk of it ([`lf::dir_bytes`]) tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A plain file: its bytes counted.
    File,
    /// A folder: its bytes counted by walking it, at every ask (none is made here).
    Dir,
    /// Anything else (a link, a name gone or that couldn't be looked at): nothing counted.
    Other,
}

impl Kind {
    fn of(t: Option<std::fs::FileType>) -> Kind {
        match t {
            Some(t) if t.is_dir() => Kind::Dir,
            Some(t) if t.is_file() => Kind::File,
            _ => Kind::Other,
        }
    }
}

/// One name in the folder, as the index holds it.
#[derive(Debug)]
struct Entry {
    /// What tells this file from another put under the name since ([`ident_listed`]).
    ident: Option<u64>,
    kind: Kind,
    /// Its bytes when last looked at (a plain file's).
    len: u64,
    /// The offer it holds (an `<id>.offer.json` read and understood, as [`pending_in`]
    /// reads it): [`committed_in`] counts its size, less what its fetch holds.
    promise: Option<Box<Pending>>,
    /// Looked at again at every ask: a name that may grow in place (a fetch's `.part`, an
    /// upload's `.up.part`, a temporary file), one that isn't a plain file, or one that
    /// couldn't be read when last looked at.
    live: bool,
    /// Seen in the listing under way.
    seen: bool,
}

impl Entry {
    /// The name `name` in `dir`, of type `t` (`None`: not known), its metadata got from
    /// `meta` only when needed, `ident` telling it from another put under the name later.
    fn look(
        dir: &Path,
        name: &OsStr,
        t: Option<std::fs::FileType>,
        meta: impl FnOnce() -> Option<std::fs::Metadata>,
        ident: Option<u64>,
    ) -> Entry {
        let mut e = Entry {
            ident,
            kind: Kind::of(t),
            len: 0,
            promise: None,
            live: false,
            seen: true,
        };
        let settled = settled_name(name);
        let mut read = true;
        // (A live name's bytes are looked at when counted.)
        if e.kind == Kind::File && settled {
            match meta() {
                Some(m) => e.len = m.len(),
                None => read = false,
            }
        }
        if offer_name(name) {
            read &= e.read_offer(dir, name);
        }
        e.live = e.kind != Kind::File || !settled || !read;
        e
    }

    /// A live name looked at again (its bytes now, its offer read again); false when it is
    /// gone or is something else now (the folder is then listed again at the next ask).
    fn refresh(&mut self, dir: &Path, name: &OsStr) -> bool {
        let m = std::fs::symlink_metadata(dir.join(name)).ok();
        let kind = Kind::of(m.as_ref().map(|m| m.file_type()));
        let same = m.is_some() && kind == self.kind;
        self.kind = kind;
        self.len = m
            .as_ref()
            .filter(|_| kind == Kind::File)
            .map_or(0, |m| m.len());
        self.ident = m.as_ref().and_then(ident_of);
        let read = !offer_name(name) || self.read_offer(dir, name);
        self.live = kind != Kind::File || !settled_name(name) || !read;
        same
    }

    /// The offer kept under this name read (as [`pending_in`] reads it); false when it
    /// couldn't be read now (read again at the next ask, as the walk would).
    fn read_offer(&mut self, dir: &Path, name: &OsStr) -> bool {
        match std::fs::read(dir.join(name)) {
            Ok(b) => {
                self.promise = serde_json::from_slice::<Pending>(&b).ok().map(Box::new);
                true
            }
            Err(_) => {
                self.promise = None;
                false
            }
        }
    }
}

/// Whether `name` is one this store only ever moves into place whole or removes: a file's
/// bytes `<id>`, its description `<id>.json` (and `<id>.json.new`), an offer
/// `<id>.offer.json`, the machines it was offered to `<id>.to.json`. Any other name may
/// grow in place.
fn settled_name(name: &OsStr) -> bool {
    let Some(n) = name.to_str() else {
        return false;
    };
    let id = [".offer.json", ".to.json", ".json.new", ".json"]
        .iter()
        .find_map(|s| n.strip_suffix(s))
        .unwrap_or(n);
    lf::valid_id(id)
}

/// Whether `name` is an offer's, as [`all_pending_in`] finds them.
fn offer_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|n| n.strip_suffix(".offer.json"))
        .is_some_and(lf::valid_id)
}

/// The file id a name of this store is under (`<id>`, `<id>.json`, `<id>.part`, ...).
fn id_of(name: &OsStr) -> Option<&str> {
    let n = name.to_str()?;
    Some(
        [
            ".offer.json",
            ".to.json",
            ".json.new",
            ".json",
            ".v.part",
            ".part",
        ]
        .iter()
        .find_map(|s| n.strip_suffix(s))
        .unwrap_or(n),
    )
}

/// Every name this store keeps for file `id`.
fn names_of(id: &str) -> [String; 7] {
    [
        id.to_owned(),
        format!("{id}.json"),
        format!("{id}.json.new"),
        format!("{id}.part"),
        format!("{id}.v.part"),
        format!("{id}.offer.json"),
        format!("{id}.to.json"),
    ]
}

/// What tells a file from another put under its name since, read with the name when the
/// folder is listed (no look at the file): its inode on Unix; elsewhere its size and
/// modified time (which Windows lists with the name).
#[cfg(unix)]
fn ident_listed(e: &std::fs::DirEntry) -> Option<u64> {
    use std::os::unix::fs::DirEntryExt as _;
    Some(e.ino())
}

#[cfg(not(unix))]
fn ident_listed(e: &std::fs::DirEntry) -> Option<u64> {
    e.metadata().ok().as_ref().and_then(ident_of)
}

/// [`ident_listed`] from a look at the file itself.
#[cfg(unix)]
fn ident_of(m: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Some(m.ino())
}

#[cfg(not(unix))]
fn ident_of(m: &std::fs::Metadata) -> Option<u64> {
    let t = m
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?;
    Some((t.as_nanos() as u64) ^ m.len().rotate_left(32))
}

/// The folder's modified time (none: no folder there, or no time kept).
fn folder_time(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

/// The folder's watch by the operating system (`IDN_FILE_INDEX_WATCH`), as far as it went.
enum Watching {
    /// None: tried at the next listing (unless none is wanted, or there is no folder yet).
    No,
    Yes(Watch),
    /// It couldn't be set: tried again at the next full walk.
    Later,
}

/// The folder's names and what they count, kept between asks.
struct Index {
    s: IndexSettings,
    names: HashMap<OsString, Entry>,
    /// The folder's modified time when it was last listed (none: no folder there).
    stamp: Option<SystemTime>,
    /// List the folder again at the next ask, whatever its time says.
    relist: bool,
    /// When it was last walked whole; whether the next ask must walk it whole.
    walked: Instant,
    full: bool,
    /// File ids changed here since the last ask: their names looked at again then.
    touched: HashSet<String>,
    watch: Watching,
    /// Names the watch heard of since the last ask: looked at again then.
    heard: HashSet<OsString>,
    /// The last listing failed (said once, until one works again).
    list_failed: bool,
    /// Listings and full walks of the folder so far (for the tests).
    #[cfg(test)]
    lists: u32,
    #[cfg(test)]
    walks: u32,
    /// The next this many listings fail as a listing the system refuses (for the tests).
    #[cfg(test)]
    fail_lists: u32,
}

impl Index {
    fn new(s: IndexSettings) -> Index {
        Index {
            s,
            names: HashMap::new(),
            stamp: None,
            relist: true,
            walked: Instant::now(),
            full: false,
            touched: HashSet::new(),
            watch: Watching::No,
            heard: HashSet::new(),
            list_failed: false,
            #[cfg(test)]
            lists: 0,
            #[cfg(test)]
            walks: 0,
            #[cfg(test)]
            fail_lists: 0,
        }
    }

    /// Whether the operating system watches the folder now.
    fn watched(&self) -> bool {
        matches!(self.watch, Watching::Yes(_))
    }

    /// The folder watched, when wanted and not watched yet: before a listing, so nothing
    /// changed after the folder is read is missed; after a failure, only before a full walk
    /// (`whole`). Said once (`said`) when it can't be, unless there's no folder there yet.
    fn watch_folder(&mut self, dir: &Path, whole: bool, said: &AtomicBool) {
        if !self.s.watching() || self.watched() || (matches!(self.watch, Watching::Later) && !whole)
        {
            return;
        }
        match Watch::new(dir) {
            Ok(w) => {
                self.watch = Watching::Yes(w);
                self.heard.clear();
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.watch = Watching::No,
            Err(e) => {
                self.watch = Watching::Later;
                if !said.swap(true, Ordering::Relaxed) {
                    let on = if self.s.watch == Some(true) {
                        "IDN_FILE_INDEX_WATCH is on, but "
                    } else {
                        ""
                    };
                    idn_open_protocol::log::log(&format!(
                        "site manager: {on}the file store's folder can't be watched: {e}; \
                         changes are seen from its time and a full walk every {} s",
                        self.s.rewalk.as_secs()
                    ));
                }
            }
        }
    }

    /// What the watch heard since the last ask taken in.
    fn hear(&mut self) {
        let mut got = Vec::new();
        if let Watching::Yes(w) = &mut self.watch {
            w.heard(&mut got);
        }
        self.take_in(got);
    }

    /// Names heard kept to look at again (past [`IndexSettings::changed`] of them, the
    /// folder walked whole instead); some lost: walked whole; the watch ended (the folder
    /// removed or moved): dropped, the folder walked whole and watched again.
    fn take_in(&mut self, got: Vec<Heard>) {
        for h in got {
            match h {
                Heard::Name(_) if self.full => {}
                Heard::Name(n) => {
                    if self.heard.len() >= self.s.changed {
                        self.heard.clear();
                        self.full = true;
                    } else {
                        self.heard.insert(n);
                    }
                }
                Heard::Lost => {
                    self.heard.clear();
                    self.full = true;
                }
                Heard::Ended => {
                    self.watch = Watching::No;
                    self.heard.clear();
                    self.full = true;
                }
            }
        }
    }

    /// Lists `dir`: names gone dropped, new ones looked at, and one listed before looked
    /// at again only when another file is under it now, it is live, its id was changed
    /// here, the watch heard of it, or `whole` (every name looked at, every offer read).
    /// False when the folder has more names than the index holds (it is then dropped). A
    /// folder there that can't be listed changes nothing but that: listed again at the
    /// next ask.
    fn list(&mut self, dir: &Path, whole: bool, said: &AtomicBool) -> bool {
        self.watch_folder(dir, whole, said);
        #[cfg(test)]
        {
            self.lists += 1;
            self.walks += u32::from(whole);
        }
        // (The clock read before the folder's time: a change after this shows in that time
        // once the folder had been still `still` when it was read.)
        let started = SystemTime::now();
        let stamp = folder_time(dir);
        let rd = std::fs::read_dir(dir);
        #[cfg(test)]
        let rd = if self.fail_lists > 0 {
            self.fail_lists -= 1;
            Err(io::Error::other("too many open files (a test's)"))
        } else {
            rd
        };
        let rd = match rd {
            Ok(rd) => Some(rd),
            // No folder (not made yet, or removed): nothing in it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            // Not listed (the process out of descriptors, no access, the disk): the names
            // kept as they were, not taken for gone, and the folder listed again at the next
            // ask (walked whole again, if this was to be a full walk; its timer not
            // restarted). Said once until a listing works again.
            Err(e) => {
                if !self.list_failed {
                    idn_open_protocol::log::log(&format!(
                        "site manager: the file store's folder can't be listed: {e}; its \
                         room and offers are counted as last listed until it can be"
                    ));
                }
                self.list_failed = true;
                self.relist = true;
                self.full |= whole;
                return true;
            }
        };
        self.list_failed = false;
        let touched = std::mem::take(&mut self.touched);
        let heard = std::mem::take(&mut self.heard);
        for e in self.names.values_mut() {
            e.seen = false;
        }
        let listed = match rd {
            Some(rd) => {
                let mut n = 0usize;
                for d in rd.flatten() {
                    n += 1;
                    if n > self.s.names {
                        return false;
                    }
                    let name = d.file_name();
                    let ident = ident_listed(&d);
                    let changed = heard.contains(&name)
                        || id_of(&name).is_some_and(|id| touched.contains(id));
                    if let Some(o) = self.names.get_mut(&name)
                        && !whole
                        && !changed
                        && !o.live
                        && o.ident.is_some()
                        && o.ident == ident
                    {
                        o.seen = true;
                        continue;
                    }
                    let t = d.file_type().ok();
                    let e = Entry::look(dir, &name, t, || d.metadata().ok(), ident);
                    self.names.insert(name, e);
                }
                true
            }
            None => false,
        };
        self.names.retain(|_, e| e.seen);
        self.names.shrink_to(self.names.len() * 2);
        self.stamp = stamp;
        // (Watched: the watch tells what changes, not the folder's time. A folder there
        // whose time can't be read: listed at every ask.)
        self.relist = match stamp {
            _ if self.watched() => false,
            Some(t) => !started.duration_since(t).is_ok_and(|d| d >= self.s.still),
            None => listed,
        };
        if whole {
            self.walked = Instant::now();
            self.full = false;
        }
        true
    }

    /// Brought up to date with the disk before an ask; false when the folder has more
    /// names than the index holds.
    fn refresh(&mut self, dir: &Path, said: &AtomicBool) -> bool {
        self.hear();
        if self.full || self.walked.elapsed() >= self.s.rewalk {
            return self.list(dir, true, said);
        }
        if self.relist || (!self.watched() && folder_time(dir) != self.stamp) {
            return self.list(dir, false, said);
        }
        // The folder's names as they were: only those of the ids changed here, and those
        // the watch heard of, looked at.
        let touched = std::mem::take(&mut self.touched);
        let heard = std::mem::take(&mut self.heard);
        let names = touched
            .iter()
            .flat_map(|id| names_of(id))
            .map(OsString::from)
            .chain(heard.iter().cloned());
        let mut unsure = false;
        for name in names {
            match std::fs::symlink_metadata(dir.join(&name)) {
                Ok(m) => {
                    let e = Entry::look(
                        dir,
                        &name,
                        Some(m.file_type()),
                        || Some(m.clone()),
                        ident_of(&m),
                    );
                    self.names.insert(name, e);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.names.remove(&name);
                }
                Err(_) => {
                    unsure = true;
                    break;
                }
            }
        }
        if unsure {
            // (Not looked at now: the folder listed, those names looked at again.)
            self.touched = touched;
            self.heard = heard;
            return self.list(dir, false, said);
        }
        self.names.len() <= self.s.names
    }

    /// The live names looked at again (their bytes now, their offers read again); one gone
    /// or something else now: the folder listed again at the next ask.
    fn look_live(&mut self, dir: &Path) {
        let mut changed = false;
        for (name, e) in self.names.iter_mut() {
            if e.live {
                changed |= !e.refresh(dir, name);
            }
        }
        if changed {
            self.relist = true;
        }
    }

    /// Bytes held and promised: what [`committed_in`] counts.
    fn count(&mut self, dir: &Path) -> u64 {
        self.look_live(dir);
        let held: u64 = self
            .names
            .iter()
            .map(|(name, e)| match e.kind {
                Kind::File => e.len,
                Kind::Dir => lf::dir_bytes(&dir.join(name)),
                Kind::Other => 0,
            })
            .sum();
        let promised: u64 = self
            .names
            .values()
            .filter_map(|e| e.promise.as_deref())
            .map(|p| p.offer.size.saturating_sub(self.part_len(dir, p)))
            .sum();
        held + promised
    }

    /// The offers waiting to be fetched: what [`all_pending_in`] finds.
    fn pending(&mut self, dir: &Path) -> Vec<Pending> {
        self.look_live(dir);
        self.names
            .values()
            .filter_map(|e| e.promise.as_deref().cloned())
            .collect()
    }

    /// What the fetch of offer `p` holds now ([`part_len`]; nothing when the offer's id
    /// isn't one).
    fn part_len(&self, dir: &Path, p: &Pending) -> u64 {
        if !lf::valid_id(&p.offer.id) {
            return 0;
        }
        let name = OsString::from(format!("{}.part", p.offer.id));
        match self.names.get(&name) {
            None => 0,
            // (Live: looked at in this ask.)
            Some(e) if e.kind == Kind::File => e.len,
            // (A link or a folder: looked at as the walk does.)
            Some(_) => std::fs::metadata(dir.join(&name)).map_or(0, |m| m.len()),
        }
    }
}

/// The index, once made.
enum Kept {
    /// Not made yet: made at the first ask.
    NotYet,
    Made(Index),
    /// The folder had more than the limit's names then: walked at every ask until
    /// [`IndexSettings::rewalk`] later, then indexed again.
    TooMany(Instant),
}

/// What the folder holds and promises ([`committed_in`]) and the offers waiting in it
/// ([`all_pending_in`]), from an index kept in memory rather than a walk of the folder at
/// every ask (side note N161). Made at the first ask by a full walk, so after a start (a
/// crash too) it is what the disk holds; nothing of it is saved. Then kept right by:
/// - the operating system's watch on the folder, where there is one (`IDN_FILE_INDEX_WATCH`;
///   inotify on Linux): each name made, removed, renamed, or written and closed, looked at
///   again at the next ask (some lost, or the watch ended: the folder walked whole);
/// - without one, the folder's modified time: a name made, removed or renamed (here, inside
///   `idn_link`'s puts and fetches, or by anything else) changes it, and the folder is
///   listed again (names only: a file listed before under the same name and inode is not
///   looked at again); until the folder has been still [`IndexSettings::still`], it is
///   listed at every ask;
/// - the names that may grow in place (fetches' and uploads' parts, temporary files) and
///   any that isn't a plain file, looked at on every ask;
/// - the file ids changed here ([`FolderIndex::touched`]), their names looked at again (a
///   file put under the name of one removed may get the same inode);
/// - a full walk at most [`IndexSettings::rewalk`] apart, for what none of these shows.
///
/// The same answers as the walks (the room a number; the offers in no set order, as a
/// listing of the folder gives them).
pub(super) struct FolderIndex {
    folder: Folder,
    s: IndexSettings,
    kept: Mutex<Kept>,
    /// Said already that the folder can't be watched.
    said: AtomicBool,
}

impl FolderIndex {
    fn new(folder: Folder, s: IndexSettings) -> FolderIndex {
        FolderIndex {
            folder,
            s,
            kept: Mutex::new(Kept::NotYet),
            said: AtomicBool::new(false),
        }
    }

    /// `f` on the index brought up to date with the disk (made at the first ask, and again
    /// after too many names, by a full walk); `None` when the folder has more names than
    /// the index holds (the caller walks it instead).
    fn with<R>(&self, f: impl FnOnce(&mut Index, &Path) -> R) -> Option<R> {
        let dir = self.folder.dir();
        let mut kept = self.kept.lock_ok();
        let many = match &*kept {
            Kept::TooMany(at) => Some(at.elapsed() < self.s.rewalk),
            _ => None,
        };
        if many == Some(true) {
            return None;
        }
        let mut made_now = false;
        if !matches!(*kept, Kept::Made(_)) {
            let mut ix = Index::new(self.s);
            if ix.list(dir, true, &self.said) {
                *kept = Kept::Made(ix);
                made_now = true;
            }
        }
        if let Kept::Made(ix) = &mut *kept
            && (made_now || ix.refresh(dir, &self.said))
        {
            return Some(f(ix, dir));
        }
        if many.is_none() {
            idn_open_protocol::log::log(&format!(
                "site manager: the file store's folder has over {} names \
                 (IDN_FILE_INDEX_NAMES): walked at every check of its room and offers",
                self.s.names
            ));
        }
        // (The index dropped, its watch with it.)
        *kept = Kept::TooMany(Instant::now());
        None
    }

    /// Bytes of the folder held and promised: [`committed_in`]'s answer, from the index.
    fn committed(&self) -> u64 {
        self.with(|ix, dir| ix.count(dir))
            .unwrap_or_else(|| committed_in(&self.folder))
    }

    /// The offers waiting in the folder: [`all_pending_in`]'s answer, from the index.
    fn pending(&self) -> Vec<Pending> {
        self.with(|ix, dir| ix.pending(dir))
            .unwrap_or_else(|| all_pending_in(&self.folder))
    }

    /// File `id`'s names were changed here (a file kept, replaced or removed; an offer or
    /// its machines' list written or removed): looked at again at the next ask, so a file
    /// put under the name of another (even with the inode the other had) counts as it is.
    fn touched(&self, id: &str) {
        if !lf::valid_id(id) {
            return;
        }
        if let Kept::Made(ix) = &mut *self.kept.lock_ok()
            && !ix.full
        {
            if ix.touched.len() >= self.s.changed {
                ix.touched.clear();
                ix.full = true;
            } else {
                ix.touched.insert(id.to_owned());
            }
        }
    }
}

impl State {
    pub(super) fn new(cfg: &Config) -> State {
        let folder = Folder::new(cfg.data_dir.join("files"));
        // Uploads cut off before.
        if let Ok(rd) = std::fs::read_dir(folder.dir()) {
            for e in rd.flatten() {
                if e.file_name()
                    .to_str()
                    .is_some_and(|n| n.ends_with(".up.part"))
                {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let cap = cfg.files_max_gb.max(1) << 30;
        let mut rate = cfg.file_rate.filter(|r| *r > 0);
        // (`IDN_FILE_RATE` below the floor is refused; a program's own setting is raised.)
        if let Some(r) = rate.filter(|r| *r < lf::RATE_FLOOR) {
            idn_open_protocol::log::log(&format!(
                "site manager: file_rate {r} bytes per second is below {}; {} used",
                lf::RATE_FLOOR,
                lf::RATE_FLOOR
            ));
            rate = Some(lf::RATE_FLOOR);
        }
        let s = IndexSettings::of(cfg);
        // (`IDN_FILE_INDEX_WATCH=on` is refused there; a program's own setting is said.)
        if s.watch == Some(true) && !fw::AVAILABLE {
            idn_open_protocol::log::log(
                "site manager: file_index_watch is on, but this system has no folder watch \
                 here (Linux only so far): the file store's folder time and full walk used",
            );
        }
        // (Made at the first ask, from the disk.)
        let index = Arc::new(FolderIndex::new(folder.clone(), s));
        let ix = index.clone();
        State {
            budget: Budget::new(move || cap.saturating_sub(ix.committed())),
            index,
            folder,
            max: cfg.file_max_gb.max(1) << 30,
            cap,
            rate,
            per_link: cfg.file_fetches.max(1),
            uploads: Mutex::new(HashMap::new()),
            fetching: Mutex::new(HashSet::new()),
            fetches: Mutex::new(HashMap::new()),
            serving: Mutex::new(HashMap::new()),
            up: Mutex::new(HashMap::new()),
            down: Mutex::new(HashMap::new()),
            offering: Mutex::new(()),
        }
    }

    /// Machine `fp`'s link's cap one way (`map`); none without `IDN_FILE_RATE`.
    fn pacer(&self, map: &Mutex<HashMap<String, Arc<Pacer>>>, fp: &str) -> Option<Arc<Pacer>> {
        let rate = self.rate?;
        let mut m = map.lock_ok();
        if let Some(p) = m.get(fp) {
            return Some(p.clone());
        }
        let p = Pacer::new(rate)?;
        m.insert(fp.to_owned(), p.clone());
        Some(p)
    }

    fn semaphore(
        map: &Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
        fp: &str,
        n: usize,
    ) -> Arc<tokio::sync::Semaphore> {
        map.lock_ok()
            .entry(fp.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(n)))
            .clone()
    }

    /// Drops the per-machine limits no transfer holds now (a link ended), so the tables
    /// don't keep every machine ever linked; one is made again when next needed.
    fn prune(&self) {
        self.fetches
            .lock_ok()
            .retain(|_, s| Arc::strong_count(s) > 1);
        self.serving
            .lock_ok()
            .retain(|_, s| Arc::strong_count(s) > 1);
        self.up.lock_ok().retain(|_, p| Arc::strong_count(p) > 1);
        self.down.lock_ok().retain(|_, p| Arc::strong_count(p) > 1);
    }

    fn offer_path(&self, id: &str) -> PathBuf {
        self.folder.dir().join(format!("{id}.offer.json"))
    }

    fn to_path(&self, id: &str) -> PathBuf {
        self.folder.dir().join(format!("{id}.to.json"))
    }

    fn pending(&self, id: &str) -> Option<Pending> {
        pending_in(&self.folder, id)
    }

    /// Every offer waiting to be fetched (from the index).
    fn all_pending(&self) -> Vec<Pending> {
        self.index.pending()
    }

    /// Bytes a new file may still take (less what transfers under way have reserved).
    fn room(&self) -> u64 {
        self.budget.free()
    }

    /// Machines a file was offered to: none when it wasn't offered (or its record is
    /// unreadable for good); an error when the disk can't be read now.
    fn offered_to(&self, id: &str) -> io::Result<Vec<String>> {
        match std::fs::read(self.to_path(id)) {
            Ok(b) => Ok(serde_json::from_slice(&b).unwrap_or_default()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Machine `fp` added to those file `id` was offered to (read, changed and written
    /// back under one lock).
    fn add_offered(&self, id: &str, fp: &str) -> io::Result<()> {
        let _one = self.offering.lock_ok();
        let mut to = self.offered_to(id)?;
        if !to.iter().any(|f| f == fp) {
            to.push(fp.to_owned());
            let written = idn_common::fsutil::write_atomic(
                &self.to_path(id),
                &serde_json::to_vec(&to).unwrap_or_default(),
            );
            self.index.touched(id);
            written?;
        }
        Ok(())
    }
}

impl Config {
    /// Large files' settings from the environment (idn-link.md §L.9.2).
    pub(super) fn files_from_env(&mut self) -> io::Result<()> {
        let number = |name: &str, min: u64| -> io::Result<Option<u64>> {
            let Some(v) = idn_common::switches::value(name) else {
                return Ok(None);
            };
            match v.trim().parse::<u64>() {
                Ok(n) if n >= min => Ok(Some(n)),
                _ => Err(idn_common::err::invalid_input(format!(
                    "{name}: {v}: a whole number, at least {min}"
                ))),
            }
        };
        if let Some(n) = number("IDN_FILE_MAX_GB", 1)? {
            self.file_max_gb = n;
        }
        if let Some(n) = number("IDN_FILES_MAX_GB", 1)? {
            self.files_max_gb = n;
        }
        if let Some(v) = idn_common::switches::value("IDN_FILE_RATE") {
            self.file_rate = if idn_common::switches::says_off(&v) {
                None
            } else {
                // Bytes per second: a number meant as MB/s would crawl.
                match number("IDN_FILE_RATE", 1) {
                    Ok(Some(n)) if n < lf::RATE_FLOOR => {
                        return Err(idn_common::err::invalid_input(format!(
                            "IDN_FILE_RATE: {n} is bytes per second; at least {} (64 KiB/s); \
                             20 MB/s is 20000000, or 'off' for no cap",
                            lf::RATE_FLOOR
                        )));
                    }
                    r => r?,
                }
            };
        }
        if let Some(n) = number("IDN_FILE_FETCHES", 1)? {
            self.file_fetches = n as usize;
        }
        // The folder's index (side note N161).
        let ranged = |b: &Bounds| -> io::Result<Option<u64>> {
            idn_common::switches::value(b.name)
                .map(|v| b.parse(&v))
                .transpose()
        };
        if let Some(n) = ranged(&STILL_MS)? {
            self.file_index_still = Duration::from_millis(n);
        }
        if let Some(n) = ranged(&REWALK_S)? {
            self.file_index_rewalk = Duration::from_secs(n);
        }
        if let Some(n) = ranged(&NAMES)? {
            self.file_index_names = n as usize;
        }
        if let Some(n) = ranged(&CHANGED)? {
            self.file_index_changed = n as usize;
        }
        if let Some(v) = idn_common::switches::value("IDN_FILE_INDEX_WATCH") {
            self.file_index_watch = watch_setting(&v)?;
        }
        Ok(())
    }
}

/// Why an upload or offer is refused, for the HTTP API.
#[derive(Debug)]
pub enum FileRefused {
    /// No such file (404).
    NotFound,
    /// The id is taken by a file a machine sent (409).
    Taken,
    /// Over the largest file (413).
    TooLarge(u64),
    /// The store is full (507).
    NoRoom,
    /// Something else (an upload cut off: 400; the disk: 500).
    Io(io::Error),
}

impl std::fmt::Display for FileRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileRefused::NotFound => write!(f, "no such file"),
            FileRefused::Taken => write!(f, "that id is a file a machine sent"),
            FileRefused::TooLarge(max) => write!(f, "a file is at most {max} bytes here"),
            FileRefused::NoRoom => {
                write!(f, "the file store is full (nothing is deleted for room)")
            }
            FileRefused::Io(e) => write!(f, "{e}"),
        }
    }
}

impl SiteManager {
    /// The files kept (uploads and machines' files), oldest first.
    pub fn files(&self) -> Vec<FileInfo> {
        self.0.files.folder.list()
    }

    /// A file kept, and where it is.
    pub fn file(&self, id: &str) -> Option<(PathBuf, FileInfo)> {
        let f = &self.0.files.folder;
        let info = f.get(id)?;
        Some((f.path(id)?, info))
    }

    /// A file kept, opened with the description of exactly those bytes (to serve it);
    /// `Ok(None)` when there is no such file, an error when the disk can't be read now.
    pub fn open_file(&self, id: &str) -> io::Result<Option<(std::fs::File, FileInfo)>> {
        self.0.files.folder.open(id)
    }

    /// The largest file and the room left, bytes.
    pub fn file_limits(&self) -> (u64, u64) {
        (self.0.files.max, self.0.files.room())
    }

    /// An application's upload (`PUT /api/files/{id}?name=`), streamed to disk with its
    /// SHA-256; `length` (the body's, when said) reserved from the start. One uploaded
    /// before under `id` is replaced; a machine's file isn't, nor one a machine offered.
    pub async fn put_file<S, B, E>(
        &self,
        id: &str,
        name: &str,
        length: Option<u64>,
        body: S,
    ) -> Result<FileInfo, FileRefused>
    where
        S: futures::Stream<Item = Result<B, E>> + Unpin,
        B: AsRef<[u8]>,
        E: std::fmt::Display,
    {
        let st = &self.0.files;
        if !lf::valid_id(id) {
            return Err(FileRefused::Io(idn_common::err::invalid_input(
                "a file id: 1 to 64 letters, digits, '-' or '_'",
            )));
        }
        let had = {
            // (Under the uploads' lock: a machine's offer of this id can't come between.)
            let mut ups = st.uploads.lock_ok();
            let had = st.folder.get(id);
            if had.as_ref().is_some_and(|f| f.from.is_some()) || st.pending(id).is_some() {
                return Err(FileRefused::Taken);
            }
            *ups.entry(id.to_owned()).or_insert(0) += 1;
            had
        };
        struct Uploading<'a>(&'a State, String);
        impl Drop for Uploading<'_> {
            fn drop(&mut self) {
                let mut ups = self.0.uploads.lock_ok();
                if let Some(n) = ups.get_mut(&self.1) {
                    *n -= 1;
                    if *n == 0 {
                        ups.remove(&self.1);
                    }
                }
            }
        }
        let _up = Uploading(st, id.to_owned());
        // The one it replaces counts as room.
        let (index, cap, extra) = (st.index.clone(), st.cap, had.map_or(0, |f| f.size));
        let budget = st
            .budget
            .with_room(move || (cap + extra).saturating_sub(index.committed()));
        let r = lf::receive(body, &st.folder, id, name, st.max, &budget, length, None).await;
        // (Kept or not: the bytes may now be under the name of the ones replaced.)
        st.index.touched(id);
        r.map_err(|e| match e {
            lf::Refused::TooLarge(m) => FileRefused::TooLarge(m),
            lf::Refused::NoRoom => FileRefused::NoRoom,
            lf::Refused::Io(e) => FileRefused::Io(e),
        })
    }

    /// Deletes a file kept (and any fetch of it under way); whether it was there.
    pub fn delete_file(&self, id: &str) -> io::Result<bool> {
        let st = &self.0.files;
        if !lf::valid_id(id) {
            return Ok(false);
        }
        let offer = st.pending(id);
        let pending = std::fs::remove_file(st.offer_path(id)).is_ok();
        let _ = std::fs::remove_file(st.to_path(id));
        let was = st.folder.remove(id);
        st.index.touched(id);
        let was = was?;
        // A machine's offer dropped before it was fetched: its copy may go too.
        if pending && let Some(p) = offer {
            self.tell_taken(&p.fp, id);
        }
        Ok(was || pending)
    }

    /// Tells machine `fp` its copy of file `id` may go (`idn.file.taken`, store and
    /// forward): the file is here whole, or its offer was dropped for good.
    fn tell_taken(&self, fp: &str, id: &str) {
        let taken = Item::new(
            wire::OP_MESSAGE,
            lf::TAKEN,
            serde_json::to_vec(&serde_json::json!({ "id": id })).unwrap_or_default(),
        );
        if let Err(e) = self.send_down(fp, &taken) {
            idn_open_protocol::log::log(&format!(
                "files: {id}: telling the machine its copy may go: {e}"
            ));
        }
    }

    /// Offers file `id` to machine `fp` (`POST /api/machines/{fp}/files`): a message
    /// `idn.file.offer` sent down, delivered when the machine is next online; the machine
    /// then fetches it. `name` in place of the file's own. The message's id.
    pub fn offer_file(
        &self,
        fp: &str,
        id: &str,
        name: Option<&str>,
    ) -> Result<String, FileRefused> {
        let st = &self.0.files;
        let Some(info) = st.folder.get(id) else {
            return Err(FileRefused::NotFound);
        };
        st.add_offered(id, fp).map_err(FileRefused::Io)?;
        let offer = Offer {
            id: info.id,
            name: name.map_or(info.name, lf::clean_name),
            size: info.size,
            sha256: info.sha256,
        };
        let it = Item::new(
            wire::OP_MESSAGE,
            lf::OFFER,
            serde_json::to_vec(&offer).unwrap_or_default(),
        );
        self.send_down(fp, &it).map_err(FileRefused::Io)?;
        Ok(it.id_hex())
    }

    /// A machine's offer in a batch (`OP_FILE` of type `idn.file`): kept, acknowledged,
    /// and fetched in the background. The item's status: refused for good when it can't
    /// be taken here (too large, the store full, an id that isn't the machine's).
    pub(super) async fn file_offered(&self, fp: &str, it: &Item) -> u8 {
        // Off the runtime: the checks walk the store's folder and the offer is synced.
        let (me, fp2, it2) = (self.clone(), fp.to_owned(), it.clone());
        let (status, kept) = tokio::task::spawn_blocking(move || me.keep_offer(&fp2, &it2))
            .await
            .unwrap_or((wire::ST_ERROR, false));
        if kept {
            self.start_fetches(fp);
        }
        status
    }

    /// [`file_offered`](Self::file_offered)'s checks and the offer kept (blocking): the
    /// item's status, and whether the offer was kept now (its fetch to start).
    fn keep_offer(&self, fp: &str, it: &Item) -> (u8, bool) {
        let st = &self.0.files;
        let Ok(o) = serde_json::from_slice::<Offer>(&it.payload) else {
            return (wire::ST_REFUSED, false);
        };
        if !lf::valid_id(&o.id) || !lf::valid_sha256(&o.sha256) {
            return (wire::ST_REFUSED, false);
        }
        let m = self.machine(fp).map(|m| m.name).unwrap_or_default();
        // (Under the uploads' lock: an application's upload of this id can't start between
        // the checks and the offer kept.)
        let ups = st.uploads.lock_ok();
        if ups.contains_key(&o.id) {
            return (wire::ST_REFUSED, false);
        }
        if let Some(have) = st.folder.get(&o.id) {
            // Fetched already (its acknowledgement lost): the same again.
            return if have.from.as_deref() == Some(fp) {
                (wire::ST_DUPLICATE, false)
            } else {
                (wire::ST_REFUSED, false)
            };
        }
        if let Some(p) = st.pending(&o.id) {
            let status = if p.fp == fp {
                wire::ST_OK
            } else {
                wire::ST_REFUSED
            };
            return (status, false);
        }
        // Its room reserved until the offer is kept (from then on it counts as promised).
        let hold = (o.size <= st.max).then(|| st.budget.hold(o.size)).flatten();
        if hold.is_none() {
            idn_open_protocol::log::log(&format!(
                "site manager: {m}'s file {} ({} bytes) refused: {}",
                o.name,
                o.size,
                if o.size > st.max {
                    "over IDN_FILE_MAX_GB"
                } else {
                    "the file store is full (IDN_FILES_MAX_GB)"
                }
            ));
            return (wire::ST_REFUSED, false);
        }
        let p = Pending {
            fp: fp.to_owned(),
            item: it.id_hex(),
            time_ms: it.time_ms,
            offer: o,
        };
        let saved = std::fs::create_dir_all(st.folder.dir()).and_then(|_| {
            idn_common::fsutil::write_atomic(
                &st.offer_path(&p.offer.id),
                &serde_json::to_vec(&p).unwrap_or_default(),
            )
        });
        // (Counted as promised from the next ask on, before its room is let go.)
        st.index.touched(&p.offer.id);
        drop(hold);
        drop(ups);
        if saved.is_err() {
            return (wire::ST_ERROR, false);
        }
        (wire::ST_OK, true)
    }

    /// Fetches machine `fp`'s offers again while `link` lasts (they also start when an
    /// offer comes).
    pub(super) async fn follow_files(self, fp: String, link: Link) {
        loop {
            self.start_fetches(&fp);
            tokio::select! {
                _ = link.closed() => break,
                _ = tokio::time::sleep(RETRY) => {}
            }
        }
        self.0.files.prune();
    }

    /// Starts fetching each of machine `fp`'s offers not being fetched now.
    fn start_fetches(&self, fp: &str) {
        let st = &self.0.files;
        for p in st.all_pending().into_iter().filter(|p| p.fp == fp) {
            if !st.fetching.lock_ok().insert(p.offer.id.clone()) {
                continue;
            }
            let me = self.clone();
            tokio::spawn(async move {
                let id = p.offer.id.clone();
                let r = me.fetch_one(&p).await;
                me.0.files.fetching.lock_ok().remove(&id);
                me.fetch_ended(&p, r);
            });
        }
    }

    /// What a fetch of offer `p` came to, logged; the offer dropped (and the machine told
    /// its copy may go) only on the machine's final answer.
    fn fetch_ended(&self, p: &Pending, r: io::Result<Option<u64>>) {
        let name = self.machine(&p.fp).map(|m| m.name).unwrap_or_default();
        match r {
            Ok(None) => {}
            Ok(Some(size)) => idn_open_protocol::log::log(&format!(
                "site manager: {name}'s file {} ({size} bytes) received",
                p.offer.name
            )),
            // For good: the machine no longer has it, refused it, or it can't be taken
            // here. Not on a failure here (the disk, the folder's permissions), though of
            // the same kind: dropped, the machine deleted the only copy (bug run 2026-12).
            Err(e) if lf::is_final_answer(&e) => {
                idn_open_protocol::log::log(&format!(
                    "site manager: {name}'s file {} not fetched: {e}; dropped",
                    p.offer.name
                ));
                let _ = self.delete_file(&p.offer.id);
            }
            Err(e) => {
                static SAID: Mutex<idn_open_protocol::log::Throttle> = Mutex::new(
                    idn_open_protocol::log::Throttle::new(Duration::from_secs(60)),
                );
                SAID.lock_ok().log(
                    &format!(
                        "site manager: {name}'s file {} not fetched yet: {e} (tried again)",
                        p.offer.name
                    ),
                    "file fetch failures",
                );
            }
        }
    }

    /// One offer fetched (while the machine is online), kept, and its file event stored
    /// for the application; the file's size once done, `None` when the machine is offline.
    async fn fetch_one(&self, p: &Pending) -> io::Result<Option<u64>> {
        let st = &self.0.files;
        let id = &p.offer.id;
        // Kept already (a stop between keeping it and storing its event): the event now.
        let info = match st.folder.get(id) {
            Some(i) if i.from.as_deref() == Some(p.fp.as_str()) => {
                if let Some(v) = st.folder.version_part(id) {
                    let _ = std::fs::remove_file(v);
                    st.index.touched(id);
                }
                i
            }
            Some(_) => {
                // Another's file under this id (kept before the offer): the offer can't
                // be taken; the machine's copy goes.
                let _ = std::fs::remove_file(st.offer_path(id));
                st.index.touched(id);
                self.tell_taken(&p.fp, id);
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "another file has that id here",
                ));
            }
            None => {
                let Some(link) = self
                    .0
                    .online
                    .lock_ok()
                    .get(&p.fp)
                    .map(|(l, _, _)| l.clone())
                else {
                    return Ok(None);
                };
                let sem = State::semaphore(&st.fetches, &p.fp, st.per_link);
                let _permit = sem.acquire_owned().await.map_err(io::Error::other)?;
                // Deleted while it waited its turn (`delete_file`): not fetched, else the
                // file came back and its event reached the application (bug run 2026-12).
                if !st.offer_path(id).exists() {
                    return Ok(None);
                }
                let part = st
                    .folder
                    .part(id)
                    .ok_or_else(|| idn_common::err::invalid_input("not a file id"))?;
                let pace = st.pacer(&st.up, &p.fp);
                let limits = lf::Limits {
                    max_size: st.max,
                    pace: pace.as_deref(),
                };
                // Its room was promised when the offer was taken (counted in `committed`
                // until it lands, so other transfers can't take it): the fetch checks
                // only that the store isn't over its cap, its own promise counted free.
                let (cap, folder, index) = (st.cap, st.folder.clone(), st.index.clone());
                let (size, id2) = (p.offer.size, id.clone());
                let budget = Budget::new(move || {
                    let own = size.saturating_sub(part_len(&folder, &id2));
                    (cap + own).saturating_sub(index.committed())
                });
                // Where it goes on from (lab N29); started again from 0 if the file changed.
                let held = std::fs::metadata(&part).map_or(0, |m| m.len());
                if held > 0 {
                    let name = self.machine(&p.fp).map(|m| m.name).unwrap_or_default();
                    idn_open_protocol::log::log(&format!(
                        "site manager: {name}'s file {}: resuming at byte {held} of {}",
                        p.offer.name, p.offer.size
                    ));
                }
                let (got, ack) = lf::fetch(
                    &link,
                    id,
                    &part,
                    Some(p.offer.sha256.as_str()),
                    limits,
                    &budget,
                )
                .await?;
                // Deleted while it came: what came goes too, nothing kept or stored.
                if !st.offer_path(id).exists() {
                    let _ = st.folder.remove(id);
                    st.index.touched(id);
                    return Ok(None);
                }
                let info = FileInfo {
                    id: id.clone(),
                    name: lf::clean_name(&p.offer.name),
                    size: got.size,
                    sha256: got.sha256,
                    from: Some(p.fp.clone()),
                    time_ms: wire::now_ms(),
                };
                let (f, part2, info2) = (st.folder.clone(), part.clone(), info.clone());
                // Kept (moved into place, synced) before the machine hears it was taken: if
                // this fails, or the Site Manager stops first, the machine keeps its copy and
                // the next fetch resumes at the end.
                let kept = tokio::task::spawn_blocking(move || lf::keep(&f, &part2, &info2)).await;
                st.index.touched(id);
                kept.map_err(io::Error::other)??;
                ack.taken().await;
                info
            }
        };
        // The file event, stored under the offer's id (a repeat is dropped by it).
        let mut it = Item::new(
            wire::OP_FILE,
            lf::KIND,
            serde_json::to_vec(&serde_json::json!({
                "id": info.id, "name": info.name, "size": info.size, "sha256": info.sha256,
                "download": format!("/api/files/{}", info.id),
            }))
            .map_err(io::Error::other)?,
        );
        if let Some(b) = unhex16(&p.item) {
            it.id = b;
        }
        it.time_ms = p.time_ms;
        let (me, fp) = (self.clone(), p.fp.clone());
        tokio::task::spawn_blocking(move || me.store_all(&fp, vec![it]))
            .await
            .map_err(io::Error::other)??;
        let _ = std::fs::remove_file(st.offer_path(id));
        st.index.touched(id);
        // The machine deletes its copy on this too: one that missed the fetch's end
        // (the link dropped after the last byte) would otherwise keep it.
        self.tell_taken(&p.fp, id);
        Ok(Some(info.size))
    }

    /// A machine fetches a file offered to it (`OP_FETCH` on a stream it opened).
    pub(super) async fn serve_file(&self, fp: &str, mut send: LinkSend, recv: LinkRecv, it: &Item) {
        let st = &self.0.files;
        let sem = State::semaphore(&st.serving, fp, st.per_link);
        // More than its fetches at once wait their turn (answered "busy" only before the
        // machine would stop waiting for an answer).
        let Ok(Ok(_permit)) = tokio::time::timeout(lf::QUEUE_WAIT, sem.acquire_owned()).await
        else {
            let _ = wire::write_answer(&mut send, wire::ST_ERROR, b"busy: too many fetches").await;
            return;
        };
        let lookup = |id: &str| -> io::Result<Option<(std::fs::File, FileInfo)>> {
            // Only a file offered to this machine (a failure to read that is no answer).
            if !st.offered_to(id)?.iter().any(|f| f == fp) {
                return Ok(None);
            }
            st.folder.open(id)
        };
        let pace = st.pacer(&st.down, fp);
        match lf::serve(send, recv, it, lookup, pace.as_deref()).await {
            Ok(true) => {
                let name = self.machine(fp).map(|m| m.name).unwrap_or_default();
                idn_open_protocol::log::log(&format!("site manager: {name} took a file whole"));
            }
            Ok(false) => {}
            Err(e) => idn_open_protocol::log::log(&format!(
                "site manager: a file fetch by {}: {e}",
                &fp[..fp.len().min(8)]
            )),
        }
    }
}

use idn_link::transport::{Recv as LinkRecv, Send as LinkSend};

/// A 32-hex item id.
fn unhex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_offers_count_against_the_cap() {
        let d = std::env::temp_dir().join(format!("idn-sm-files-{}", lf::new_id()));
        let cfg = Config {
            data_dir: d.clone(),
            files_max_gb: 1,
            ..Default::default()
        };
        let st = State::new(&cfg);
        assert_eq!(st.room(), 1 << 30);
        std::fs::create_dir_all(st.folder.dir()).unwrap();
        let p = Pending {
            fp: "ab".repeat(32),
            item: "0f".repeat(16),
            time_ms: 1,
            offer: Offer {
                id: "0f".repeat(16),
                name: "a.bin".into(),
                size: 100 << 20,
                sha256: "cd".repeat(32),
            },
        };
        let record = serde_json::to_vec(&p).unwrap();
        std::fs::write(st.offer_path(&p.offer.id), &record).unwrap();
        // (The offer's small record is in the folder too, and counted.)
        let left = (1 << 30) - (100 << 20) - record.len() as u64;
        assert_eq!(st.room(), left);
        // What its fetch holds already is counted once.
        std::fs::write(st.folder.part(&p.offer.id).unwrap(), vec![0u8; 1000]).unwrap();
        assert_eq!(st.room(), left);
        // A transfer under way holds its room: another can't take it too.
        let h = st.budget.hold(left - 10).expect("fits");
        assert_eq!(st.room(), 10);
        assert!(st.budget.hold(11).is_none());
        drop(h);
        assert_eq!(st.room(), left);
        assert_eq!(unhex16(&p.item), Some([0x0f; 16]));
        assert!(st.offered_to("x").unwrap().is_empty());
        // Per-machine limits no transfer holds go when a link ends; held ones stay.
        let held = State::semaphore(&st.serving, "m1", 2);
        let _ = State::semaphore(&st.serving, "m2", 2);
        st.prune();
        assert_eq!(st.serving.lock_ok().len(), 1);
        assert!(Arc::ptr_eq(&held, &State::semaphore(&st.serving, "m1", 2)));
        let _ = std::fs::remove_dir_all(d);
    }

    /// Offers of one file to many machines at once: each machine kept in its list, none
    /// lost to another's write (bug run 2026-12).
    #[test]
    fn offers_at_once_keep_every_machine() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-offered");
        let st = State::new(&Config {
            data_dir: d.path().to_owned(),
            ..Default::default()
        });
        std::fs::create_dir_all(st.folder.dir()).unwrap();
        std::thread::scope(|s| {
            for t in 0..8 {
                let st = &st;
                s.spawn(move || {
                    for n in 0..25 {
                        st.add_offered("f1", &format!("m{t}-{n}")).unwrap();
                    }
                });
            }
        });
        let to = st.offered_to("f1").unwrap();
        assert_eq!(to.len(), 8 * 25, "every machine kept");
        // The same machine again: listed once.
        st.add_offered("f1", "m0-0").unwrap();
        assert_eq!(st.offered_to("f1").unwrap().len(), 8 * 25);
    }

    /// A fetch failing here (the folder's permissions, the disk) keeps the offer, and the
    /// machine its copy, though of the kind the machine's refusal has; the machine's final
    /// answer drops it and tells the machine (bug run 2026-12).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_machines_final_answer_drops_an_offer() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-final");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            quic: None,
            mqtt: None,
            stun: Vec::new(),
            ..Default::default()
        })
        .await
        .unwrap();
        let st = &sm.0.files;
        std::fs::create_dir_all(st.folder.dir()).unwrap();
        let p = Pending {
            fp: "ab".repeat(32),
            item: "0f".repeat(16),
            time_ms: 1,
            offer: Offer {
                id: "0f".repeat(16),
                name: "a.bin".into(),
                size: 10,
                sha256: "cd".repeat(32),
            },
        };
        std::fs::write(st.offer_path(&p.offer.id), serde_json::to_vec(&p).unwrap()).unwrap();
        sm.fetch_ended(&p, Err(io::Error::from(io::ErrorKind::PermissionDenied)));
        assert!(st.pending(&p.offer.id).is_some(), "the offer is kept");
        assert!(
            sm.next_down(&p.fp).unwrap().is_none(),
            "the machine isn't told"
        );
        let refused = lf::final_answer(io::ErrorKind::PermissionDenied, "refused: no");
        sm.fetch_ended(&p, Err(refused));
        assert!(st.pending(&p.offer.id).is_none(), "the offer is dropped");
        let (_, taken) = sm.next_down(&p.fp).unwrap().expect("the machine is told");
        assert_eq!(taken.kind, lf::TAKEN);
    }

    // ---- the folder's index (side note N161)

    /// An offer from machine `ab…` of `size` bytes as file `id`.
    fn an_offer(id: &str, size: u64) -> Pending {
        Pending {
            fp: "ab".repeat(32),
            item: "0f".repeat(16),
            time_ms: 1,
            offer: Offer {
                id: id.to_owned(),
                name: "a.bin".into(),
                size,
                sha256: "cd".repeat(32),
            },
        }
    }

    /// Offer `p` kept in the folder (as a machine's offer is), told to the index.
    fn keep(st: &State, p: &Pending) {
        idn_common::fsutil::write_atomic(
            &st.offer_path(&p.offer.id),
            &serde_json::to_vec(p).unwrap(),
        )
        .unwrap();
        st.index.touched(&p.offer.id);
    }

    /// A file put in place as `id` (as an upload or a fetch keeps one), told to the index.
    fn put(st: &State, id: &str, bytes: &[u8]) {
        let tmp = st
            .folder
            .dir()
            .join(format!("{id}.{}.up.part", lf::new_id()));
        std::fs::write(&tmp, bytes).unwrap();
        let info = FileInfo {
            id: id.to_owned(),
            name: "a.bin".into(),
            size: bytes.len() as u64,
            sha256: "cd".repeat(32),
            from: None,
            time_ms: 1,
        };
        st.folder.put(&tmp, &info).unwrap();
        st.index.touched(id);
    }

    /// `n` bytes written onto the end of the file at `path`, in place.
    fn append(path: &Path, n: usize) {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(&vec![5u8; n])
            .unwrap();
    }

    /// The index's answer is the walk's (and that answer).
    #[track_caller]
    fn same(st: &State) -> u64 {
        let walk = committed_in(&st.folder);
        assert_eq!(st.index.committed(), walk, "the index answers as the walk");
        walk
    }

    /// The index as if the folder had been still a while when last listed, at folder time
    /// `stamp`: not listed again until the folder's time is another.
    fn still(st: &State, stamp: Option<SystemTime>) {
        let mut k = st.index.kept.lock_ok();
        let Kept::Made(ix) = &mut *k else {
            panic!("the index is made");
        };
        ix.relist = false;
        ix.stamp = stamp;
    }

    /// Files kept, replaced and removed here, an offer kept, its fetch growing in place,
    /// and the offer dropped: the index answers as the walk at each step, also when only
    /// the names told to it are looked at (side note N161).
    #[test]
    fn the_index_answers_as_the_walk_after_changes_here() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-index");
        let st = State::new(&Config {
            data_dir: d.path().to_owned(),
            ..Default::default()
        });
        assert_eq!(same(&st), 0, "no folder yet");
        std::fs::create_dir_all(st.folder.dir()).unwrap();
        for i in 0..20 {
            put(&st, &format!("f{i}"), &vec![7u8; 100 * i]);
            same(&st);
        }
        // Replaced under the same name.
        put(&st, "f3", &[2u8; 5000]);
        same(&st);
        // An offer kept; what its fetch holds, growing in place, counted once.
        let p = an_offer(&"0f".repeat(16), 1 << 20);
        keep(&st, &p);
        let promised = same(&st);
        let part = st.folder.part(&p.offer.id).unwrap();
        std::fs::write(&part, vec![0u8; 1000]).unwrap();
        assert_eq!(same(&st), promised);
        append(&part, 4000);
        assert_eq!(same(&st), promised);
        // A file removed; the offer dropped, its part with it.
        st.folder.remove("f5").unwrap();
        st.index.touched("f5");
        same(&st);
        std::fs::remove_file(st.offer_path(&p.offer.id)).unwrap();
        st.folder.remove(&p.offer.id).unwrap();
        st.index.touched(&p.offer.id);
        same(&st);
        // Changed here, the folder's time taken as already listed: the names told to the
        // index are looked at again, and nothing else is needed.
        st.folder.remove("f7").unwrap();
        st.index.touched("f7");
        put(&st, "f8", &[3u8; 333]);
        let q = an_offer("g2", 70_000);
        keep(&st, &q);
        still(&st, folder_time(st.folder.dir()));
        same(&st);
    }

    /// After a stop (a crash too) the index is made again from the disk: what changed
    /// while nothing ran is counted (side note N161).
    #[test]
    fn the_index_is_made_again_from_the_disk_after_a_restart() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-index-restart");
        let cfg = Config {
            data_dir: d.path().to_owned(),
            ..Default::default()
        };
        let st = State::new(&cfg);
        std::fs::create_dir_all(st.folder.dir()).unwrap();
        for i in 0..5 {
            put(&st, &format!("r{i}"), &vec![1u8; 1000 + i]);
        }
        keep(&st, &an_offer("r9", 50_000));
        let before = same(&st);
        drop(st);
        // While stopped: a file's bytes gone (its description left), a fetch's part left,
        // an upload cut off (removed at the start).
        let dir = d.path().join("files");
        std::fs::remove_file(dir.join("r1")).unwrap();
        std::fs::write(dir.join("r9.part"), vec![0u8; 20_000]).unwrap();
        std::fs::write(dir.join("r2.abc.up.part"), vec![0u8; 3000]).unwrap();
        let st = State::new(&cfg);
        assert!(!dir.join("r2.abc.up.part").exists());
        assert_eq!(
            same(&st),
            before - 1001,
            "the part counted once, r1's bytes gone"
        );
    }

    /// Names made, removed or replaced by another program (nothing told to the index) are
    /// seen once the folder's time shows a change; a fetch's part growing in place at every
    /// ask; bytes written into a kept file in place (no time shows that) at the next full
    /// walk (side note N161). The folder not watched (as where there is no watch).
    #[test]
    fn the_index_sees_changes_from_outside() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-index-outside");
        let st = State::new(&Config {
            data_dir: d.path().to_owned(),
            file_index_watch: Some(false),
            ..Default::default()
        });
        let dir = st.folder.dir().to_owned();
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..10 {
            put(&st, &format!("f{i}"), &vec![7u8; 100 + i]);
        }
        same(&st);
        // Made, removed and replaced under its name by another program.
        std::fs::write(dir.join("stray.bin"), [0u8; 777]).unwrap();
        std::fs::remove_file(dir.join("f2")).unwrap();
        let tmp = dir.join("elsewhere.tmp");
        std::fs::write(&tmp, vec![9u8; 4321]).unwrap();
        std::fs::rename(&tmp, dir.join("f4")).unwrap();
        same(&st);
        // The folder's time moved on from the one last listed: listed again.
        still(&st, Some(SystemTime::UNIX_EPOCH));
        std::fs::remove_file(dir.join("stray.bin")).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("x"), [0u8; 55]).unwrap();
        same(&st);
        // An offer and its part put there by another program, the part then growing in
        // place while the folder's time says nothing new.
        let p = an_offer("g1", 10_000);
        std::fs::write(st.offer_path("g1"), serde_json::to_vec(&p).unwrap()).unwrap();
        std::fs::write(dir.join("g1.part"), [0u8; 100]).unwrap();
        same(&st);
        still(&st, folder_time(&dir));
        append(&dir.join("g1.part"), 900);
        same(&st);
        // Bytes written into a kept file in place: no time shows it, so not counted until
        // the next full walk.
        let held = st.index.committed();
        append(&dir.join("f6"), 50);
        assert_eq!(st.index.committed(), held, "not seen yet");
        assert_eq!(committed_in(&st.folder), held + 50);
        if let Kept::Made(ix) = &mut *st.index.kept.lock_ok() {
            ix.full = true;
        }
        assert_eq!(same(&st), held + 50);
    }

    /// A folder with more names than the index holds is walked at every ask, as before
    /// the index (side note N161).
    #[test]
    fn a_folder_with_too_many_names_is_walked() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-index-many");
        let folder = Folder::new(d.path().join("files"));
        std::fs::create_dir_all(folder.dir()).unwrap();
        let ix = FolderIndex::new(
            folder.clone(),
            IndexSettings {
                names: 4,
                ..IndexSettings::of(&Config::default())
            },
        );
        let make = |i: usize| {
            std::fs::write(folder.dir().join(format!("t{i}")), vec![0u8; 10 * (i + 1)]).unwrap()
        };
        (0..3).for_each(&make);
        assert_eq!(ix.committed(), committed_in(&folder));
        assert!(matches!(*ix.kept.lock_ok(), Kept::Made(_)));
        (3..6).for_each(&make);
        assert_eq!(ix.committed(), committed_in(&folder));
        assert!(matches!(*ix.kept.lock_ok(), Kept::TooMany(_)));
        // (Nothing kept to be told.)
        ix.touched("t1");
        std::fs::remove_file(folder.dir().join("t1")).unwrap();
        assert_eq!(ix.committed(), committed_in(&folder));
        // The offers waiting: walked too.
        assert!(ix.pending().is_empty());
    }

    /// A listing of the folder that fails (the process out of descriptors) leaves the index
    /// as it was: nothing taken for gone, the full walk's timer not restarted, and the
    /// folder listed again (walked whole, if that one was to be) at the next ask (bug run
    /// 2026-12b B5: the index emptied and stayed so until the next full walk).
    #[test]
    fn a_listing_that_fails_keeps_the_index() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-index-fails");
        let st = State::new(&Config {
            data_dir: d.path().to_owned(),
            file_index_watch: Some(false),
            ..Default::default()
        });
        let dir = st.folder.dir().to_owned();
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..4 {
            put(&st, &format!("e{i}"), &vec![3u8; 500 + i]);
        }
        keep(&st, &an_offer("e9", 40_000));
        let held = same(&st);
        let fail_next = |whole: bool| {
            let mut k = st.index.kept.lock_ok();
            let Kept::Made(ix) = &mut *k else {
                panic!("the index is made");
            };
            ix.fail_lists = 1;
            ix.relist = true;
            ix.full = whole;
            ix.walked
        };
        // A listing that fails: the room and the offers as last listed.
        fail_next(false);
        assert_eq!(st.index.committed(), held, "nothing taken for gone");
        assert_eq!(same_offers(&st), 1);
        // A full walk that fails: the same, and it is still due, its timer as it was.
        let walked = fail_next(true);
        std::fs::remove_file(dir.join("e1")).unwrap();
        assert_eq!(st.index.committed(), held, "as last listed");
        let (_, walks_then, _) = walks(&st);
        {
            let k = st.index.kept.lock_ok();
            let Kept::Made(ix) = &*k else {
                panic!("the index is made");
            };
            assert!(ix.full && ix.relist && ix.walked == walked && ix.list_failed);
        }
        // The next ask walks it whole, and sees what changed meanwhile.
        assert_eq!(same(&st), held - 501);
        let (_, walks_now, _) = walks(&st);
        assert_eq!(walks_now, walks_then + 1);
        assert_eq!(same_offers(&st), 1);
    }

    /// The index's listings and full walks of the folder so far, and whether it is watched.
    fn walks(st: &State) -> (u32, u32, bool) {
        match &*st.index.kept.lock_ok() {
            Kept::Made(ix) => (ix.lists, ix.walks, ix.watched()),
            _ => panic!("the index is made"),
        }
    }

    /// What a watch heard, given to the index.
    fn heard(st: &State, got: Vec<Heard>) {
        let mut k = st.index.kept.lock_ok();
        let Kept::Made(ix) = &mut *k else {
            panic!("the index is made");
        };
        ix.take_in(got);
    }

    /// The index's offers waiting are the walk's (in no set order); how many.
    #[track_caller]
    fn same_offers(st: &State) -> usize {
        let key = |p: &Pending| serde_json::to_string(p).unwrap();
        let mut walk: Vec<String> = all_pending_in(&st.folder).iter().map(key).collect();
        let mut ix: Vec<String> = st.all_pending().iter().map(key).collect();
        walk.sort();
        ix.sort();
        assert_eq!(ix, walk, "the index's offers are the walk's");
        walk.len()
    }

    /// Asks until the index answers as the walk (a watch's news may come late on a loaded
    /// machine), for half a minute at most; that answer.
    #[cfg(target_os = "linux")]
    #[track_caller]
    fn soon(st: &State) -> u64 {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let (ix, walk) = (st.index.committed(), committed_in(&st.folder));
            if ix == walk {
                return walk;
            }
            assert!(
                Instant::now() < until,
                "the index says {ix}, the walk {walk}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Each of the index's settings taken within its bounds and refused past them, naming
    /// itself; a program's own values brought within them; today's values the defaults.
    #[test]
    fn the_index_settings_have_bounds() {
        for b in [&STILL_MS, &REWALK_S, &NAMES, &CHANGED] {
            assert_eq!(b.parse(&b.lo.to_string()).unwrap(), b.lo);
            assert_eq!(b.parse(&format!(" {} ", b.hi)).unwrap(), b.hi);
            for v in [
                (b.lo - 1).to_string(),
                (b.hi + 1).to_string(),
                "x".to_owned(),
                "-1".to_owned(),
                String::new(),
            ] {
                let e = b.parse(&v).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
                assert!(e.to_string().starts_with(b.name), "{e}");
            }
            assert_eq!(b.clamp(0), b.lo);
            assert_eq!(b.clamp(u64::MAX), b.hi);
        }
        let s = IndexSettings::of(&Config::default());
        assert_eq!(
            (s.still, s.rewalk, s.names, s.changed, s.watch),
            (STILL_FOR, REWALK, MAX_NAMES, MAX_TOUCHED, None)
        );
        let s = IndexSettings::of(&Config {
            file_index_still: Duration::ZERO,
            file_index_rewalk: Duration::from_secs(1 << 40),
            file_index_names: 1,
            file_index_changed: usize::MAX,
            ..Default::default()
        });
        assert_eq!(s.still, Duration::from_millis(STILL_MS.lo));
        assert_eq!(s.rewalk, Duration::from_secs(REWALK_S.hi));
        assert_eq!(s.names as u64, NAMES.lo);
        assert_eq!(s.changed as u64, CHANGED.hi);
        assert_eq!(watch_setting("auto").unwrap(), None);
        assert_eq!(watch_setting(" Auto ").unwrap(), None);
        assert_eq!(watch_setting("off").unwrap(), Some(false));
        // On: refused where there is no watch, saying so.
        match watch_setting("on") {
            Ok(v) => assert!(fw::AVAILABLE && v == Some(true)),
            Err(e) => assert!(!fw::AVAILABLE && e.to_string().contains("no folder watch")),
        }
        let e = watch_setting("sometimes").unwrap_err();
        assert!(e.to_string().starts_with("IDN_FILE_INDEX_WATCH"), "{e}");
    }

    /// The offers waiting come from the index, the same as a walk of the folder finds them:
    /// kept and dropped here, one whose record isn't an offer, one whose name isn't an id's,
    /// one whose record names another id, written by another program; watched or not
    /// (side note N161).
    #[test]
    fn the_offers_waiting_come_from_the_index() {
        for watch in [Some(false), None] {
            let d = idn_common::testing::TempDir::new("idn-sm-files-index-offers");
            let st = State::new(&Config {
                data_dir: d.path().to_owned(),
                file_index_watch: watch,
                ..Default::default()
            });
            let dir = st.folder.dir().to_owned();
            assert_eq!(same_offers(&st), 0, "no folder yet");
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..5 {
                keep(&st, &an_offer(&format!("o{i}"), 1000 + i));
            }
            put(&st, "f1", &[1u8; 10]);
            assert_eq!(same_offers(&st), 5);
            std::fs::remove_file(st.offer_path("o2")).unwrap();
            st.index.touched("o2");
            assert_eq!(same_offers(&st), 4);
            std::fs::write(st.offer_path("bad"), b"{not json").unwrap();
            std::fs::write(
                dir.join("not an id.offer.json"),
                serde_json::to_vec(&an_offer("x", 1)).unwrap(),
            )
            .unwrap();
            std::fs::write(
                st.offer_path("o7"),
                serde_json::to_vec(&an_offer("other", 5)).unwrap(),
            )
            .unwrap();
            std::fs::write(dir.join("o1.part"), [0u8; 300]).unwrap();
            assert_eq!(same_offers(&st), 5);
            same(&st);
        }
    }

    /// Some of what the watch heard lost (its queue overflowed), or the watch ended (the
    /// folder removed or moved): the folder is walked whole at the next ask, so bytes
    /// written into a kept file in place, which nothing else shows, are counted.
    #[test]
    fn lost_news_walks_the_folder_whole() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-index-lost");
        let st = State::new(&Config {
            data_dir: d.path().to_owned(),
            file_index_watch: Some(false),
            file_index_rewalk: Duration::from_secs(REWALK_S.hi),
            ..Default::default()
        });
        let dir = st.folder.dir().to_owned();
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..5 {
            put(&st, &format!("f{i}"), &vec![7u8; 100 + i]);
        }
        let held = same(&st);
        let (_, w, _) = walks(&st);
        append(&dir.join("f1"), 50);
        assert_eq!(st.index.committed(), held, "not seen yet");
        heard(&st, vec![Heard::Name("f3".into()), Heard::Lost]);
        assert_eq!(same(&st), held + 50);
        assert_eq!(walks(&st).1, w + 1, "walked whole");
        append(&dir.join("f2"), 50);
        heard(&st, vec![Heard::Ended]);
        assert_eq!(same(&st), held + 100);
        assert_eq!(walks(&st).1, w + 2, "walked whole");
    }

    /// With the folder watched (Linux: inotify), names made, removed and renamed by
    /// another program, an offer written there, and bytes written into a kept file in place
    /// (which no folder time shows) are counted at the next ask, without a listing of the
    /// folder; the folder moved away and another made in its place: walked whole and
    /// watched again.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_watch_hears_changes_at_once() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-index-watch");
        let st = State::new(&Config {
            data_dir: d.path().to_owned(),
            file_index_watch: Some(true),
            // (No full walk on the timer here, however slow the machine.)
            file_index_rewalk: Duration::from_secs(REWALK_S.hi),
            ..Default::default()
        });
        let dir = st.folder.dir().to_owned();
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..6 {
            put(&st, &format!("f{i}"), &vec![7u8; 100 + i]);
        }
        same(&st);
        let (lists, w, watched) = walks(&st);
        assert!(watched, "the folder is watched");
        std::fs::write(dir.join("stray.bin"), [0u8; 777]).unwrap();
        std::fs::remove_file(dir.join("f2")).unwrap();
        std::fs::rename(dir.join("f3"), dir.join("f9")).unwrap();
        append(&dir.join("f4"), 50);
        let p = an_offer("g1", 10_000);
        std::fs::write(st.offer_path("g1"), serde_json::to_vec(&p).unwrap()).unwrap();
        soon(&st);
        assert_eq!(same_offers(&st), 1);
        assert_eq!(walks(&st), (lists, w, true), "heard, not listed");
        // Moved away, another folder made in its place.
        std::fs::rename(&dir, d.path().join("files-before")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("n1"), [1u8; 10]).unwrap();
        soon(&st);
        let (_, w2, watched) = walks(&st);
        assert!(w2 > w, "walked whole");
        assert!(watched, "watched again");
        std::fs::write(dir.join("n2"), [1u8; 20]).unwrap();
        soon(&st);
        assert_eq!(walks(&st).1, w2, "heard, not walked");
    }

    /// The watch's queue overflowing (one name made and removed until it does) walks the
    /// folder whole, and the folder stays watched. Skipped where the system's queue is too
    /// long to fill quickly.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_overflow_of_the_watch_walks_the_folder_whole() {
        let Some(max) = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|m| *m <= 65_536)
        else {
            eprintln!("skipped: the system's inotify queue is too long to fill here");
            return;
        };
        let d = idn_common::testing::TempDir::new("idn-sm-files-index-overflow");
        let st = State::new(&Config {
            data_dir: d.path().to_owned(),
            file_index_watch: Some(true),
            file_index_rewalk: Duration::from_secs(REWALK_S.hi),
            ..Default::default()
        });
        let dir = st.folder.dir().to_owned();
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..3 {
            put(&st, &format!("f{i}"), &vec![7u8; 100 + i]);
        }
        same(&st);
        let (_, w, watched) = walks(&st);
        assert!(watched, "the folder is watched");
        // Three events each (made, closed, removed): half the queue's length in turns fills it.
        let churn = dir.join("churn.tmp");
        for _ in 0..max / 2 + 16 {
            drop(std::fs::File::create(&churn).unwrap());
            std::fs::remove_file(&churn).unwrap();
        }
        // (Read a share of the queue at each ask: the overflow comes at its end.)
        let until = Instant::now() + Duration::from_secs(60);
        while walks(&st).1 == w {
            assert!(Instant::now() < until, "no full walk after the overflow");
            st.index.committed();
        }
        soon(&st);
        assert!(walks(&st).2, "still watched");
    }
}
