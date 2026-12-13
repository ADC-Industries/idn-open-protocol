//! Large files over the link (idn-link.md §L.9.2), shared by the Node and the Site
//! Manager: the folder files are kept in, an upload streamed to disk with its SHA-256,
//! serving a file over HTTP with ranges, and the fetch exchange of idn-extensions.md
//! §E.12.5 on an `OP_FETCH` stream (offset and version to resume; whole only once the
//! fetcher has read to the end).
//!
//! On the link: the fetcher opens a stream and sends an `OP_FETCH` item whose payload is
//! `<idn_fetch id=… offset=… version=…/>`. The holder answers a status, a length and
//! `<idn_file size=… version=… name=…/>` (`version` the file's SHA-256), then the bytes
//! from `offset`, then ends its side. `ST_UNKNOWN`: no such file; `ST_REFUSED`: refused;
//! [`FETCH_CHANGED`] (4): the file isn't the version asked for, or more is held than it
//! has: the answer describes the new version and its bytes start at 0 (as the channel's,
//! §E.12.5); `ST_ERROR` with [`CHANGED`]: the file under the offer changed on disk (asked
//! again from the start).
//! The fetcher reads to the end of the stream, checks the SHA-256, keeps the file (on
//! disk, synced), and only then writes one byte and ends its side ([`Ack::taken`]): the
//! holder, seeing that byte, knows the file was taken whole and may delete its copy (a
//! WebSocket's yamux acknowledges no stream's end, idn-extensions.md §E.12.8).

use crate::transport::{Link, Recv, Send};
use crate::wire::{self, Item};
use idn_common::fsutil::sync_dir;
use idn_common::sync::LockOk as _;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// A file of at most this many bytes still goes inside its `OP_FILE` item (idn-link.md
/// §L.9.2); a larger one is offered and fetched.
pub const INLINE_MAX: u64 = 64 << 10;
/// The type of a machine's offer (`OP_FILE`, JSON `{"id", "name", "size", "sha256"}`)
/// and of the file event the Site Manager hands applications once it has the file.
pub const KIND: &str = "idn.file";
/// The type of the Site Manager's offer to a machine (a message sent down, JSON `{"id",
/// "name", "size", "sha256"}`).
pub const OFFER: &str = "idn.file.offer";
/// The type of the Site Manager's word that the machine's copy of a file it offered may go
/// (a message sent down, JSON `{"id"}`): the Site Manager has it whole (even if the machine
/// missed the end of the fetch), or has dropped the offer for good.
pub const TAKEN: &str = "idn.file.taken";
/// File streams' priority on QUIC: below everything else on the link.
pub const PRIORITY: i32 = idn_open_protocol::mux::priority::FILES;
/// Why a fetch is answered `ST_ERROR` when the file under the offer isn't the one offered
/// any more (its size changed on disk: the new version isn't known).
pub const CHANGED: &str = "changed";
/// A fetch's status (§E.12.5): the file changed since the version asked for; the answer
/// describes the new one and its bytes start at 0.
pub const FETCH_CHANGED: u8 = 4;
/// The largest file by default, bytes (16 GiB).
pub const MAX_DEFAULT: u64 = 16 << 30;
/// Fetches at once per link each way, by default.
pub const FETCHES_DEFAULT: usize = 4;
/// The lowest byte rate that is sensible as a cap (64 KiB/s): the Site Manager refuses a
/// lower `IDN_FILE_RATE`; the Node says a lower `max_rate` is likely a mistake.
pub const RATE_FLOOR: u64 = 64 << 10;
/// How long a holder waits for a turn to serve a fetch (more than its fetches at once):
/// under the fetcher's wait for an answer, so it is answered "busy" rather than cut off.
pub const QUEUE_WAIT: Duration = Duration::from_secs(25);

const CHUNK: usize = 256 << 10;
/// How long the holder may take to answer a fetch.
const ANSWER_WAIT: Duration = Duration::from_secs(30);
/// No byte for this long in the middle of a file: the fetch fails (and is resumed).
const STALL: Duration = Duration::from_secs(60);
/// How long the end of the stream (the fetcher's) and its acknowledgement (the holder's)
/// may take after the last byte.
const END_WAIT: Duration = Duration::from_secs(30);
/// Starts over at 0 at most this often in one fetch (the file changed again and again).
const RESTARTS: usize = 3;
/// Room reserved at a time for an upload of unknown length (fewer looks at the disk).
const GROW_STEP: u64 = 64 << 20;
/// A put's new description (`<id>.json.new`) older than this is of a put cut short (a put
/// takes milliseconds): finished or undone when the file is next looked at
/// ([`Folder::mend`]).
const MEND_AFTER: Duration = Duration::from_secs(60);

/// A file kept: its id, name, size and SHA-256 (64 hex), who sent it (a machine's
/// fingerprint; none: an application's upload) and when it was complete.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileInfo {
    /// Its id ([`valid_id`]).
    pub id: String,
    /// Its name ([`clean_name`]).
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// SHA-256, 64 hex digits.
    pub sha256: String,
    /// The machine that sent it (fingerprint); none: an application's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Milliseconds since 1970 when it was whole here.
    #[serde(default)]
    pub time_ms: i64,
}

/// An offer (`OP_FILE` up, `idn.file.offer` down): what the fetcher asks for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Offer {
    /// The file's id at the holder.
    pub id: String,
    /// Its name.
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// SHA-256, 64 hex digits.
    pub sha256: String,
}

/// A file id: 1 to 64 letters, digits, `-` or `_` (hex, a UUID), so it is always one
/// path component of its own. Checked everywhere a path is made from one.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A new file id: 32 hex digits, random.
pub fn new_id() -> String {
    idn_common::hex::hex(&idn_open_protocol::random::secure_random::<16>())
}

/// A file's name as kept and shown: its last path component, no control characters, at
/// most 255 characters; `file` when nothing is left. Never used as a path here.
pub fn clean_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let s: String = last.chars().filter(|c| !c.is_control()).take(255).collect();
    let s = s.trim();
    if s.is_empty() || s == "." || s == ".." {
        "file".to_owned()
    } else {
        s.to_owned()
    }
}

/// A SHA-256 as 64 hex digits.
pub fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Bytes under `dir`, all of it (files being written too); links not followed.
pub fn dir_bytes(dir: &Path) -> u64 {
    let mut n = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => n += e.metadata().map_or(0, |m| m.len()),
                _ => {}
            }
        }
    }
    n
}

/// A folder of files: `<id>` (the bytes), `<id>.json` (its [`FileInfo`]), `<id>.json.new`
/// (the description of a file being put in place), `<id>.part` (a fetch under way) and
/// `<id>.v.part` (the version that fetch is of).
#[derive(Debug, Clone)]
pub struct Folder {
    dir: PathBuf,
}

impl Folder {
    /// The folder at `dir` (made when a file is first put there).
    pub fn new(dir: impl Into<PathBuf>) -> Folder {
        Folder { dir: dir.into() }
    }

    /// Where it is.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file's path; `None` for an id [`valid_id`] refuses.
    pub fn path(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.dir.join(id))
    }

    /// Where a fetch of the file is written until it is whole and checked.
    pub fn part(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.dir.join(format!("{id}.part")))
    }

    /// Where the version a fetch of the file is of is kept (beside [`Folder::part`]).
    pub fn version_part(&self, id: &str) -> Option<PathBuf> {
        valid_id(id).then(|| self.dir.join(format!("{id}.v.part")))
    }

    fn meta(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// A put's new description, until its bytes are in place ([`Folder::put`]).
    fn new_meta(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json.new"))
    }

    /// A put of `id` cut short (the program stopped in the middle, its new description
    /// left [`MEND_AFTER`] ago) finished or undone. Its bytes in place (their length and
    /// SHA-256 the new description's): the description put beside them. Not (it stopped
    /// before they came): the description goes, and the old bytes too, whose description
    /// it had removed. Without this, bytes left with no description were answered "being
    /// put in place" on every fetch, for good (code review 2026-12). Blocking (it may
    /// read the file through, once).
    fn mend(&self, id: &str) {
        let Some(path) = self.path(id) else {
            return;
        };
        let new = self.new_meta(id);
        let stale = std::fs::metadata(&new)
            .ok()
            .and_then(|m| m.modified().ok()?.elapsed().ok())
            .is_some_and(|age| age >= MEND_AFTER);
        if !stale {
            return;
        }
        // Stopped before the old description went: the old file stands.
        if std::fs::symlink_metadata(self.meta(id)).is_ok() {
            let _ = std::fs::remove_file(&new);
            return;
        }
        let info: Option<FileInfo> = std::fs::read(&new)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let in_place = match (&info, std::fs::metadata(&path)) {
            (Some(i), Ok(m)) if i.id == id && m.len() == i.size => match sha256_file(&path) {
                Ok(h) => h == i.sha256,
                // (Not read now: looked at again next time.)
                Err(_) => return,
            },
            (_, Err(e)) if e.kind() != io::ErrorKind::NotFound => return,
            _ => false,
        };
        let done = if in_place {
            std::fs::rename(&new, self.meta(id))
        } else {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => std::fs::remove_file(&new),
            }
        };
        match done.and_then(|()| sync_dir(&self.dir)) {
            Ok(()) => idn_common::log::log(&format!(
                "files: {id}: a put cut short {}",
                if in_place { "finished" } else { "undone" }
            )),
            Err(e) => idn_common::log::log(&format!("files: {id}: mending a put cut short: {e}")),
        }
    }

    /// A file kept here, whole (its bytes there and of its size).
    pub fn get(&self, id: &str) -> Option<FileInfo> {
        self.mend(id);
        self.described(id)
    }

    /// [`Folder::get`] without the mend: its description, if of its bytes.
    fn described(&self, id: &str) -> Option<FileInfo> {
        let path = self.path(id)?;
        let info: FileInfo = serde_json::from_slice(&std::fs::read(self.meta(id)).ok()?).ok()?;
        let len = std::fs::metadata(&path).ok()?.len();
        (info.id == id && len == info.size).then_some(info)
    }

    /// A file kept here, opened, with the description of exactly those bytes: its
    /// description read before and after the open and the same both times. ([`put`]
    /// removes the old description before the bytes are replaced, so a description
    /// there both times means the bytes opened are its.)
    ///
    /// `Ok(None)` only when the file isn't kept here: no description and no bytes, or a
    /// description that isn't of these bytes. A failure to look (too many open files, a
    /// disk error) or a replacement being put in place (bytes without their description,
    /// a description changing) is an error: it passes, and a fetcher answered "no such
    /// file" would drop the file for good.
    ///
    /// [`put`]: Folder::put
    pub fn open(&self, id: &str) -> io::Result<Option<(std::fs::File, FileInfo)>> {
        let Some(path) = self.path(id) else {
            return Ok(None);
        };
        self.mend(id);
        let read_meta = || match std::fs::read(self.meta(id)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        // No description: gone, unless its bytes are there (a put or a remove under way).
        let undescribed = || -> io::Result<Option<(std::fs::File, FileInfo)>> {
            match std::fs::metadata(&path) {
                Ok(_) => Err(io::Error::other(
                    "the file is being put in place or removed",
                )),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        };
        for _ in 0..3 {
            let Some(before) = read_meta()? else {
                return undescribed();
            };
            let f = std::fs::File::open(&path);
            let Some(after) = read_meta()? else {
                return undescribed();
            };
            if before != after {
                continue;
            }
            let f = match f {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let Ok(info) = serde_json::from_slice::<FileInfo>(&before) else {
                return Ok(None);
            };
            let len = f.metadata()?.len();
            return Ok((info.id == id && len == info.size).then_some((f, info)));
        }
        Err(io::Error::other("the file is being replaced"))
    }

    /// The files kept here, oldest first.
    pub fn list(&self) -> Vec<FileInfo> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        // Id → whether a new description is there. (A file whose put was cut short has
        // only its new description: mended first. Only those: no look for one beside
        // every file; bug run 2026-12.)
        let mut ids: std::collections::BTreeMap<String, bool> = Default::default();
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(n) = name.to_str() else {
                continue;
            };
            let (id, new) = match n.strip_suffix(".json.new") {
                Some(id) => (id, true),
                None => match n.strip_suffix(".json") {
                    Some(id) => (id, false),
                    None => continue,
                },
            };
            if valid_id(id) {
                *ids.entry(id.to_owned()).or_default() |= new;
            }
        }
        for (id, new) in ids {
            if new {
                self.mend(&id);
            }
            if let Some(i) = self.described(&id) {
                out.push(i);
            }
        }
        out.sort_by(|a, b| a.time_ms.cmp(&b.time_ms).then(a.id.cmp(&b.id)));
        out
    }

    /// Keeps the file at `from` (on the same volume, synced) as `info.id`: the new
    /// description is written first beside it (`<id>.json.new`, on disk), then one already
    /// there loses its description (so its description is never paired with the new
    /// bytes, nor the new description with its bytes), the bytes are moved into place,
    /// the new description renamed to its own name, and the folder synced. A stop half-way
    /// is finished or undone when the file is next looked at ([`Folder::mend`]).
    pub fn put(&self, from: &Path, info: &FileInfo) -> io::Result<PathBuf> {
        let path = self
            .path(&info.id)
            .ok_or_else(|| idn_common::err::invalid_input("not a file id"))?;
        let json = serde_json::to_vec_pretty(info).map_err(io::Error::other)?;
        std::fs::create_dir_all(&self.dir)?;
        let new = self.new_meta(&info.id);
        idn_common::fsutil::write_atomic(&new, &json)?;
        match std::fs::remove_file(self.meta(&info.id)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                let _ = std::fs::remove_file(&new);
                return Err(e);
            }
        }
        std::fs::rename(from, &path)?;
        std::fs::rename(&new, self.meta(&info.id))?;
        sync_dir(&self.dir)?;
        Ok(path)
    }

    /// Removes the file, its description and any fetch of it under way; whether it was
    /// kept here. The bytes go first: a stop half-way leaves a description of no bytes
    /// (not kept), never bytes with no description (being put in place, for good).
    pub fn remove(&self, id: &str) -> io::Result<bool> {
        let Some(path) = self.path(id) else {
            return Ok(false);
        };
        let was = self.get(id).is_some();
        for p in [
            path,
            self.meta(id),
            self.new_meta(id),
            self.dir.join(format!("{id}.part")),
            self.dir.join(format!("{id}.v.part")),
        ] {
            match std::fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(was)
    }

    /// Bytes in the folder, all of it.
    pub fn bytes(&self) -> u64 {
        dir_bytes(&self.dir)
    }
}

// ---- room: what transfers under way have reserved

type RoomFn = Arc<dyn Fn() -> u64 + std::marker::Send + Sync>;

/// A store's room shared by the transfers under way: each reserves the bytes it will
/// write before writing them ([`Budget::hold`]), so two at once can't both take the same
/// room. `room` says what is free on disk (the cap less what is there and promised);
/// reservations are counted on top, and a [`Hold`] gives its bytes back as they land.
///
/// `room` may be slow (the Site Manager's walks its folder): it is asked before the lock
/// is taken, and the bytes that landed meanwhile (moved from reserved to the disk, so not
/// in that answer) are taken off it under the lock.
#[derive(Clone)]
pub struct Budget {
    counts: Arc<Mutex<Counts>>,
    room: RoomFn,
}

/// What a [`Budget`]'s transfers hold, and how many bytes they have landed in all.
#[derive(Debug, Default)]
struct Counts {
    reserved: u64,
    landed: u64,
}

impl Counts {
    /// What is free of `room`, asked when `landed` was `landed_then`.
    fn free(&self, room: u64, landed_then: u64) -> u64 {
        room.saturating_sub(self.landed.wrapping_sub(landed_then))
            .saturating_sub(self.reserved)
    }
}

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Budget")
            .field("reserved", &self.counts.lock_ok().reserved)
            .finish_non_exhaustive()
    }
}

impl Budget {
    /// A budget over `room` (bytes free on disk, reservations not counted).
    pub fn new(room: impl Fn() -> u64 + std::marker::Send + Sync + 'static) -> Budget {
        Budget {
            counts: Arc::new(Mutex::new(Counts::default())),
            room: Arc::new(room),
        }
    }

    /// The same reservations over another view of the disk (one transfer's: its own
    /// promise counted as free).
    pub fn with_room(&self, room: impl Fn() -> u64 + std::marker::Send + Sync + 'static) -> Budget {
        Budget {
            counts: self.counts.clone(),
            room: Arc::new(room),
        }
    }

    /// Bytes reserved now.
    pub fn reserved(&self) -> u64 {
        self.counts.lock_ok().reserved
    }

    /// `room` asked outside the lock: (its answer, the bytes landed when it was asked).
    fn look(&self) -> (u64, u64) {
        let landed = self.counts.lock_ok().landed;
        ((self.room)(), landed)
    }

    /// Bytes a new transfer may still take.
    pub fn free(&self) -> u64 {
        let (room, then) = self.look();
        self.counts.lock_ok().free(room, then)
    }

    /// Reserves `n` bytes, if they fit.
    pub fn hold(&self, n: u64) -> Option<Hold> {
        let (room, then) = self.look();
        let mut c = self.counts.lock_ok();
        if n > c.free(room, then) {
            return None;
        }
        c.reserved += n;
        drop(c);
        Some(Hold {
            budget: self.clone(),
            left: n,
        })
    }
}

/// Bytes reserved for one transfer, given back as they land on disk ([`Hold::landed`])
/// and the rest when dropped.
#[derive(Debug)]
pub struct Hold {
    budget: Budget,
    left: u64,
}

impl Hold {
    /// Makes sure `k` more bytes are reserved (reserving more, if they fit; in steps, so
    /// a long upload of unknown length looks at the disk seldom). Whether they are.
    pub fn grow(&mut self, k: u64) -> bool {
        if k <= self.left {
            return true;
        }
        let need = k - self.left;
        let (room, then) = self.budget.look();
        let mut c = self.budget.counts.lock_ok();
        let free = c.free(room, then);
        if need > free {
            return false;
        }
        let take = need.max(GROW_STEP.min(free));
        c.reserved += take;
        self.left += take;
        true
    }

    /// `k` bytes reserved are on disk now (counted there instead).
    pub fn landed(&mut self, k: u64) {
        let k = k.min(self.left);
        let mut c = self.budget.counts.lock_ok();
        c.reserved -= k;
        c.landed = c.landed.wrapping_add(k);
        self.left -= k;
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut c = self.budget.counts.lock_ok();
        c.reserved = c.reserved.saturating_sub(self.left);
    }
}

/// Why an upload wasn't kept.
#[derive(Debug)]
pub enum Refused {
    /// Larger than the largest file (the limit, bytes): 413.
    TooLarge(u64),
    /// The store's total would go over its cap: 507. Nothing is deleted for room.
    NoRoom,
    /// The body broke off, or the disk failed.
    Io(io::Error),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::TooLarge(max) => write!(f, "a file is at most {max} bytes here"),
            Refused::NoRoom => write!(f, "the file store is full (nothing is deleted for room)"),
            Refused::Io(e) => write!(f, "{e}"),
        }
    }
}

/// A file removed when dropped (an upload not kept).
struct Scrap(Option<PathBuf>);

impl Drop for Scrap {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// An upload (an HTTP body) streamed to disk with its SHA-256 and kept in `folder` as
/// `id` named `name`: at most `max` bytes, and at most what `budget` has free (all of
/// `length`, when the body's length is said, reserved from the start). One already kept
/// under `id` is replaced once the new one is whole.
#[allow(clippy::too_many_arguments)]
pub async fn receive<S, B, E>(
    mut body: S,
    folder: &Folder,
    id: &str,
    name: &str,
    max: u64,
    budget: &Budget,
    length: Option<u64>,
    from: Option<String>,
) -> Result<FileInfo, Refused>
where
    S: futures::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    use futures::StreamExt;
    if !valid_id(id) {
        return Err(Refused::Io(idn_common::err::invalid_input(
            "a file id: 1 to 64 letters, digits, '-' or '_'",
        )));
    }
    if length.is_some_and(|n| n > max) {
        return Err(Refused::TooLarge(max));
    }
    let mut hold = budget.hold(length.unwrap_or(0)).ok_or(Refused::NoRoom)?;
    std::fs::create_dir_all(folder.dir()).map_err(Refused::Io)?;
    // Its own name, so two uploads under one id don't write one file.
    let tmp = folder.dir().join(format!("{id}.{}.up.part", new_id()));
    let mut scrap = Scrap(Some(tmp.clone()));
    let mut f = tokio::fs::File::create(&tmp).await.map_err(Refused::Io)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut n = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| Refused::Io(io::Error::other(format!("the upload: {e}"))))?;
        let b = chunk.as_ref();
        n += b.len() as u64;
        if n > max {
            return Err(Refused::TooLarge(max));
        }
        if !hold.grow(b.len() as u64) {
            return Err(Refused::NoRoom);
        }
        hash.update(b);
        f.write_all(b).await.map_err(Refused::Io)?;
        // A tokio file's write finishes in the background: waited for, so the disk
        // already shows the bytes when the reservation is handed over to it.
        f.flush().await.map_err(Refused::Io)?;
        hold.landed(b.len() as u64);
    }
    f.flush().await.map_err(Refused::Io)?;
    f.sync_all().await.map_err(Refused::Io)?;
    drop(f);
    let info = FileInfo {
        id: id.to_owned(),
        name: clean_name(name),
        size: n,
        sha256: idn_common::hex::hex(hash.finish().as_ref()),
        from,
        time_ms: wire::now_ms(),
    };
    let (folder2, info2, tmp2) = (folder.clone(), info.clone(), tmp.clone());
    tokio::task::spawn_blocking(move || folder2.put(&tmp2, &info2))
        .await
        .map_err(|e| Refused::Io(io::Error::other(e)))?
        .map_err(Refused::Io)?;
    scrap.0 = None;
    Ok(info)
}

/// The SHA-256 of the file at `path`, 64 hex digits (blocking).
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    hash_prefix(path, u64::MAX, &mut ctx)?;
    Ok(idn_common::hex::hex(ctx.finish().as_ref()))
}

/// Adds the first `n` bytes of `path` (all of it, if shorter) to `ctx`.
fn hash_prefix(path: &Path, n: u64, ctx: &mut ring::digest::Context) -> io::Result<u64> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?.take(n);
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0;
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            return Ok(done);
        }
        ctx.update(&buf[..k]);
        done += k as u64;
    }
}

/// A `Range: bytes=A-B`, `bytes=A-` or `bytes=-N` of a file of `size` bytes: (first,
/// last), inclusive. `None`: a valid range that can't be given (416); `Some(None)`: no
/// single range asked, or one that isn't valid (ignored, as RFC 9110 §14.2 says: the whole
/// file is sent).
pub fn parse_range(v: &str, size: u64) -> Option<Option<(u64, u64)>> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let Some(spec) = v.trim().strip_prefix("bytes=") else {
        return Some(None);
    };
    if spec.contains(',') {
        return Some(None);
    }
    let Some((a, b)) = spec.split_once('-') else {
        return Some(None);
    };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        // The last N bytes (more digits than a u64: all of it).
        if !digits(b) {
            return Some(None);
        }
        let n = b.parse::<u64>().unwrap_or(u64::MAX);
        if n == 0 || size == 0 {
            return None;
        }
        return Some(Some((size.saturating_sub(n), size - 1)));
    }
    if !digits(a) || !(b.is_empty() || digits(b)) {
        return Some(None);
    }
    let first = a.parse::<u64>().unwrap_or(u64::MAX);
    let last = (!b.is_empty()).then(|| b.parse::<u64>().unwrap_or(u64::MAX));
    if last.is_some_and(|l| l < first) {
        return Some(None);
    }
    if first >= size {
        return None;
    }
    Some(Some((first, last.unwrap_or(u64::MAX).min(size - 1))))
}

/// A file as an HTTP answer (`GET /files/{id}`, `GET /api/files/{id}`): `file` opened
/// with its description ([`Folder::open`]), the whole of it, or the one range asked (206;
/// 416 when it can't be given). `ETag` the SHA-256.
pub async fn http_file(
    file: std::fs::File,
    info: &FileInfo,
    headers: &axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    let size = info.size;
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|v| parse_range(v, size));
    let (status, first, len) = match range {
        Some(None) => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response();
        }
        Some(Some(Some((a, b)))) => (StatusCode::PARTIAL_CONTENT, a, b - a + 1),
        _ => (StatusCode::OK, 0, size),
    };
    let mut f = tokio::fs::File::from_std(file);
    if first > 0
        && let Err(e) = f.seek(io::SeekFrom::Start(first)).await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::with_capacity(
        f.take(len),
        CHUNK,
    ));
    let safe: String = info
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " ._-()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut r = axum::response::Response::new(body);
    *r.status_mut() = status;
    let h = r.headers_mut();
    let mut set = |k: header::HeaderName, v: String| {
        if let Ok(v) = header::HeaderValue::from_str(&v) {
            h.insert(k, v);
        }
    };
    set(header::CONTENT_TYPE, "application/octet-stream".into());
    set(header::CONTENT_LENGTH, len.to_string());
    set(header::ACCEPT_RANGES, "bytes".into());
    set(header::ETAG, format!("\"{}\"", info.sha256));
    set(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{safe}\""),
    );
    if status == StatusCode::PARTIAL_CONTENT {
        set(
            header::CONTENT_RANGE,
            format!("bytes {first}-{}/{size}", first + len - 1),
        );
    }
    r
}

// ---- the fetch exchange (idn-extensions.md §E.12.5 on an OP_FETCH stream)

/// A cap in bytes per second shared by every transfer one way on one link: each takes
/// its turn for a piece of at most an eighth of a second's bytes, so at any rate a write
/// starts well inside the stall limit.
#[derive(Debug)]
pub struct Pacer {
    rate: u64,
    next: Mutex<tokio::time::Instant>,
}

impl Pacer {
    /// A pacer at `rate` bytes per second (none for 0: no cap).
    pub fn new(rate: u64) -> Option<Arc<Pacer>> {
        (rate > 0).then(|| {
            Arc::new(Pacer {
                rate,
                next: Mutex::new(tokio::time::Instant::now()),
            })
        })
    }

    /// The cap, bytes per second.
    pub fn rate(&self) -> u64 {
        self.rate
    }

    /// The most bytes sent or read at once under it.
    pub fn piece(&self) -> usize {
        (self.rate / 8).clamp(1, CHUNK as u64) as usize
    }

    /// Waits for the turn of `n` bytes (taken from the shared rate).
    pub async fn take(&self, n: usize) {
        let at = {
            let mut next = self.next.lock_ok();
            let start = (*next).max(tokio::time::Instant::now());
            *next = start + Duration::from_secs_f64(n as f64 / self.rate as f64);
            start
        };
        tokio::time::sleep_until(at).await;
    }
}

fn piece(pace: Option<&Pacer>) -> usize {
    pace.map_or(CHUNK, Pacer::piece)
}

/// What bounds a fetch: the largest file taken, and the cap in bytes per second for its
/// direction on its link (none: as fast as the link goes).
#[derive(Debug, Clone, Copy)]
pub struct Limits<'a> {
    /// The largest file taken, bytes.
    pub max_size: u64,
    /// The link's cap this way, shared with its other transfers; none: no cap.
    pub pace: Option<&'a Pacer>,
}

/// A file fetched whole and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// Its name as the holder gave it ([`clean_name`]).
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// SHA-256, 64 hex digits, checked.
    pub sha256: String,
}

/// The fetch's stream, left open for the word that the file was taken whole. Say it
/// ([`Ack::taken`]) only once the file is kept for good: the holder may delete its copy on
/// it. Dropped unsaid, the holder keeps its copy.
pub struct Ack {
    send: Send,
    _recv: Recv,
}

impl Ack {
    /// Tells the holder the file was taken whole.
    pub async fn taken(mut self) {
        let _ = self.send.write_all(&[1]).await;
        let _ = self.send.shutdown().await;
    }
}

fn fetch_xml(id: &str, offset: u64, version: Option<&str>) -> Vec<u8> {
    let mut e = idn_open_protocol::xml::Element::new("idn_fetch")
        .with_attr("id", id)
        .with_attr("offset", &offset.to_string());
    if let Some(v) = version {
        e = e.with_attr("version", v);
    }
    e.to_xml().into_bytes()
}

/// A fetch asked: (id, offset, version).
fn parse_fetch(payload: &[u8]) -> Option<(String, u64, Option<String>)> {
    let e = idn_open_protocol::xml::parse_fragment(std::str::from_utf8(payload).ok()?)?
        .into_iter()
        .next()?;
    if e.name != "idn_fetch" {
        return None;
    }
    let offset = match e.attr("offset") {
        Some(o) => o.parse().ok()?,
        None => 0,
    };
    Some((
        e.attr("id")?.to_owned(),
        offset,
        e.attr("version")
            .filter(|v| !v.is_empty())
            .map(str::to_owned),
    ))
}

fn parse_file(body: &[u8]) -> Option<Fetched> {
    let e = idn_open_protocol::xml::parse_fragment(std::str::from_utf8(body).ok()?)?
        .into_iter()
        .next()?;
    if e.name != "idn_file" {
        return None;
    }
    let sha256 = e.attr("version")?.to_ascii_lowercase();
    if !valid_sha256(&sha256) {
        return None;
    }
    Some(Fetched {
        name: clean_name(e.attr("name").unwrap_or("")),
        size: e.attr("size")?.parse().ok()?,
        sha256,
    })
}

/// Answers an `OP_FETCH` item `it` read from a stream the peer opened: the file
/// `lookup` finds for its id (opened, with its description: [`Folder::open`]), from the
/// offset asked, paced by `pace` (the link's cap this way). Whether the peer took it whole
/// (read to the end, kept it and said so).
///
/// `lookup` says `Ok(None)` only when there is no such file for this peer (answered
/// `ST_UNKNOWN`, which the fetcher takes as final); its error (the disk, too many open
/// files) is answered `ST_ERROR`, which the fetcher tries again.
pub async fn serve(
    mut send: Send,
    mut recv: Recv,
    it: &Item,
    lookup: impl FnOnce(&str) -> io::Result<Option<(std::fs::File, FileInfo)>>,
    pace: Option<&Pacer>,
) -> io::Result<bool> {
    send.set_priority(PRIORITY);
    let Some((id, offset, version)) = parse_fetch(&it.payload) else {
        wire::write_answer(&mut send, wire::ST_ERROR, b"bad fetch").await?;
        return Ok(false);
    };
    // The lookup blocks (Folder::open may mend a file cut short, reading it through once):
    // on a multi-threaded runtime the worker says so (`block_in_place`), so the link's other
    // tasks move to another thread meanwhile (bug run 2026-12). On a single-threaded one
    // (the tests) it is simply called.
    let found = if !valid_id(&id) {
        Ok(None)
    } else {
        use tokio::runtime::{Handle, RuntimeFlavor};
        match Handle::try_current() {
            Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| lookup(&id))
            }
            _ => lookup(&id),
        }
    };
    let (f, info) = match found {
        Ok(Some(x)) => x,
        Ok(None) => {
            wire::write_answer(&mut send, wire::ST_UNKNOWN, b"").await?;
            return Ok(false);
        }
        Err(e) => {
            let why = format!("the file can't be read now: {e}");
            wire::write_answer(&mut send, wire::ST_ERROR, why.as_bytes()).await?;
            return Ok(false);
        }
    };
    let mut f = tokio::fs::File::from_std(f);
    if f.metadata().await?.len() != info.size {
        // The file under the offer isn't the one offered any more: its version unknown.
        wire::write_answer(&mut send, wire::ST_ERROR, CHANGED.as_bytes()).await?;
        return Ok(false);
    }
    // Resuming a version that no longer exists, or more held than the file has: start
    // over (§E.12.5's status 4, the new version, the bytes from 0; as the channel does).
    let (status, offset) = if version
        .as_deref()
        .is_some_and(|v| !v.eq_ignore_ascii_case(&info.sha256))
        || offset > info.size
    {
        (FETCH_CHANGED, 0)
    } else {
        (wire::ST_OK, offset)
    };
    let xml = idn_open_protocol::xml::Element::new("idn_file")
        .with_attr("size", &info.size.to_string())
        .with_attr("version", &info.sha256)
        .with_attr("name", &info.name)
        .to_xml();
    let mut head = Vec::with_capacity(5 + xml.len());
    head.push(status);
    head.extend_from_slice(&(xml.len() as u32).to_le_bytes());
    head.extend_from_slice(xml.as_bytes());
    send.write_all(&head).await?;
    f.seek(io::SeekFrom::Start(offset)).await?;
    let mut left = info.size - offset;
    let step = piece(pace);
    let mut buf = vec![0u8; step];
    while left > 0 {
        let want = (left.min(step as u64)) as usize;
        f.read_exact(&mut buf[..want]).await?;
        if let Some(p) = pace {
            p.take(want).await;
        }
        send.write_all(&buf[..want]).await?;
        left -= want as u64;
    }
    send.flush().await?;
    send.shutdown().await?;
    // Whole once the fetcher, having read to the end and kept it, says so.
    let mut b = [0u8; 1];
    Ok(matches!(
        tokio::time::timeout(END_WAIT, recv.read(&mut b)).await,
        Ok(Ok(1))
    ))
}

/// What one attempt came to.
enum Attempt {
    Done(Fetched, Ack),
    /// The file changed (or what was held can't be resumed): start again at 0.
    Again,
}

fn version_path(part: &Path) -> PathBuf {
    let s = part.to_string_lossy();
    PathBuf::from(format!("{}.v.part", s.strip_suffix(".part").unwrap_or(&s)))
}

fn discard(part: &Path) {
    let _ = std::fs::remove_file(part);
    let _ = std::fs::remove_file(version_path(part));
}

/// What `part` holds and the version it is of; nothing without its version (then what
/// was there is discarded). Blocking.
fn held(part: &Path) -> (Option<String>, u64) {
    let version = std::fs::read_to_string(version_path(part))
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| valid_sha256(v));
    let have = match &version {
        Some(_) => std::fs::metadata(part).map_or(0, |m| m.len()),
        None => {
            discard(part);
            0
        }
    };
    (version, have)
}

/// The holder's last word on a fetch (no such file, refused) or a file too large to take
/// here, carried in the fetch's error: only these may drop an offer for good. A failure
/// here (the disk, a folder's permissions) can have the same kind and is worth another
/// try (it was taken for the holder's refusal; bug run 2026-12).
#[derive(Debug)]
pub struct FinalAnswer(String);

impl std::fmt::Display for FinalAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FinalAnswer {}

/// A fetch's error of `kind` carrying a [`FinalAnswer`].
pub fn final_answer(kind: io::ErrorKind, text: impl Into<String>) -> io::Error {
    io::Error::new(kind, FinalAnswer(text.into()))
}

/// Whether a fetch's error is a [`FinalAnswer`], not a failure worth another try.
pub fn is_final_answer(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|r| r.is::<FinalAnswer>())
}

/// Fetches file `id` from the other side of `link` into `part`, resuming from what `part`
/// holds of the version it was of. `expect`: the SHA-256 offered, asked for from the
/// start. The bytes still to come are reserved in `budget` first (else `StorageFull`,
/// nothing deleted for it). Once whole and its SHA-256 checked, `part` holds the file,
/// synced, still marked as a fetch of its version: keep it ([`keep`]), then say so with
/// the [`Ack`]: until then the holder keeps its copy, so a failure or a stop in between
/// loses nothing (the next fetch resumes at the end and checks it again).
pub async fn fetch(
    link: &Link,
    id: &str,
    part: &Path,
    expect: Option<&str>,
    limits: Limits<'_>,
    budget: &Budget,
) -> io::Result<(Fetched, Ack)> {
    let mut expect = expect.map(str::to_owned);
    for _ in 0..RESTARTS {
        // (Opening a stream on a stalled link waits too: bounded as the answer is.)
        let (send, recv) = tokio::time::timeout(ANSWER_WAIT, link.open())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no stream for the fetch"))??;
        match fetch_once(send, recv, id, part, expect.as_deref(), limits, budget).await? {
            Attempt::Done(f, ack) => return Ok((f, ack)),
            Attempt::Again => expect = None,
        }
    }
    Err(io::Error::other(
        "the file kept changing while it was fetched",
    ))
}

async fn fetch_once(
    mut send: Send,
    mut recv: Recv,
    id: &str,
    part: &Path,
    expect: Option<&str>,
    limits: Limits<'_>,
    budget: &Budget,
) -> io::Result<Attempt> {
    use idn_common::err::invalid_data as bad;
    send.set_priority(PRIORITY);
    // What is held, and of which version (off the runtime: the disk may be slow).
    let p = part.to_path_buf();
    let (mut held_version, mut have) = tokio::task::spawn_blocking(move || held(&p))
        .await
        .map_err(io::Error::other)?;
    let mut asked = held_version.clone().or(expect.map(str::to_owned));
    let it = Item::new(wire::OP_FETCH, KIND, fetch_xml(id, have, asked.as_deref()));
    wire::write_item(&mut send, &it).await?;
    let (status, body) = tokio::time::timeout(ANSWER_WAIT, wire::read_answer(&mut recv))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer to the fetch"))??;
    match status {
        wire::ST_OK => {}
        // Changed since what was held: the new version, its bytes from 0 (§E.12.5).
        FETCH_CHANGED => {
            discard(part);
            (held_version, have, asked) = (None, 0, None);
        }
        wire::ST_ERROR if body == CHANGED.as_bytes() => {
            discard(part);
            return Ok(Attempt::Again);
        }
        wire::ST_UNKNOWN => return Err(final_answer(io::ErrorKind::NotFound, "no such file")),
        wire::ST_REFUSED => {
            return Err(final_answer(
                io::ErrorKind::PermissionDenied,
                format!("refused: {}", String::from_utf8_lossy(&body)),
            ));
        }
        _ => {
            return Err(io::Error::other(
                String::from_utf8_lossy(&body).into_owned(),
            ));
        }
    }
    let file = parse_file(&body).ok_or_else(|| bad("bad file description"))?;
    if asked
        .as_deref()
        .is_some_and(|v| !v.eq_ignore_ascii_case(&file.sha256))
    {
        discard(part);
        return Err(bad("the holder sent another version than asked"));
    }
    if file.size > limits.max_size {
        return Err(final_answer(
            io::ErrorKind::FileTooLarge,
            format!(
                "{} bytes: over the largest file taken here ({})",
                file.size, limits.max_size
            ),
        ));
    }
    if have > file.size {
        discard(part);
        return Ok(Attempt::Again);
    }
    // (Off the runtime: a store's room may be a walk of its folder.)
    let (b, n) = (budget.clone(), file.size - have);
    let hold = tokio::task::spawn_blocking(move || b.hold(n))
        .await
        .map_err(io::Error::other)?;
    let Some(mut hold) = hold else {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "the file store is full (nothing is deleted for room)",
        ));
    };
    if held_version.is_none() {
        let (p, sha) = (part.to_path_buf(), file.sha256.clone());
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            idn_common::fsutil::write_atomic(&version_path(&p), sha.as_bytes())
        })
        .await
        .map_err(io::Error::other)??;
    }
    // Hashed as it comes; what was held from before, read back first.
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    if have > 0 {
        let p = part.to_path_buf();
        let (c, n) = tokio::task::spawn_blocking(move || {
            let mut c = ctx;
            let r = hash_prefix(&p, have, &mut c);
            (c, r)
        })
        .await
        .map_err(io::Error::other)?;
        ctx = c;
        if n? != have {
            discard(part);
            return Ok(Attempt::Again);
        }
    }
    let mut f = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(part)
        .await?;
    let step = piece(limits.pace);
    let mut buf = vec![0u8; step];
    while have < file.size {
        let want = ((file.size - have).min(step as u64)) as usize;
        let n = tokio::time::timeout(STALL, recv.read(&mut buf[..want]))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the transfer stalled"))??;
        if n == 0 {
            f.flush().await?;
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the transfer was cut short",
            ));
        }
        f.write_all(&buf[..n]).await?;
        // (Its write done before the disk is counted instead of the reservation.)
        f.flush().await?;
        hold.landed(n as u64);
        ctx.update(&buf[..n]);
        have += n as u64;
        if let Some(p) = limits.pace {
            p.take(n).await;
        }
    }
    f.flush().await?;
    f.sync_all().await?;
    drop(f);
    drop(hold);
    // Read to the end of the stream (more than the size fails the fetch).
    match tokio::time::timeout(END_WAIT, recv.read(&mut buf[..1])).await {
        Ok(Ok(0)) => {}
        Ok(Ok(_)) => {
            discard(part);
            return Err(bad("more data than announced"));
        }
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no end to the transfer",
            ));
        }
    }
    if idn_common::hex::hex(ctx.finish().as_ref()) != file.sha256 {
        discard(part);
        return Err(bad("SHA-256 mismatch"));
    }
    // (`<id>.v.part` stays until the file is kept: a stop before that resumes at the end.)
    Ok(Attempt::Done(file, Ack { send, _recv: recv }))
}

/// Keeps `part`, fetched whole, in `folder` as `info.id` (moved into place, the folder
/// synced), then lets go of the fetch's version mark. Blocking.
pub fn keep(folder: &Folder, part: &Path, info: &FileInfo) -> io::Result<PathBuf> {
    let path = folder.put(part, info)?;
    let _ = std::fs::remove_file(version_path(part));
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("idn-link-files-{name}-{}", new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sha(b: &[u8]) -> String {
        idn_common::hex::hex(ring::digest::digest(&ring::digest::SHA256, b).as_ref())
    }

    fn pair() -> ((Send, Recv), (Send, Recv)) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        ((Box::new(aw), Box::new(ar)), (Box::new(bw), Box::new(br)))
    }

    const LIMITS: Limits<'static> = Limits {
        max_size: 1 << 30,
        pace: None,
    };

    fn unbounded() -> Budget {
        Budget::new(|| u64::MAX)
    }

    /// One attempt against a holder serving `path` as `info`, acknowledged (as once kept)
    /// when `ack`: the attempt's result (its [`Ack`] said or dropped) and whether the
    /// holder saw the file taken whole.
    async fn once_with(
        path: &Path,
        info: &FileInfo,
        part: &Path,
        expect: Option<&str>,
        ack: bool,
    ) -> (io::Result<Option<Fetched>>, bool) {
        let ((fs, fr), (hs, mut hr)) = pair();
        let (p, i) = (path.to_path_buf(), info.clone());
        let holder = tokio::spawn(async move {
            let it = wire::read_item(&mut hr).await.unwrap();
            assert_eq!(it.op, wire::OP_FETCH);
            let lookup =
                move |id: &str| Ok((id == i.id).then(|| (std::fs::File::open(&p).unwrap(), i)));
            serve(hs, hr, &it, lookup, None).await.unwrap_or(false)
        });
        let r = fetch_once(fs, fr, &info.id, part, expect, LIMITS, &unbounded()).await;
        let r = match r {
            Ok(Attempt::Done(f, a)) => {
                if ack {
                    a.taken().await;
                } else {
                    drop(a);
                }
                Ok(Some(f))
            }
            Ok(Attempt::Again) => Ok(None),
            Err(e) => Err(e),
        };
        (r, holder.await.unwrap())
    }

    async fn once(
        path: &Path,
        info: &FileInfo,
        part: &Path,
        expect: Option<&str>,
    ) -> (io::Result<Option<Fetched>>, bool) {
        once_with(path, info, part, expect, true).await
    }

    fn file(dir: &Path, bytes: &[u8]) -> (PathBuf, FileInfo) {
        let id = new_id();
        let p = dir.join(&id);
        std::fs::write(&p, bytes).unwrap();
        let info = FileInfo {
            id,
            name: "report.pdf".into(),
            size: bytes.len() as u64,
            sha256: sha(bytes),
            from: None,
            time_ms: 0,
        };
        (p, info)
    }

    #[tokio::test]
    async fn a_file_is_fetched_whole_and_the_holder_knows() {
        let d = tmp("whole");
        let bytes: Vec<u8> = (0..700_000u32).map(|i| (i * 7) as u8).collect();
        let (p, info) = file(&d, &bytes);
        let part = d.join("in.part");
        let (r, whole) = once(&p, &info, &part, Some(&info.sha256)).await;
        let Ok(Some(f)) = r else {
            panic!("not fetched")
        };
        assert_eq!(
            (f.size, f.sha256.as_str(), f.name.as_str()),
            (info.size, info.sha256.as_str(), "report.pdf")
        );
        assert_eq!(std::fs::read(&part).unwrap(), bytes);
        assert!(whole, "the holder saw the end acknowledged");
        // The version mark goes only once the file is kept.
        assert!(version_path(&part).exists());
        let folder = Folder::new(d.join("kept"));
        let mut kept = info.clone();
        kept.id = new_id();
        let at = keep(&folder, &part, &kept).unwrap();
        assert_eq!(std::fs::read(at).unwrap(), bytes);
        assert!(!version_path(&part).exists() && !part.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn not_taken_until_kept_and_a_stop_before_keeping_loses_nothing() {
        let d = tmp("unkept");
        let bytes: Vec<u8> = (0..400_000u32).map(|i| (i % 253) as u8).collect();
        let (p, info) = file(&d, &bytes);
        let part = d.join("in.part");
        // Fetched and checked, but never kept (keeping failed, or a stop): the holder
        // doesn't count it taken, and what was fetched stays, marked with its version.
        let (r, whole) = once_with(&p, &info, &part, Some(&info.sha256), false).await;
        assert!(matches!(r, Ok(Some(_))));
        assert!(!whole, "the holder keeps its copy");
        assert!(part.exists() && version_path(&part).exists());
        // The next fetch resumes at the end, checks it all again, and is acknowledged.
        let (r, whole) = once(&p, &info, &part, Some(&info.sha256)).await;
        assert!(matches!(r, Ok(Some(_))) && whole);
        assert_eq!(std::fs::read(&part).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_fetch_resumes_from_what_it_holds() {
        let d = tmp("resume");
        let bytes: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
        let (p, info) = file(&d, &bytes);
        let part = d.join("in.part");
        std::fs::write(&part, &bytes[..250_000]).unwrap();
        std::fs::write(version_path(&part), &info.sha256).unwrap();
        let (r, whole) = once(&p, &info, &part, None).await;
        assert!(matches!(r, Ok(Some(_))));
        assert!(whole);
        assert_eq!(std::fs::read(&part).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_changed_file_starts_again_at_zero() {
        let d = tmp("changed");
        let bytes = vec![5u8; 300_000];
        let (p, info) = file(&d, &bytes);
        let part = d.join("in.part");
        // Held from an older version of the file.
        std::fs::write(&part, vec![9u8; 1000]).unwrap();
        std::fs::write(version_path(&part), sha(b"older")).unwrap();
        // The holder answers "changed" (§E.12.5's 4) with the new version from 0: what was
        // held is let go and the file comes whole in the same fetch.
        let (r, whole) = once(&p, &info, &part, None).await;
        assert!(matches!(r, Ok(Some(_))) && whole);
        assert_eq!(std::fs::read(&part).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_part_longer_than_the_file_starts_again() {
        let d = tmp("longer");
        let bytes = vec![3u8; 100_000];
        let (p, info) = file(&d, &bytes);
        let part = d.join("in.part");
        std::fs::write(&part, vec![3u8; 100_001]).unwrap();
        std::fs::write(version_path(&part), &info.sha256).unwrap();
        // Started again from 0 in the same fetch, not an error for ever.
        let (r, whole) = once(&p, &info, &part, None).await;
        assert!(matches!(r, Ok(Some(_))) && whole);
        assert_eq!(std::fs::read(&part).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_sha_mismatch_is_rejected() {
        let d = tmp("mismatch");
        let (p, mut info) = file(&d, &[1u8; 100_000]);
        info.sha256 = sha(b"something else");
        let part = d.join("in.part");
        let (r, whole) = once(&p, &info, &part, None).await;
        let Err(e) = r else { panic!("refused") };
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert!(!whole && !part.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn an_unknown_file_and_a_bad_id() {
        let d = tmp("unknown");
        let (p, info) = file(&d, b"abc");
        let mut other = info.clone();
        other.id = "../etc".into();
        let part = d.join("x.part");
        let (r, _) = once(&p, &other, &part, None).await;
        let e = r.err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(is_final_answer(&e), "the holder's answer: {e}");
        let _ = std::fs::remove_dir_all(d);
    }

    /// A failure here (the part can't be written) is not the holder's answer, whatever
    /// its kind: the offer is tried again, not dropped (bug run 2026-12).
    #[tokio::test]
    async fn a_failure_here_is_not_the_holders_answer() {
        let d = tmp("here");
        let (p, info) = file(&d, &[2u8; 50_000]);
        let part = d.join("in.part");
        std::fs::create_dir_all(&part).unwrap();
        let (r, whole) = once(&p, &info, &part, None).await;
        let Err(e) = r else { panic!("a folder written as the part") };
        assert!(!is_final_answer(&e), "{e}");
        assert!(!whole);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_fetch_that_does_not_fit_is_refused() {
        let d = tmp("nofit");
        let (p, info) = file(&d, &[1u8; 100_000]);
        let part = d.join("in.part");
        let ((fs, fr), (hs, mut hr)) = pair();
        let (p2, i2) = (p.clone(), info.clone());
        let holder = tokio::spawn(async move {
            let it = wire::read_item(&mut hr).await.unwrap();
            serve(
                hs,
                hr,
                &it,
                move |_| Ok(Some((std::fs::File::open(&p2).unwrap(), i2))),
                None,
            )
            .await
            .unwrap_or(false)
        });
        let small = Budget::new(|| 50_000);
        let r = fetch_once(fs, fr, &info.id, &part, None, LIMITS, &small).await;
        assert_eq!(r.err().unwrap().kind(), io::ErrorKind::StorageFull);
        assert!(!holder.await.unwrap());
        assert_eq!(small.reserved(), 0);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn ids_are_one_path_component() {
        assert!(valid_id("0f1e2d3c4b5a69788796a5b4c3d2e1f0"));
        assert!(valid_id("123e4567-e89b-12d3-a456-426614174000"));
        let long = "a".repeat(65);
        for bad in [
            "",
            "..",
            "a/b",
            "a\\b",
            "a.b",
            "x.part",
            long.as_str(),
            "a b",
            "a\0",
        ] {
            assert!(!valid_id(bad), "{bad:?}");
        }
        let f = Folder::new("/srv/files");
        assert!(f.path("../x").is_none() && f.part("a/b").is_none());
        assert_eq!(f.path("abc").unwrap(), PathBuf::from("/srv/files/abc"));
        assert_eq!(
            f.version_part("abc").unwrap(),
            PathBuf::from("/srv/files/abc.v.part")
        );
        assert_eq!(clean_name("C:\\x\\..\\report.pdf"), "report.pdf");
        assert_eq!(clean_name("../"), "file");
        assert_eq!(
            version_path(Path::new("/a/b.part")),
            PathBuf::from("/a/b.v.part")
        );
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some(Some((0, 99))));
        assert_eq!(parse_range("bytes=900-", 1000), Some(Some((900, 999))));
        assert_eq!(parse_range("bytes=-100", 1000), Some(Some((900, 999))));
        assert_eq!(parse_range("bytes=-5000", 1000), Some(Some((0, 999))));
        assert_eq!(parse_range("bytes=990-2000", 1000), Some(Some((990, 999))));
        assert_eq!(
            parse_range("bytes=0-99999999999999999999999", 1000),
            Some(Some((0, 999)))
        );
        // Valid but not satisfiable: 416.
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=99999999999999999999999-", 1000), None);
        assert_eq!(parse_range("bytes=-0", 1000), None);
        assert_eq!(parse_range("bytes=0-", 0), None);
        // Not valid: ignored, the whole file sent.
        for bad in [
            "bytes=abc-",
            "bytes=9-3",
            "bytes=-",
            "bytes=5",
            "bytes=+5-9",
            "bytes=-x",
            "bytes=1-2x",
            "bytes=0-1,5-6",
            "items=1-2",
        ] {
            assert_eq!(parse_range(bad, 1000), Some(None), "{bad}");
        }
    }

    #[tokio::test]
    async fn an_invalid_range_gets_the_whole_file() {
        use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
        let d = tmp("range");
        let (p, info) = file(&d, &[7u8; 1000]);
        let get = |r: &'static str| {
            let (p, info) = (p.clone(), info.clone());
            async move {
                let mut h = HeaderMap::new();
                h.insert(header::RANGE, HeaderValue::from_static(r));
                http_file(std::fs::File::open(&p).unwrap(), &info, &h)
                    .await
                    .status()
            }
        };
        assert_eq!(get("bytes=9-3").await, StatusCode::OK);
        assert_eq!(get("bytes=abc").await, StatusCode::OK);
        assert_eq!(get("bytes=10-19").await, StatusCode::PARTIAL_CONTENT);
        assert_eq!(get("bytes=1000-").await, StatusCode::RANGE_NOT_SATISFIABLE);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn an_upload_is_hashed_and_bounded() {
        let d = tmp("upload");
        let folder = Folder::new(d.join("files"));
        let chunks: Vec<Result<Vec<u8>, String>> = vec![Ok(vec![1; 1000]), Ok(vec![2; 500])];
        let all = unbounded();
        let info = receive(
            futures::stream::iter(chunks.clone()),
            &folder,
            "up1",
            "a/b.bin",
            10_000,
            &all,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(info.size, 1500);
        assert_eq!(info.name, "b.bin");
        let mut bytes = vec![1u8; 1000];
        bytes.extend(vec![2u8; 500]);
        assert_eq!(info.sha256, sha(&bytes));
        assert_eq!(folder.get("up1").unwrap(), info);
        let (f, opened) = folder.open("up1").unwrap().unwrap();
        assert_eq!((f.metadata().unwrap().len(), &opened), (1500, &info));
        assert_eq!(folder.list().len(), 1);
        assert!(matches!(
            receive(
                futures::stream::iter(chunks.clone()),
                &folder,
                "up2",
                "x",
                1200,
                &all,
                None,
                None
            )
            .await,
            Err(Refused::TooLarge(1200))
        ));
        assert!(matches!(
            receive(
                futures::stream::iter(chunks.clone()),
                &folder,
                "up2",
                "x",
                1200,
                &all,
                Some(1500),
                None
            )
            .await,
            Err(Refused::TooLarge(1200))
        ));
        // 1000 bytes free less what is in the folder (the kept file's 1500 not counted).
        let fdir = folder.dir().to_path_buf();
        let small = Budget::new(move || (2500 + dir_json(&fdir)).saturating_sub(dir_bytes(&fdir)));
        assert!(matches!(
            receive(
                futures::stream::iter(chunks.clone()),
                &folder,
                "up3",
                "x",
                10_000,
                &small,
                None,
                None
            )
            .await,
            Err(Refused::NoRoom)
        ));
        assert!(matches!(
            receive(
                futures::stream::iter(chunks),
                &folder,
                "up3",
                "x",
                10_000,
                &small,
                Some(1500),
                None
            )
            .await,
            Err(Refused::NoRoom)
        ));
        assert_eq!(
            all.reserved() + small.reserved(),
            0,
            "every reservation given back"
        );
        // Nothing left of the refused ones.
        assert_eq!(folder.list().len(), 1);
        assert!(folder.remove("up1").unwrap());
        assert!(folder.get("up1").is_none() && folder.open("up1").unwrap().is_none());
        let _ = std::fs::remove_dir_all(d);
    }

    /// Bytes of the descriptions in `dir` (so a test's room can leave them out).
    fn dir_json(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
            .map(|e| e.metadata().unwrap().len())
            .sum()
    }

    #[test]
    fn two_transfers_at_once_cannot_take_the_same_room() {
        let b = Budget::new(|| 100);
        let mut one = b.hold(60).expect("fits");
        assert_eq!(b.free(), 40);
        assert!(b.hold(60).is_none(), "the room is promised to the first");
        let two = b.hold(40).expect("what is left");
        assert!(b.hold(1).is_none());
        drop(two);
        // As bytes land they are on disk instead (the room callback would count them).
        one.landed(10);
        assert_eq!(b.reserved(), 50);
        assert!(!one.grow(200));
        assert!(one.grow(50));
        drop(one);
        assert_eq!(b.reserved(), 0);
        // A transfer's own view shares the reservations.
        let own = b.with_room(|| 30);
        let _h = b.hold(20).unwrap();
        assert_eq!(own.free(), 10);
    }

    #[test]
    fn a_replaced_file_is_never_paired_with_the_other_description() {
        let d = tmp("replace");
        let folder = Folder::new(d.join("files"));
        let put = |bytes: &[u8]| {
            let t = d.join(format!("{}.up.part", new_id()));
            std::fs::write(&t, bytes).unwrap();
            let info = FileInfo {
                id: "same".into(),
                name: "x".into(),
                size: bytes.len() as u64,
                sha256: sha(bytes),
                from: None,
                time_ms: 0,
            };
            folder.put(&t, &info).unwrap();
            info
        };
        put(&[1u8; 64]);
        let (f, _) = folder.open("same").unwrap().unwrap();
        let b = put(&[2u8; 64]);
        // An open file keeps the bytes it opened; a new open pairs the new ones.
        assert_eq!(f.metadata().unwrap().len(), 64);
        let (f2, i2) = folder.open("same").unwrap().unwrap();
        assert_eq!(i2.sha256, b.sha256);
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut &f2, &mut got).unwrap();
        assert_eq!(sha(&got), b.sha256);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_low_rate_still_moves_within_the_stall_limit() {
        // Pieces are an eighth of a second's bytes at most, at any rate.
        let p = Pacer::new(1000).unwrap();
        assert_eq!(p.piece(), 125);
        assert_eq!(Pacer::new(1).unwrap().piece(), 1);
        assert_eq!(Pacer::new(1 << 40).unwrap().piece(), CHUNK);
        assert!(Pacer::new(0).is_none());
        // Shared: two senders together keep to the one rate (5 pieces of 1/8 s each).
        let p = Pacer::new(8000).unwrap();
        let t = std::time::Instant::now();
        let (a, b) = (p.clone(), p.clone());
        let one = tokio::spawn(async move {
            for _ in 0..3 {
                a.take(1000).await;
            }
        });
        let two = tokio::spawn(async move {
            for _ in 0..3 {
                b.take(1000).await;
            }
        });
        one.await.unwrap();
        two.await.unwrap();
        let el = t.elapsed();
        assert!(el >= Duration::from_millis(600), "{el:?}");
        assert!(el < Duration::from_secs(5), "{el:?}");
    }

    /// A put cut short is finished or undone once its new description is old enough to
    /// be of no put under way (code review 2026-12: bytes left with no description were
    /// "being put in place" for good).
    #[test]
    fn a_put_cut_short_is_finished_or_undone() {
        let d = tmp("cut-short");
        let folder = Folder::new(d.clone());
        let info = |id: &str, bytes: &[u8]| FileInfo {
            id: id.into(),
            name: "x".into(),
            size: bytes.len() as u64,
            sha256: sha(bytes),
            from: None,
            time_ms: 0,
        };
        // A new description written long ago (an hour), as a put stopped would leave it.
        let left = |i: &FileInfo| {
            let p = d.join(format!("{}.json.new", i.id));
            std::fs::write(&p, serde_json::to_vec(i).unwrap()).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
                .unwrap();
        };
        // Stopped after the bytes were moved in: finished.
        let b = info("moved", &[7u8; 100]);
        std::fs::write(d.join("moved"), [7u8; 100]).unwrap();
        left(&b);
        let (_, got) = folder.open("moved").unwrap().expect("finished");
        assert_eq!(got, b);
        assert!(!d.join("moved.json.new").exists());
        // Stopped before: the old bytes (their description already gone) and the new
        // description go; the file isn't kept.
        let b = info("not-moved", &[8u8; 100]);
        std::fs::write(d.join("not-moved"), [1u8; 100]).unwrap();
        left(&b);
        assert!(folder.open("not-moved").unwrap().is_none());
        assert!(!d.join("not-moved").exists() && !d.join("not-moved.json.new").exists());
        // Stopped before the old description went: the old file stands.
        let t = d.join("old.up.part");
        std::fs::write(&t, [3u8; 10]).unwrap();
        let old = info("old", &[3u8; 10]);
        folder.put(&t, &old).unwrap();
        left(&info("old", &[4u8; 10]));
        assert_eq!(folder.get("old"), Some(old));
        let ids: Vec<String> = folder.list().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["moved", "old"]);
        assert!(!d.join("old.json.new").exists());
        // A new description just written is a put under way: left alone.
        std::fs::write(d.join("young"), [5u8; 10]).unwrap();
        let y = d.join("young.json.new");
        std::fs::write(&y, serde_json::to_vec(&info("young", &[5u8; 10])).unwrap()).unwrap();
        assert!(folder.open("young").is_err());
        assert!(y.exists());
        // A listing mends one too.
        std::fs::write(d.join("listed"), [6u8; 10]).unwrap();
        left(&info("listed", &[6u8; 10]));
        let ids: Vec<String> = folder.list().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["listed", "moved", "old"]);
        assert!(!d.join("listed.json.new").exists() && y.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_file_not_there_is_none_and_a_failure_to_look_is_an_error() {
        let d = tmp("open");
        let folder = Folder::new(d.clone());
        assert!(folder.open("none").unwrap().is_none());
        // Bytes without their description: a put or a remove under way, not "no such file".
        std::fs::write(d.join("bare"), b"abc").unwrap();
        assert!(folder.open("bare").is_err());
        // A description that can't be read (a folder in its place) is an error too.
        std::fs::create_dir_all(d.join("dir.json")).unwrap();
        std::fs::write(d.join("dir"), b"abc").unwrap();
        assert!(folder.open("dir").is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_holder_that_cannot_look_answers_an_error_not_unknown() {
        let d = tmp("lookerr");
        let part = d.join("in.part");
        let ((fs, fr), (hs, mut hr)) = pair();
        let holder = tokio::spawn(async move {
            let it = wire::read_item(&mut hr).await.unwrap();
            serve(
                hs,
                hr,
                &it,
                |_| Err(io::Error::other("too many open files")),
                None,
            )
            .await
            .unwrap_or(false)
        });
        let r = fetch_once(fs, fr, "abc", &part, None, LIMITS, &unbounded()).await;
        let Err(e) = r else { panic!("failed") };
        // Tried again (not NotFound, which drops the file for good).
        assert_eq!(e.kind(), io::ErrorKind::Other, "{e}");
        assert!(!holder.await.unwrap());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_slow_lookup_leaves_the_runtime_working() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        // One worker thread: a lookup that held it would hold every other task too.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let ticked = Arc::new(AtomicBool::new(false));
        let saw = Arc::new(AtomicBool::new(false));
        let d = tmp("slowlook");
        let part = d.join("in.part");
        rt.block_on(async {
            let ((fs, fr), (hs, mut hr)) = pair();
            let (started, on_start) = tokio::sync::oneshot::channel();
            let (t, s) = (ticked.clone(), saw.clone());
            let holder = tokio::spawn(async move {
                let it = wire::read_item(&mut hr).await.unwrap();
                let lookup = move |_: &str| {
                    let _ = started.send(());
                    // Waits (up to 5 s) for a task spawned once it began.
                    let until = Instant::now() + Duration::from_secs(5);
                    while !t.load(Ordering::Relaxed) && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    s.store(t.load(Ordering::Relaxed), Ordering::Relaxed);
                    Err(io::Error::other("looked"))
                };
                serve(hs, hr, &it, lookup, None).await.unwrap_or(false)
            });
            let tick = async {
                let _ = on_start.await;
                let t = ticked.clone();
                let _ = tokio::spawn(async move { t.store(true, Ordering::Relaxed) }).await;
            };
            let free = unbounded();
            let (r, ()) = tokio::join!(
                fetch_once(fs, fr, "abc", &part, None, LIMITS, &free),
                tick
            );
            assert!(r.is_err());
            assert!(!holder.await.unwrap());
        });
        assert!(saw.load(Ordering::Relaxed), "the runtime stalled behind the lookup");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn room_asked_before_the_lock_counts_what_landed_since() {
        // Room seen as 1000 when 40 bytes had landed; 60 more landed since (no longer
        // reserved, not in that answer either): 1000 - 60 - 10 reserved.
        let c = Counts {
            reserved: 10,
            landed: 100,
        };
        assert_eq!(c.free(1000, 40), 930);
        assert_eq!(c.free(50, 40), 0);
        let b = Budget::new(|| 1000);
        let mut h = b.hold(600).unwrap();
        h.landed(600);
        assert_eq!(b.counts.lock_ok().landed, 600);
        assert_eq!(b.reserved(), 0);
        drop(h);
        assert_eq!(b.reserved(), 0);
    }
}
