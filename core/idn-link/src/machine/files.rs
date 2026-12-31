//! Large files over the link on the machine's side (idn-link.md §L.9.2): files a program
//! offers the Site Manager wait in `<state>/files/out/` until it has fetched them whole;
//! files the Site Manager offers the machine (`idn.file.offer`) are fetched into
//! `<state>/files/in/`, resumed after drops, checked, and kept until a program deletes
//! them. The local API (§N.46: `POST /files`, `GET /files`, `GET|DELETE /files/{id}`), the
//! local MQTT endpoint (`idn/local/file`, §N.47.5) and (the Node's link handle)
//! give them to the machine's programs.
//!
//! Limits (`[files]` in `node.toml`, the machine's own): the largest file `max_gb` (16),
//! all of `files/` `keep_gb` (50; a new file beyond it refused, nothing deleted for it;
//! transfers under way reserve their bytes first), `max_rate` bytes per second each way
//! on the link (none), shared by its transfers. At most 4 fetches at once each way; more
//! wait their turn.

use crate::config::FilesConfig;
use crate::files::{self as lf, Budget, FileInfo, Folder, Offer, Pacer, Refused};
use crate::machine::client::LinkClient;
use crate::wire::{self, Item};
use idn_common::code::Code;
use idn_common::sync::LockOk as _;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A `max_rate` below this (bytes per second) is said in the log as likely a mistake.
const RATE_FLOOR: u64 = lf::RATE_FLOOR;

/// All of `files/` at most by default, GiB.
const KEEP_GB: u64 = 50;
/// How often offers still to fetch are looked at again (besides when one comes).
const RETRY: Duration = Duration::from_secs(20);
/// A file offered and not known to be taken is kept this long over the Node's restarts: the
/// Site Manager took the offer (it is in the outbox no more) and may still be fetching the
/// file, or waiting for the link to.
const OFFERED_KEPT: Duration = Duration::from_secs(30 * 86_400);
/// An offer the Site Manager had no room for, beside its copy in `files/out/`:
/// `<id>.later.json`.
const LATER_SUFFIX: &str = ".later.json";
/// It is offered again this long after, then after twice as long each time...
const LATER_FIRST: Duration = Duration::from_secs(60);
/// ... up to this.
const LATER_MOST: Duration = Duration::from_secs(3600);
/// An offer waiting in `files/in/` to be fetched: `<id>.offer.json`.
const OFFER_SUFFIX: &str = ".offer.json";

/// An offer to be made again ([`LATER_SUFFIX`]).
#[derive(serde::Serialize, serde::Deserialize)]
struct Later {
    offer: Offer,
    /// The offer's own time: it stays the file's.
    time_ms: i64,
    /// How often there was no room for it.
    tries: u32,
    /// When it is due again.
    next_ms: i64,
}

/// The item offering `offer`: its id is the file's, by which the Site Manager tells repeats
/// apart.
fn offer_item(offer: &Offer) -> io::Result<Item> {
    let payload = serde_json::to_vec(offer).map_err(io::Error::other)?;
    let mut it = Item::new(wire::OP_FILE, lf::KIND, payload);
    if let Some(b) = hex16(&offer.id) {
        it.id = b;
    }
    Ok(it)
}

/// The machine's files over the link. Held by the link client ([`LinkClient::files`]).
pub struct NodeFiles {
    root: PathBuf,
    out: Folder,
    inbox: Folder,
    max: u64,
    /// `files/`'s room, with what transfers under way have reserved (`[files] keep_gb`).
    budget: Budget,
    /// The link's cap each way (`[files] max_rate`), shared by its transfers: up (the Site
    /// Manager's fetches from here), down (fetches from the Site Manager).
    up: Option<Arc<Pacer>>,
    down: Option<Arc<Pacer>>,
    /// Fetches from the Site Manager at once.
    fetches: Arc<tokio::sync::Semaphore>,
    /// Fetches the Site Manager makes here at once.
    serving: Arc<tokio::sync::Semaphore>,
    /// Ids being fetched now.
    fetching: Mutex<HashSet<String>>,
    /// Ids of files being put in `files/out/` whose offers aren't queued yet.
    offering: Mutex<HashSet<String>>,
    /// An offer came (or the link is up): look at the offers now.
    wake: tokio::sync::Notify,
    /// Each file received, once whole and checked.
    events: tokio::sync::broadcast::Sender<FileInfo>,
}

impl std::fmt::Debug for NodeFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeFiles")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

/// A file being offered, until its offer is queued or it failed ([`NodeFiles::offering`]).
struct Offering<'a> {
    files: &'a NodeFiles,
    id: String,
}

impl Drop for Offering<'_> {
    fn drop(&mut self) {
        self.files.offering.lock_ok().remove(&self.id);
    }
}

impl NodeFiles {
    /// The files in `state/files/`, bounded as `cfg` says (`[files]`).
    pub fn new(state: &Path, cfg: Option<&FilesConfig>) -> NodeFiles {
        let root = state.join("files");
        let cfg = cfg.cloned().unwrap_or_default();
        // Bytes per second: a number meant as MB/s stalls every transfer.
        if let Some(r) = cfg.max_rate.filter(|r| *r > 0 && *r < RATE_FLOOR) {
            idn_open_protocol::log::log(&format!(
                "files: [files] max_rate = {r} is bytes per second ({:.3} MB/s): transfers \
                 will crawl (20 MB/s is 20000000)",
                r as f64 / 1e6
            ));
        }
        let keep = cfg.keep_gb.unwrap_or(KEEP_GB).max(1) << 30;
        let rate = cfg.max_rate.unwrap_or(0);
        let r2 = root.clone();
        let files = NodeFiles {
            out: Folder::new(root.join("out")),
            inbox: Folder::new(root.join("in")),
            budget: Budget::new(move || keep.saturating_sub(lf::dir_bytes(&r2))),
            root,
            max: cfg.max_gb.map_or(lf::MAX_DEFAULT, |g| g.max(1) << 30),
            up: Pacer::new(rate),
            down: Pacer::new(rate),
            fetches: Arc::new(tokio::sync::Semaphore::new(lf::FETCHES_DEFAULT)),
            serving: Arc::new(tokio::sync::Semaphore::new(lf::FETCHES_DEFAULT)),
            fetching: Mutex::new(HashSet::new()),
            offering: Mutex::new(HashSet::new()),
            wake: tokio::sync::Notify::new(),
            events: tokio::sync::broadcast::channel(64).0,
        };
        files.sweep();
        files
    }

    /// Uploads cut off before (`*.up.part`) removed.
    fn sweep(&self) {
        for d in [self.out.dir(), self.inbox.dir()] {
            let Ok(rd) = std::fs::read_dir(d) else {
                continue;
            };
            for e in rd.flatten() {
                if e.file_name()
                    .to_str()
                    .is_some_and(|n| n.ends_with(".up.part"))
                {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    /// Removes the copies in `files/out/` nothing can be fetching any more: with no queued
    /// offer, and cut short (the Node stopped before one was whole) or offered
    /// [`OFFERED_KEPT`] ago. A whole one is kept till then, counted in `keep_gb`: its offer
    /// leaves the outbox once the Site Manager has it, and the file is fetched after that.
    /// (Taken for left over, a file still being fetched when the Node restarted was
    /// deleted, and the Site Manager, told there was none, dropped the offer.) `queued`
    /// gives the ids the outbox's file offers name (asked only when `files/out/` holds
    /// anything). Run at the start, before anything is offered.
    pub(crate) fn sweep_out(&self, queued: impl FnOnce() -> io::Result<HashSet<String>>) {
        let ids = out_ids(self.out.dir());
        if ids.is_empty() {
            return;
        }
        let queued = match queued() {
            Ok(q) => q,
            Err(e) => {
                idn_open_protocol::log::log(&format!("files: reading the outbox's offers: {e}"));
                return;
            }
        };
        let mut gone = 0usize;
        let now = wire::now_ms();
        for id in ids.difference(&queued) {
            // (One there was no room for is offered again, however old.)
            let wanted = self.later(id).is_some() || self.may_be_fetched(id, now);
            if !wanted && self.drop_out(id).is_ok() {
                gone += 1;
            }
        }
        if gone > 0 {
            idn_open_protocol::log::log(&format!(
                "files: {gone} file(s) in files/out/ cut short, or offered long ago and never fetched: deleted"
            ));
        }
    }

    /// The ids of the copies in `files/out/` now.
    pub(crate) fn kept_out(&self) -> HashSet<String> {
        out_ids(self.out.dir())
    }

    /// The machine's site changed, or it left it: of `copies` ([`Self::kept_out`] just
    /// before its items were deleted from the outbox), those no offer in the outbox names
    /// (`queued`) go, but for a file being offered this moment.
    pub(crate) fn site_left(
        &self,
        copies: HashSet<String>,
        queued: impl FnOnce() -> io::Result<HashSet<String>>,
    ) {
        if copies.is_empty() {
            return;
        }
        // (Before the outbox is read: an offer is queued before its file leaves these.)
        let offering = self.offering.lock_ok().clone();
        let queued = match queued() {
            Ok(q) => q,
            Err(e) => {
                idn_open_protocol::log::log(&format!("files: reading the outbox's offers: {e}"));
                return;
            }
        };
        let mut gone = 0usize;
        for id in &copies {
            let wanted = offering.contains(id) || queued.contains(id);
            // (One deleted with its own offer just before is no longer there.)
            if !wanted && self.drop_out(id).is_ok_and(|was| was) {
                gone += 1;
            }
        }
        if gone > 0 {
            idn_open_protocol::log::log(&format!(
                "files: {gone} file(s) in files/out/ were offered to a site no longer the active one: deleted"
            ));
        }
    }

    /// Notes that `id` is about to be put in `files/out/`, until what this gives is dropped.
    fn offering(&self, id: &str) -> Offering<'_> {
        self.offering.lock_ok().insert(id.to_owned());
        Offering {
            files: self,
            id: id.to_owned(),
        }
    }

    /// Whether the copy `id` in `files/out/` may still be fetched at `now` (Unix ms), its
    /// offer sent: whole, and offered less than [`OFFERED_KEPT`] ago.
    fn may_be_fetched(&self, id: &str, now: i64) -> bool {
        match self.out.open(id) {
            Ok(Some((_, info))) => {
                now.saturating_sub(info.time_ms) < OFFERED_KEPT.as_millis() as i64
            }
            Ok(None) => false,
            // With no description: cut short. Else the disk can't be read now: kept, and
            // looked at again at the next start.
            Err(_) => !matches!(
                std::fs::symlink_metadata(self.out.dir().join(format!("{id}.json"))),
                Err(e) if e.kind() == io::ErrorKind::NotFound
            ),
        }
    }

    /// The largest file, bytes.
    pub fn max_size(&self) -> u64 {
        self.max
    }

    /// Bytes `files/` may still take (less what transfers under way have reserved).
    pub fn room(&self) -> u64 {
        self.budget.free()
    }

    /// Each file received from the Site Manager, as it arrives.
    pub fn events(&self) -> tokio::sync::broadcast::Receiver<FileInfo> {
        self.events.subscribe()
    }

    /// The files received, oldest first.
    pub fn list(&self) -> Vec<FileInfo> {
        self.inbox.list()
    }

    /// A file received, and where it is.
    pub fn get(&self, id: &str) -> Option<(PathBuf, FileInfo)> {
        let info = self.inbox.get(id)?;
        Some((self.inbox.path(id)?, info))
    }

    /// A file received, opened with the description of exactly those bytes (to serve it);
    /// `Ok(None)` when there is no such file, an error when the disk can't be read now.
    pub fn open(&self, id: &str) -> io::Result<Option<(std::fs::File, FileInfo)>> {
        self.inbox.open(id)
    }

    /// Deletes a file received; whether it was there.
    pub fn delete(&self, id: &str) -> io::Result<bool> {
        if !lf::valid_id(id) {
            return Ok(false);
        }
        let _ = std::fs::remove_file(self.inbox.dir().join(format!("{id}{OFFER_SUFFIX}")));
        self.inbox.remove(id)
    }

    /// Offers the Site Manager a file already in `files/out/` (`info`): a small one goes
    /// inside its item as before, a larger one as the offer `{"id", "name", "size",
    /// "sha256"}`, fetched later. Its id once queued.
    fn queue_offer(&self, node: &LinkClient, info: &FileInfo) -> io::Result<String> {
        let path = self
            .out
            .path(&info.id)
            .ok_or_else(|| idn_common::err::invalid_input("not a file id"))?;
        if info.size <= lf::INLINE_MAX {
            // The copy goes either way: inside the item once queued, of no use if not (it
            // was kept against the budget until the next start).
            let r = std::fs::read(&path).and_then(|bytes| node.send_file(&info.name, bytes));
            let _ = self.out.remove(&info.id);
            return r;
        }
        let offer = Offer {
            id: info.id.clone(),
            name: info.name.clone(),
            size: info.size,
            sha256: info.sha256.clone(),
        };
        match node.queue(offer_item(&offer)?) {
            Ok(_) => Ok(info.id.clone()),
            Err(e) => {
                let _ = self.out.remove(&info.id);
                Err(e)
            }
        }
    }

    /// A program's upload (`POST /files?name=`): streamed into `files/out/`, then offered.
    /// `length`: the body's, when said (reserved from the start).
    pub async fn upload<S, B, E>(
        &self,
        node: &LinkClient,
        body: S,
        name: &str,
        length: Option<u64>,
    ) -> Result<String, Refused>
    where
        S: futures::Stream<Item = Result<B, E>> + Unpin,
        B: AsRef<[u8]>,
        E: std::fmt::Display,
    {
        let id = lf::new_id();
        let _offering = self.offering(&id);
        let info = lf::receive(
            body,
            &self.out,
            &id,
            name,
            self.max,
            &self.budget,
            length,
            None,
        )
        .await?;
        let (node, info2) = (node.clone(), info.clone());
        let r = crate::blocking::run("queueing a file offer", move || {
            node.files().queue_offer(&node, &info2)
        })
        .await
        .map_err(Refused::Io)?;
        r.map_err(Refused::Io)
    }

    /// Offers the file at `path` (copied into `files/out/` first, so it may change or go
    /// afterwards), named `name`. Blocks while it is copied.
    pub fn offer_path(&self, node: &LinkClient, path: &Path, name: &str) -> io::Result<String> {
        let size = std::fs::metadata(path)?.len();
        if size > self.max {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("a file is at most {} bytes here", self.max),
            ));
        }
        let Some(hold) = self.budget.hold(size) else {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "the Node's files/ is full (nothing is deleted for room)",
            ));
        };
        std::fs::create_dir_all(self.out.dir())?;
        let id = lf::new_id();
        let _offering = self.offering(&id);
        let tmp = self.out.dir().join(format!("{id}.up.part"));
        let r = (|| {
            let n = std::fs::copy(path, &tmp)?;
            if n > self.max {
                // (It grew while it was copied.)
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    format!("a file is at most {} bytes here", self.max),
                ));
            }
            // On the disk before it is offered.
            idn_common::fsutil::sync_file(&tmp)?;
            let info = FileInfo {
                id: id.clone(),
                name: lf::clean_name(name),
                size: n,
                sha256: lf::sha256_file(&tmp)?,
                from: None,
                time_ms: wire::now_ms(),
            };
            self.out.put(&tmp, &info)?;
            Ok::<_, io::Error>(info)
        })();
        drop(hold);
        let info = match r {
            Ok(i) => i,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        self.queue_offer(node, &info)
    }

    /// Offers `bytes` named `name`: inside the item when small, else as a file offered.
    pub fn offer_bytes(&self, node: &LinkClient, name: &str, bytes: Vec<u8>) -> io::Result<String> {
        if bytes.len() as u64 <= lf::INLINE_MAX {
            return node.send_file(name, bytes);
        }
        if bytes.len() as u64 > self.max {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("a file is at most {} bytes here", self.max),
            ));
        }
        let Some(hold) = self.budget.hold(bytes.len() as u64) else {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "the Node's files/ is full (nothing is deleted for room)",
            ));
        };
        std::fs::create_dir_all(self.out.dir())?;
        let id = lf::new_id();
        let _offering = self.offering(&id);
        let tmp = self.out.dir().join(format!("{id}.up.part"));
        let info = FileInfo {
            id,
            name: lf::clean_name(name),
            size: bytes.len() as u64,
            sha256: idn_open_protocol::hash::sha256_hex(&bytes),
            from: None,
            time_ms: wire::now_ms(),
        };
        // On the disk before it is offered.
        let r = (|| {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            self.out.put(&tmp, &info)
        })();
        drop(hold);
        if let Err(e) = r {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        self.queue_offer(node, &info)
    }

    /// The Site Manager refused an offer for good (too large), or has the file whole
    /// already: the copy kept for it goes.
    pub(crate) fn offer_settled(&self, it: &Item) {
        if let Some(id) = offer_id(it) {
            let _ = self.drop_out(&id);
        }
    }

    /// The Site Manager took an offer: it is not to be made again.
    pub(crate) fn offer_kept(&self, it: &Item) {
        if let Some(id) = offer_id(it) {
            let _ = std::fs::remove_file(self.later_path(&id));
        }
    }

    /// The Site Manager has no room for the file offered by `it` now: the offer is kept with
    /// the copy, to be made again ([`offer_again`](Self::offer_again)). False when it isn't
    /// (no file's offer, or the disk doesn't take it): the item is to stay where it is. (Its
    /// copy was deleted: a site whose store was full for an hour lost what its machines sent
    /// in it.)
    pub(crate) fn offer_later(&self, it: &Item) -> bool {
        let Some(id) = offer_id(it) else {
            return false;
        };
        let Ok(offer) = serde_json::from_slice::<Offer>(&it.payload) else {
            return false;
        };
        let tries = self.later(&id).map_or(0, |l| l.tries);
        let wait = idn_common::backoff::after(LATER_FIRST, LATER_MOST, tries.saturating_add(1));
        let l = Later {
            time_ms: it.time_ms,
            tries: tries.saturating_add(1),
            next_ms: wire::now_ms() + wait.as_millis() as i64,
            offer,
        };
        let kept = self.keep_later(&l);
        static SAID: Mutex<idn_open_protocol::log::Throttle> =
            Mutex::new(idn_open_protocol::log::Throttle::new(LATER_FIRST));
        SAID.lock_ok().log(
            &match &kept {
                Ok(()) => format!(
                    "files: the Site Manager has no room for {} ({} bytes) now: kept, and offered again in {} min",
                    l.offer.name,
                    l.offer.size,
                    wait.as_secs() / 60
                ),
                Err(e) => format!("files: {} to offer again later: {e}", l.offer.name),
            },
            "files not taken yet",
        );
        kept.is_ok()
    }

    /// The offers there was no room for that are due again, queued.
    fn offer_again(&self, node: &LinkClient) {
        let Ok(rd) = std::fs::read_dir(self.out.dir()) else {
            return;
        };
        let now = wire::now_ms();
        for e in rd.flatten() {
            let name = e.file_name();
            let id = name.to_str().and_then(|n| n.strip_suffix(LATER_SUFFIX));
            let Some(mut l) = id.and_then(|id| self.later(id)) else {
                continue;
            };
            // (Never longer than the longest wait: the clock may have been set back.)
            let most = LATER_MOST.as_millis() as i64;
            if (1..=most).contains(&(l.next_ms - now)) {
                continue;
            }
            if matches!(self.out.open(&l.offer.id), Ok(None)) {
                let _ = std::fs::remove_file(self.later_path(&l.offer.id));
                continue;
            }
            // (Its answer says when next; none, after the longest wait.)
            l.next_ms = now + most;
            let queued = self.keep_later(&l).and_then(|()| {
                let mut it = offer_item(&l.offer)?;
                it.time_ms = l.time_ms;
                node.queue(it)
            });
            if let Err(e) = queued {
                idn_open_protocol::log::log(&format!(
                    "files: {} not offered again now: {e}",
                    l.offer.name
                ));
            }
        }
    }

    fn later_path(&self, id: &str) -> PathBuf {
        self.out.dir().join(format!("{id}{LATER_SUFFIX}"))
    }

    fn later(&self, id: &str) -> Option<Later> {
        let l: Later = serde_json::from_slice(&std::fs::read(self.later_path(id)).ok()?).ok()?;
        (l.offer.id == id).then_some(l)
    }

    fn keep_later(&self, l: &Later) -> io::Result<()> {
        idn_common::fsutil::write_atomic(
            &self.later_path(&l.offer.id),
            &serde_json::to_vec(l).map_err(io::Error::other)?,
        )
    }

    /// The copy `id` in `files/out/` deleted, and its offer to be made again with it; whether
    /// the copy was there.
    fn drop_out(&self, id: &str) -> io::Result<bool> {
        let _ = std::fs::remove_file(self.later_path(id));
        self.out.remove(id)
    }

    /// The Site Manager has this machine's file whole (`idn.file.taken`): its copy goes.
    pub(crate) fn taken(&self, payload: &[u8]) -> (u8, Vec<u8>) {
        let id = serde_json::from_slice::<serde_json::Value>(payload)
            .ok()
            .and_then(|v| v["id"].as_str().map(str::to_owned));
        match id {
            Some(id) if lf::valid_id(&id) => {
                let _ = self.drop_out(&id);
                (wire::ST_OK, Vec::new())
            }
            _ => wire::refused(wire::ST_REFUSED, Code::BadRequest.why("not a file id")),
        }
    }

    /// The Site Manager offers a file (`idn.file.offer`, idn-link.md §L.9.2): kept to
    /// fetch, now or when the link is next up. Answered for the item sent down.
    pub(crate) fn offered(&self, payload: &[u8]) -> (u8, Vec<u8>) {
        let Ok(o) = serde_json::from_slice::<Offer>(payload) else {
            return wire::refused(wire::ST_REFUSED, Code::BadRequest.why("not a file offer"));
        };
        if !lf::valid_id(&o.id) || !lf::valid_sha256(&o.sha256) {
            return wire::refused(wire::ST_REFUSED, Code::BadRequest.why("not a file offer"));
        }
        if o.size > self.max {
            idn_open_protocol::log::log(&format!(
                "files: {} ({} bytes) offered: over [files] max_gb; refused",
                o.name, o.size
            ));
            return wire::refused(
                wire::ST_REFUSED,
                Code::TooLarge.why("too large for this machine"),
            );
        }
        if self
            .inbox
            .get(&o.id)
            .is_some_and(|i| i.sha256.eq_ignore_ascii_case(&o.sha256))
        {
            return (wire::ST_DUPLICATE, Vec::new());
        }
        let at = self.inbox.dir().join(format!("{}{OFFER_SUFFIX}", o.id));
        let saved = std::fs::create_dir_all(self.inbox.dir()).and_then(|_| {
            idn_common::fsutil::write_atomic(&at, &serde_json::to_vec(&o).unwrap_or_default())
        });
        if let Err(e) = saved {
            return wire::refused(wire::ST_ERROR, e);
        }
        self.wake.notify_one();
        (wire::ST_OK, Vec::new())
    }

    /// Looks at the offers waiting now (the link just came up).
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Offers waiting to be fetched.
    fn pending(&self) -> Vec<Offer> {
        let Ok(rd) = std::fs::read_dir(self.inbox.dir()) else {
            return Vec::new();
        };
        rd.flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let id = name.to_str()?.strip_suffix(OFFER_SUFFIX)?.to_owned();
                let o: Offer = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
                (lf::valid_id(&id) && o.id == id).then_some(o)
            })
            .collect()
    }

    /// Offer `o`'s file when it is kept here already (the Node stopped after it was kept,
    /// before its offer went): the offer goes, and the programs are told of the file. (It
    /// was fetched anew from a Site Manager that had let go of its copy, and the answer
    /// deleted the file received.) Reads a file through at worst: not on the runtime.
    fn kept_already(&self, o: &Offer) -> bool {
        let Some(info) = self
            .inbox
            .get(&o.id)
            .filter(|i| i.sha256.eq_ignore_ascii_case(&o.sha256))
        else {
            return false;
        };
        self.drop_offer(o);
        let _ = self.events.send(info);
        true
    }

    /// Forgets offer `o` and what was fetched of it so far; a file kept under its id stays.
    fn drop_offer(&self, o: &Offer) {
        for end in [OFFER_SUFFIX, ".part", ".v.part"] {
            let _ = std::fs::remove_file(self.inbox.dir().join(format!("{}{end}", o.id)));
        }
    }

    /// Fetches offer `o` from the Site Manager over `link`, resumable; once whole and
    /// checked, kept in `files/in/` and told.
    async fn fetch(&self, link: &crate::transport::Link, o: &Offer) -> io::Result<FileInfo> {
        let part = self
            .inbox
            .part(&o.id)
            .ok_or_else(|| idn_common::err::invalid_input("not a file id"))?;
        let limits = lf::Limits {
            max_size: self.max,
            pace: self.down.as_deref(),
        };
        // (What the part holds already is on disk: counted in the folder; the rest is
        // reserved before it comes.)
        let (got, ack) = lf::fetch(
            link,
            &o.id,
            &part,
            Some(o.sha256.as_str()),
            limits,
            &self.budget,
        )
        .await?;
        let info = FileInfo {
            id: o.id.clone(),
            name: lf::clean_name(&o.name),
            size: got.size,
            sha256: got.sha256,
            from: None,
            time_ms: wire::now_ms(),
        };
        let (inbox, part2, info2) = (self.inbox.clone(), part.clone(), info.clone());
        // Kept (moved into place, synced) before the Site Manager hears it was taken.
        crate::blocking::run("keeping a fetched file", move || {
            lf::keep(&inbox, &part2, &info2)
        })
        .await??;
        ack.taken().await;
        let _ = std::fs::remove_file(self.inbox.dir().join(format!("{}{OFFER_SUFFIX}", o.id)));
        Ok(info)
    }

    /// What a fetch of offer `o` came to: told and logged; the offer dropped only on the
    /// Site Manager's last word, or for a file too large to take here. A failure here (the
    /// disk, a folder's or a part's permissions), though of the same kind, is tried again.
    fn fetch_ended(&self, o: &Offer, r: io::Result<FileInfo>) {
        match r {
            Ok(info) => {
                idn_open_protocol::log::log(&format!(
                    "files: {} ({} bytes) received from the Site Manager",
                    info.name, info.size
                ));
                let _ = self.events.send(info);
            }
            Err(e) if lf::is_final_answer(&e) => {
                idn_open_protocol::log::log(&format!(
                    "files: {} not fetched: {e}; offer dropped",
                    o.name
                ));
                self.drop_offer(o);
            }
            Err(e) => {
                static SAID: Mutex<idn_open_protocol::log::Throttle> = Mutex::new(
                    idn_open_protocol::log::Throttle::new(Duration::from_secs(60)),
                );
                SAID.lock_ok().log(
                    &format!("files: {} not fetched yet: {e} (tried again)", o.name),
                    "fetch failures",
                );
            }
        }
    }

    /// Answers the Site Manager's fetch of a file this machine offered (`OP_FETCH`); the
    /// copy goes once it was taken whole.
    pub(crate) async fn serve(
        &self,
        mut send: crate::transport::Send,
        recv: crate::transport::Recv,
        it: &Item,
    ) {
        // More than its fetches at once wait their turn (answered "busy" only before the
        // Site Manager would stop waiting for an answer).
        let wait = tokio::time::timeout(lf::QUEUE_WAIT, self.serving.clone().acquire_owned());
        let Ok(Ok(_permit)) = wait.await else {
            let _ = wire::write_refusal(
                &mut send,
                wire::ST_ERROR,
                Code::Busy.why("busy: too many fetches"),
            )
            .await;
            return;
        };
        let out = self.out.clone();
        let mut asked = None;
        let lookup = |id: &str| {
            asked = Some(id.to_owned());
            out.open(id)
        };
        match lf::serve(send, recv, it, lookup, self.up.as_deref()).await {
            Ok(true) => {
                if let Some(id) = asked {
                    let _ = self.out.remove(&id);
                    idn_open_protocol::log::log(&format!(
                        "files: {id} taken whole by the Site Manager; the copy here removed"
                    ));
                }
            }
            Ok(false) => {}
            Err(e) => idn_open_protocol::log::log(&format!("files: a fetch from here: {e}")),
        }
    }
}

/// The file id a queued file offer (`idn.file`, `OP_FILE`) names.
pub(crate) fn offer_id(it: &Item) -> Option<String> {
    if it.op != wire::OP_FILE || it.kind != lf::KIND {
        return None;
    }
    let o = serde_json::from_slice::<Offer>(&it.payload).ok()?;
    lf::valid_id(&o.id).then_some(o.id)
}

/// The ids of the files in `dir` (a file's bytes or its description, either alone).
fn out_ids(dir: &Path) -> HashSet<String> {
    let mut ids = HashSet::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return ids;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(n) = name.to_str() else { continue };
        let id = n.strip_suffix(".json").unwrap_or(n);
        if lf::valid_id(id) {
            ids.insert(id.to_owned());
        }
    }
    ids
}

/// The file's 32-hex id as an item id.
fn hex16(id: &str) -> Option<[u8; 16]> {
    idn_common::hex::unhex(id)?.try_into().ok()
}

/// Fetches the Site Manager's offers while the link client lives (`node` gives it while
/// it does): when one comes, and again every [`RETRY`] while the link is up; and makes this
/// machine's own again that there was no room for.
pub(crate) async fn run(node: impl Fn() -> Option<LinkClient> + Send + 'static) {
    loop {
        let Some(me) = node() else { return };
        if me.stopped() {
            return;
        }
        let files = me.files().clone();
        if let Some(link) = me.link_now() {
            let (files2, me2) = (files.clone(), me.clone());
            // (Refused a thread: the next time round.)
            let _ = crate::blocking::run("offering files again", move || files2.offer_again(&me2))
                .await;
            for o in files.pending() {
                if !files.fetching.lock_ok().insert(o.id.clone()) {
                    continue;
                }
                let (files2, link2) = (files.clone(), link.clone());
                tokio::spawn(async move {
                    let _permit = files2.fetches.clone().acquire_owned().await;
                    let (files3, o3) = (files2.clone(), o.clone());
                    let here = crate::blocking::run("looking for a file kept", move || {
                        files3.kept_already(&o3)
                    })
                    .await;
                    // (Not known: not fetched now, but at the next time round.)
                    if !matches!(here, Ok(false)) {
                        files2.fetching.lock_ok().remove(&o.id);
                        return;
                    }
                    let r = files2.fetch(&link2, &o).await;
                    files2.fetching.lock_ok().remove(&o.id);
                    files2.fetch_ended(&o, r);
                });
            }
        }
        drop(me);
        let _ = tokio::time::timeout(RETRY, files.wake.notified()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_are_checked_and_kept() {
        let d = std::env::temp_dir().join(format!("idn-node-files-{}", lf::new_id()));
        let f = NodeFiles::new(&d, None);
        let good = Offer {
            id: lf::new_id(),
            name: "show.mp4".into(),
            size: 1 << 20,
            sha256: "ab".repeat(32),
        };
        assert_eq!(
            f.offered(&serde_json::to_vec(&good).unwrap()).0,
            wire::ST_OK
        );
        assert_eq!(f.pending(), vec![good.clone()]);
        let mut bad = good.clone();
        bad.id = "../x".into();
        assert_eq!(
            f.offered(&serde_json::to_vec(&bad).unwrap()).0,
            wire::ST_REFUSED
        );
        let mut big = good.clone();
        big.size = 17 << 30;
        assert_eq!(
            f.offered(&serde_json::to_vec(&big).unwrap()).0,
            wire::ST_REFUSED
        );
        assert!(f.delete(&good.id).is_ok());
        assert!(f.pending().is_empty());
        assert_eq!(hex16(&"0f".repeat(16)), Some([0x0f; 16]));
        assert_eq!(hex16("../"), None);
        let _ = std::fs::remove_dir_all(d);
    }

    /// A failure of this machine's own disk keeps the offer, whatever its kind; the Site
    /// Manager's last word drops it.
    #[test]
    fn only_a_last_word_drops_an_offer() {
        let d = std::env::temp_dir().join(format!("idn-node-files-{}", lf::new_id()));
        let f = NodeFiles::new(&d, None);
        let o = Offer {
            id: lf::new_id(),
            name: "show.mp4".into(),
            size: 1 << 20,
            sha256: "ab".repeat(32),
        };
        assert_eq!(f.offered(&serde_json::to_vec(&o).unwrap()).0, wire::ST_OK);
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::NotFound,
            io::ErrorKind::FileTooLarge,
        ] {
            f.fetch_ended(&o, Err(io::Error::new(kind, "this disk")));
            assert_eq!(f.pending(), vec![o.clone()], "{kind:?}");
        }
        f.fetch_ended(
            &o,
            Err(lf::final_answer(io::ErrorKind::NotFound, "no such file")),
        );
        assert!(f.pending().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An offer left behind for a file already received: the file stays, whatever the Site
    /// Manager says, and its offer goes with no second fetch.
    #[test]
    fn a_file_received_outlives_its_offer() {
        let d = idn_common::testing::TempDir::new("link-files-received");
        let f = NodeFiles::new(&d, None);
        let o = Offer {
            id: lf::new_id(),
            name: "show.mp4".into(),
            size: 1,
            sha256: idn_open_protocol::hash::sha256_hex(b"x"),
        };
        let offer = serde_json::to_vec(&o).unwrap();
        assert_eq!(f.offered(&offer).0, wire::ST_OK);
        assert!(!f.kept_already(&o), "not here yet");
        let part = f.inbox.dir().join(format!("{}.part", o.id));
        std::fs::write(&part, b"x").unwrap();
        let info = FileInfo {
            id: o.id.clone(),
            name: o.name.clone(),
            size: 1,
            sha256: o.sha256.clone(),
            from: None,
            time_ms: wire::now_ms(),
        };
        f.inbox.put(&part, &info).unwrap();
        // The offer's file still there, as after a power cut.
        assert_eq!(f.pending(), vec![o.clone()]);
        let gone = lf::final_answer(io::ErrorKind::NotFound, "no such file");
        f.fetch_ended(&o, Err(gone));
        assert!(f.pending().is_empty() && f.get(&o.id).is_some());
        std::fs::write(f.inbox.dir().join(format!("{}{OFFER_SUFFIX}", o.id)), offer).unwrap();
        let mut told = f.events();
        assert!(f.kept_already(&o));
        assert!(f.pending().is_empty() && f.get(&o.id).is_some());
        assert_eq!(told.try_recv().unwrap().id, o.id);
    }

    /// At a start, a copy whose offer the Site Manager has already taken stays while it may
    /// still be fetched; one cut short, or offered long ago, goes.
    #[test]
    fn copies_nothing_can_fetch_any_more_are_swept() {
        let d = std::env::temp_dir().join(format!("idn-node-files-{}", lf::new_id()));
        let f = NodeFiles::new(&d, None);
        let out = d.join("files").join("out");
        std::fs::create_dir_all(&out).unwrap();
        let (kept, bad, half) = (lf::new_id(), lf::new_id(), lf::new_id());
        for id in [&kept, &bad] {
            std::fs::write(out.join(id), b"x").unwrap();
            std::fs::write(out.join(format!("{id}.json")), b"{}").unwrap();
        }
        // Whole, their offers gone from the outbox: one a moment ago, one long ago.
        let (offered, old) = (lf::new_id(), lf::new_id());
        let long = OFFERED_KEPT.as_millis() as i64;
        for (id, age) in [(&offered, 60_000), (&old, long + 60_000)] {
            let info = FileInfo {
                id: id.clone(),
                name: "show.mp4".into(),
                size: 1,
                sha256: idn_open_protocol::hash::sha256_hex(b"x"),
                from: None,
                time_ms: wire::now_ms() - age,
            };
            std::fs::write(out.join(id), b"x").unwrap();
            let info = serde_json::to_vec(&info).unwrap();
            std::fs::write(out.join(format!("{id}.json")), info).unwrap();
        }
        // Bytes kept, the Node stopped before their description was written.
        std::fs::write(out.join(&half), b"x").unwrap();
        let offer = Offer {
            id: kept.clone(),
            name: "a".into(),
            size: 1,
            sha256: String::new(),
        };
        let it = Item::new(wire::OP_FILE, lf::KIND, serde_json::to_vec(&offer).unwrap());
        assert_eq!(offer_id(&it).as_deref(), Some(kept.as_str()));
        assert_eq!(
            offer_id(&Item::new(wire::OP_MESSAGE, lf::KIND, it.payload.clone())),
            None
        );
        f.sweep_out(|| Ok([kept.clone()].into_iter().collect()));
        assert_eq!(out_ids(&out), HashSet::from([kept, offered]));
        let _ = std::fs::remove_dir_all(d);
    }

    /// A file there is no room for is kept with its offer, over a restart too, and offered
    /// again under the same id once due, after a longer wait each time; taken or refused for
    /// good, nothing of the offer is left.
    #[test]
    fn a_file_there_is_no_room_for_is_offered_again() {
        let d = idn_common::testing::TempDir::new("link-files-later");
        let c = LinkClient::start(crate::machine::client::LinkConfig {
            state_dir: d.to_path_buf(),
            name: "test machine".into(),
            version: "0".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let f = c.files();
        let id = f
            .offer_bytes(&c, "show.mp4", vec![7; lf::INLINE_MAX as usize + 1])
            .unwrap();
        let queued = || c.queued_items();
        let it = queued().remove(0);
        assert_eq!(offer_id(&it).as_deref(), Some(id.as_str()));
        let wait = || f.later(&id).unwrap().next_ms - wire::now_ms();
        assert!(f.offer_later(&it));
        let first = wait();
        assert!(first > 0 && first <= LATER_FIRST.as_millis() as i64);
        assert!(f.offer_later(&it));
        assert!(wait() > first, "a longer wait");
        for _ in 0..40 {
            assert!(f.offer_later(&it));
        }
        assert!(wait() <= LATER_MOST.as_millis() as i64);
        // Its offer out of the outbox, a start: the copy stays, however old its offer.
        f.sweep_out(|| Ok(HashSet::new()));
        assert_eq!(f.kept_out(), HashSet::from([id.clone()]));
        // Not due yet, then due.
        f.offer_again(&c);
        assert_eq!(queued().len(), 1);
        let mut l = f.later(&id).unwrap();
        l.next_ms = wire::now_ms() - 1;
        f.keep_later(&l).unwrap();
        f.offer_again(&c);
        f.offer_again(&c);
        assert_eq!(queued().len(), 2, "queued once more, not twice");
        assert_eq!(queued()[1], it);
        // Taken: its copy waits to be fetched, and it isn't offered again.
        f.offer_kept(&it);
        assert!(f.later(&id).is_none());
        assert_eq!(f.kept_out(), HashSet::from([id.clone()]));
        // Refused for good.
        assert!(f.offer_later(&it));
        f.offer_settled(&it);
        assert!(f.later(&id).is_none());
        assert!(f.kept_out().is_empty());
        // (No file's offer: its sender is to keep it.)
        assert!(!f.offer_later(&Item::new(wire::OP_MESSAGE, "note", Vec::new())));
        c.stop();
    }

    /// The site changed: a copy offered to the last one goes, but not one whose offer is
    /// still queued, nor one just put there whose offer is about to be.
    #[test]
    fn a_site_left_takes_its_copies_with_it() {
        let d = idn_common::testing::TempDir::new("link-files-site-left");
        let f = NodeFiles::new(&d, None);
        std::fs::create_dir_all(f.out.dir()).unwrap();
        let (last, queued, coming) = (lf::new_id(), lf::new_id(), lf::new_id());
        for id in [&last, &queued, &coming] {
            std::fs::write(f.out.dir().join(id), b"x").unwrap();
            std::fs::write(f.out.dir().join(format!("{id}.json")), b"{}").unwrap();
        }
        let hold = f.offering(&coming);
        // The outbox can't be read: nothing deleted.
        f.site_left(f.kept_out(), || Err(io::Error::other("a test")));
        assert_eq!(f.kept_out().len(), 3);
        let offers = || Ok(HashSet::from([queued.clone()]));
        f.site_left(f.kept_out(), offers);
        assert_eq!(
            f.kept_out(),
            HashSet::from([queued.clone(), coming.clone()])
        );
        drop(hold);
        f.site_left(f.kept_out(), offers);
        assert_eq!(f.kept_out(), HashSet::from([queued.clone()]));
    }
}
