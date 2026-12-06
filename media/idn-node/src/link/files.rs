//! Large files over the link on the machine's side (idn-link.md §L.9.2): files a program
//! offers the Site Manager wait in `<state>/files/out/` until it has fetched them whole;
//! files the Site Manager offers the machine (`idn.file.offer`) are fetched into
//! `<state>/files/in/`, resumed after drops, checked, and kept until a program deletes
//! them. The local API (§N.46: `POST /files`, `GET /files`, `GET|DELETE /files/{id}`), the
//! local MQTT endpoint (`idn/local/file`, §N.47.5) and [`crate::link::handle::LinkHandle`]
//! give them to the machine's programs.
//!
//! Limits (`[files]` in `node.toml`, the machine's own): the largest file `max_gb` (16),
//! all of `files/` `keep_gb` (50; a new file beyond it refused, nothing deleted for it;
//! transfers under way reserve their bytes first), `max_rate` bytes per second each way
//! on the link (none), shared by its transfers. At most 4 fetches at once each way; more
//! wait their turn.

use crate::link::client::LinkClient;
use crate::link::wire::{self, Item};
use idn_common::sync::LockOk as _;
use idn_link::config::FilesConfig;
use idn_link::files::{self as lf, Budget, FileInfo, Folder, Offer, Pacer, Refused};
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
/// An offer waiting in `files/in/` to be fetched: `<id>.offer.json`.
const OFFER_SUFFIX: &str = ".offer.json";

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
    /// An offer came (or the link is up): look at the offers now.
    wake: tokio::sync::Notify,
    /// Each file received, once whole and checked.
    events: tokio::sync::broadcast::Sender<FileInfo>,
}

impl std::fmt::Debug for NodeFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeFiles").field("root", &self.root).finish_non_exhaustive()
    }
}

impl NodeFiles {
    /// The files in `state/files/`, bounded as `cfg` says (`[files]`).
    pub fn new(state: &Path, cfg: Option<&FilesConfig>) -> NodeFiles {
        let root = state.join("files");
        let cfg = cfg.cloned().unwrap_or_default();
        // Bytes per second: a number meant as MB/s stalls every transfer (lab N34).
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
            wake: tokio::sync::Notify::new(),
            events: tokio::sync::broadcast::channel(64).0,
        };
        files.sweep();
        files
    }

    /// Uploads cut off before (`*.up.part`) removed.
    fn sweep(&self) {
        for d in [self.out.dir(), self.inbox.dir()] {
            let Ok(rd) = std::fs::read_dir(d) else { continue };
            for e in rd.flatten() {
                if e.file_name().to_str().is_some_and(|n| n.ends_with(".up.part")) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    /// Removes the copies in `files/out/` no queued offer is for: `queued` gives the ids
    /// the outbox's file offers name (asked only when `files/out/` holds anything). Run
    /// at the start, before anything is offered.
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
        for id in ids.difference(&queued) {
            if self.out.remove(id).is_ok() {
                gone += 1;
            }
        }
        if gone > 0 {
            idn_open_protocol::log::log(&format!(
                "files: {gone} file(s) in files/out/ had no offer waiting: deleted"
            ));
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
            let bytes = std::fs::read(&path)?;
            let id = node.send_file(&info.name, bytes)?;
            let _ = self.out.remove(&info.id);
            return Ok(id);
        }
        let offer = Offer {
            id: info.id.clone(),
            name: info.name.clone(),
            size: info.size,
            sha256: info.sha256.clone(),
        };
        let mut it = Item::new(
            wire::OP_FILE,
            lf::KIND,
            serde_json::to_vec(&offer).map_err(io::Error::other)?,
        );
        // The offer's id is the file's: the Site Manager tells repeats apart by it.
        if let Some(b) = hex16(&info.id) {
            it.id = b;
        }
        match node.queue(it) {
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
        let info =
            lf::receive(body, &self.out, &id, name, self.max, &self.budget, length, None).await?;
        let (node, info2) = (node.clone(), info.clone());
        let r = tokio::task::spawn_blocking(move || node.files().queue_offer(&node, &info2))
            .await
            .map_err(|e| Refused::Io(io::Error::other(e)))?;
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
            lf::sync_file(&tmp)?;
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

    /// The Site Manager refused an offer for good (too large, no room there), or has
    /// the file whole already: the copy kept for it goes.
    pub(crate) fn offer_settled(&self, it: &Item) {
        if let Some(id) = offer_id(it) {
            let _ = self.out.remove(&id);
        }
    }

    /// The Site Manager has this machine's file whole (`idn.file.taken`): its copy goes.
    pub(crate) fn taken(&self, payload: &[u8]) -> (u8, Vec<u8>) {
        let id = serde_json::from_slice::<serde_json::Value>(payload)
            .ok()
            .and_then(|v| v["id"].as_str().map(str::to_owned));
        match id {
            Some(id) if lf::valid_id(&id) => {
                let _ = self.out.remove(&id);
                (wire::ST_OK, Vec::new())
            }
            _ => (wire::ST_REFUSED, b"not a file id".to_vec()),
        }
    }

    /// The Site Manager offers a file (`idn.file.offer`, idn-link.md §L.9.2): kept to
    /// fetch, now or when the link is next up. Answered for the item sent down.
    pub(crate) fn offered(&self, payload: &[u8]) -> (u8, Vec<u8>) {
        let Ok(o) = serde_json::from_slice::<Offer>(payload) else {
            return (wire::ST_REFUSED, b"not a file offer".to_vec());
        };
        if !lf::valid_id(&o.id) || !lf::valid_sha256(&o.sha256) {
            return (wire::ST_REFUSED, b"not a file offer".to_vec());
        }
        if o.size > self.max {
            idn_open_protocol::log::log(&format!(
                "files: {} ({} bytes) offered: over [files] max_gb; refused",
                o.name, o.size
            ));
            return (wire::ST_REFUSED, b"too large for this machine".to_vec());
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
            return (wire::ST_ERROR, e.to_string().into_bytes());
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

    /// Fetches offer `o` from the Site Manager over `link`, resumable; once whole and
    /// checked, kept in `files/in/` and told.
    async fn fetch(&self, link: &idn_link::transport::Link, o: &Offer) -> io::Result<FileInfo> {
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
        let (got, ack) =
            lf::fetch(link, &o.id, &part, Some(o.sha256.as_str()), limits, &self.budget).await?;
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
        tokio::task::spawn_blocking(move || lf::keep(&inbox, &part2, &info2))
            .await
            .map_err(io::Error::other)??;
        ack.taken().await;
        let _ = std::fs::remove_file(self.inbox.dir().join(format!("{}{OFFER_SUFFIX}", o.id)));
        Ok(info)
    }

    /// Answers the Site Manager's fetch of a file this machine offered (`OP_FETCH`); the
    /// copy goes once it was taken whole.
    pub(crate) async fn serve(
        &self,
        mut send: idn_link::transport::Send,
        recv: idn_link::transport::Recv,
        it: &Item,
    ) {
        // More than its fetches at once wait their turn (answered "busy" only before the
        // Site Manager would stop waiting for an answer).
        let wait = tokio::time::timeout(lf::QUEUE_WAIT, self.serving.clone().acquire_owned());
        let Ok(Ok(_permit)) = wait.await else {
            let _ = wire::write_answer(&mut send, wire::ST_ERROR, b"busy: too many fetches").await;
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

// ---- the local API (idn-node.md §N.46)

use super::local_api::{Api, authorised, denied, err, local};
use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

#[derive(serde::Deserialize)]
pub(super) struct NameQuery {
    name: String,
}

/// `POST /files?name=`: the body streamed into `files/out/` and offered to the Site
/// Manager; `{"id"}`. 413 over `[files] max_gb`, 507 when `files/` is full.
pub(super) async fn api_post(
    State(api): State<Api>,
    h: HeaderMap,
    Query(q): Query<NameQuery>,
    body: axum::body::Body,
) -> Response {
    if !local(&h) || !authorised(&api, &h) {
        return denied(&h);
    }
    let files = api.node.files().clone();
    // Said up front when the length is given (and reserved from the start).
    let length = h
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    match files.upload(&api.node, body.into_data_stream(), &q.name, length).await {
        Ok(id) => Json(serde_json::json!({ "id": id })).into_response(),
        Err(e @ Refused::TooLarge(_)) => err(StatusCode::PAYLOAD_TOO_LARGE, e),
        Err(e @ Refused::NoRoom) => err(StatusCode::INSUFFICIENT_STORAGE, e),
        Err(Refused::Io(e)) => {
            let code = match e.kind() {
                io::ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
                io::ErrorKind::Other if e.to_string().starts_with("the upload:") => {
                    StatusCode::BAD_REQUEST
                }
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            err(code, e)
        }
    }
}

/// `GET /files`: the files the Site Manager sent, oldest first.
pub(super) async fn api_list(State(api): State<Api>, h: HeaderMap) -> Response {
    if !local(&h) || !authorised(&api, &h) {
        return denied(&h);
    }
    let files = api.node.files().clone();
    match tokio::task::spawn_blocking(move || files.list()).await {
        Ok(l) => Json(l).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `GET /files/{id}`: a file the Site Manager sent, whole or the range asked.
pub(super) async fn api_get(
    State(api): State<Api>,
    h: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if !local(&h) || !authorised(&api, &h) {
        return denied(&h);
    }
    let files = api.node.files().clone();
    let opened = tokio::task::spawn_blocking(move || files.open(&id))
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)));
    match opened {
        Ok(Some((file, info))) => lf::http_file(file, &info, &h).await,
        Ok(None) => err(StatusCode::NOT_FOUND, "no such file"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `DELETE /files/{id}`: a file the Site Manager sent, deleted.
pub(super) async fn api_delete(
    State(api): State<Api>,
    h: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if !local(&h) || !authorised(&api, &h) {
        return denied(&h);
    }
    if !lf::valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such file");
    }
    match api.node.files().delete(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "no such file"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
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
    if id.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(id.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Fetches the Site Manager's offers while the link client lives (`node` gives it while
/// it does): when one comes, and again every [`RETRY`] while the link is up.
pub(crate) async fn run(node: impl Fn() -> Option<LinkClient> + Send + 'static) {
    loop {
        let Some(me) = node() else { return };
        if me.stopped() {
            return;
        }
        let files = me.files().clone();
        if let Some(link) = me.link_now() {
            for o in files.pending() {
                if !files.fetching.lock_ok().insert(o.id.clone()) {
                    continue;
                }
                let (files2, link2) = (files.clone(), link.clone());
                tokio::spawn(async move {
                    let _permit = files2.fetches.clone().acquire_owned().await;
                    let r = files2.fetch(&link2, &o).await;
                    files2.fetching.lock_ok().remove(&o.id);
                    match r {
                        Ok(info) => {
                            idn_open_protocol::log::log(&format!(
                                "files: {} ({} bytes) received from the Site Manager",
                                info.name, info.size
                            ));
                            let _ = files2.events.send(info);
                        }
                        // For good: the offer dropped (the Site Manager no longer has it,
                        // it is too large here, or refused).
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::NotFound
                                    | io::ErrorKind::FileTooLarge
                                    | io::ErrorKind::PermissionDenied
                            ) =>
                        {
                            idn_open_protocol::log::log(&format!(
                                "files: {} not fetched: {e}; offer dropped",
                                o.name
                            ));
                            let _ = files2.delete(&o.id);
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
        assert_eq!(f.offered(&serde_json::to_vec(&good).unwrap()).0, wire::ST_OK);
        assert_eq!(f.pending(), vec![good.clone()]);
        let mut bad = good.clone();
        bad.id = "../x".into();
        assert_eq!(f.offered(&serde_json::to_vec(&bad).unwrap()).0, wire::ST_REFUSED);
        let mut big = good.clone();
        big.size = 17 << 30;
        assert_eq!(f.offered(&serde_json::to_vec(&big).unwrap()).0, wire::ST_REFUSED);
        assert!(f.delete(&good.id).is_ok());
        assert!(f.pending().is_empty());
        assert_eq!(hex16(&"0f".repeat(16)), Some([0x0f; 16]));
        assert_eq!(hex16("../"), None);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn copies_with_no_offer_waiting_are_swept() {
        let d = std::env::temp_dir().join(format!("idn-node-files-{}", lf::new_id()));
        let f = NodeFiles::new(&d, None);
        let out = d.join("files").join("out");
        std::fs::create_dir_all(&out).unwrap();
        let (kept, lost, half) = (lf::new_id(), lf::new_id(), lf::new_id());
        for id in [&kept, &lost] {
            std::fs::write(out.join(id), b"x").unwrap();
            std::fs::write(out.join(format!("{id}.json")), b"{}").unwrap();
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
        assert_eq!(offer_id(&Item::new(wire::OP_MESSAGE, lf::KIND, it.payload.clone())), None);
        f.sweep_out(|| Ok([kept.clone()].into_iter().collect()));
        assert_eq!(out_ids(&out), HashSet::from([kept]));
        let _ = std::fs::remove_dir_all(d);
    }
}
