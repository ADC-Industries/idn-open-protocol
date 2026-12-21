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
//! Limits ([`Config::files`]): the largest file, the store's total (a new upload or fetch that
//! doesn't fit is refused, nothing deleted for it), a byte rate each way, fetches at once
//! per machine each way.
//!
//! What the folder holds and promises (asked before every upload, offer and fetch) and the
//! offers waiting in it come from an index kept in memory ([`FolderIndex`]), not a walk of
//! the folder each time: with thousands of files that walk was slow.

use super::files_watch::{self as fw, Heard, Watch};
use super::*;
use idn_link::files::{self as lf, Budget, FileInfo, Folder, Offer, Pacer};
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

mod entries;
mod index;
mod transfers;
use entries::*;
pub(super) use entries::{
    CHANGED, MAX_NAMES, MAX_TOUCHED, NAMES, REWALK, REWALK_S, STILL_FOR, STILL_MS,
};
pub(super) use index::FolderIndex;
#[cfg(test)]
use index::*;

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
    /// old list, and the second written lost the first's machine.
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

// ---- what the folder holds and promises, kept in memory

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
        let cap = cfg.files.store_max_gb.max(1) << 30;
        let mut rate = cfg.files.rate.filter(|r| *r > 0);
        // (`IDN_FILE_RATE` below the floor is refused; a program's own setting is raised.)
        if let Some(r) = rate.filter(|r| *r < lf::RATE_FLOOR) {
            log_as(
                cfg.log_name.as_deref(),
                &format!(
                    "site manager: files.rate {r} bytes per second is below {}; {} used",
                    lf::RATE_FLOOR,
                    lf::RATE_FLOOR
                ),
            );
            rate = Some(lf::RATE_FLOOR);
        }
        let s = IndexSettings::of(cfg);
        // (`IDN_FILE_INDEX_WATCH=on` is refused there; a program's own setting is said.)
        if s.watch == Some(true) && !fw::AVAILABLE {
            log_as(
                cfg.log_name.as_deref(),
                "site manager: files.index_watch is on, but this system has no folder watch \
                 here (Linux only so far): the file store's folder time and full walk used",
            );
        }
        // (Made at the first ask, from the disk.)
        let index = Arc::new(FolderIndex::new(folder.clone(), s, cfg.log_name.clone()));
        let ix = index.clone();
        State {
            budget: Budget::new(move || cap.saturating_sub(ix.committed())),
            index,
            folder,
            max: cfg.files.max_gb.max(1) << 30,
            cap,
            rate,
            per_link: cfg.files.fetches.max(1),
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

impl FileLimits {
    /// These limits from the environment: large files' (idn-link.md §L.9.2):
    /// `IDN_FILE_MAX_GB`, `IDN_FILES_MAX_GB`, `IDN_FILE_RATE` (bytes per second; `off`:
    /// none) and `IDN_FILE_FETCHES`; the file store's index: `IDN_FILE_INDEX_STILL_MS`
    /// (100 to 60000), `IDN_FILE_INDEX_REWALK_S` (5 to 86400), `IDN_FILE_INDEX_NAMES` (100
    /// to 5000000), `IDN_FILE_INDEX_CHANGED` (16 to 1000000) and `IDN_FILE_INDEX_WATCH`
    /// (`auto`, `on`, `off`).
    pub fn from_env(&mut self) -> io::Result<()> {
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
            self.max_gb = n;
        }
        if let Some(n) = number("IDN_FILES_MAX_GB", 1)? {
            self.store_max_gb = n;
        }
        if let Some(v) = idn_common::switches::value("IDN_FILE_RATE") {
            self.rate = if idn_common::switches::says_off(&v) {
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
            self.fetches = n as usize;
        }
        // The folder's index.
        let ranged = |b: &Bounds| -> io::Result<Option<u64>> {
            idn_common::switches::value(b.name)
                .map(|v| b.parse(&v))
                .transpose()
        };
        if let Some(n) = ranged(&STILL_MS)? {
            self.index_still = Duration::from_millis(n);
        }
        if let Some(n) = ranged(&REWALK_S)? {
            self.index_rewalk = Duration::from_secs(n);
        }
        if let Some(n) = ranged(&NAMES)? {
            self.index_names = n as usize;
        }
        if let Some(n) = ranged(&CHANGED)? {
            self.index_changed = n as usize;
        }
        if let Some(v) = idn_common::switches::value("IDN_FILE_INDEX_WATCH") {
            self.index_watch = watch_setting(&v)?;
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
mod tests;
