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

use super::*;
use idn_link::files::{self as lf, Budget, FileInfo, Folder, Offer, Pacer};
use std::collections::HashSet;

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
}

/// The offer `id` waiting in `folder` to be fetched.
fn pending_in(folder: &Folder, id: &str) -> Option<Pending> {
    let at = folder.dir().join(format!("{id}.offer.json"));
    serde_json::from_slice(&std::fs::read(at).ok()?).ok()
}

/// Every offer waiting in `folder` to be fetched.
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

/// Bytes of `folder` held and promised (offers accepted, not yet fetched whole).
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

impl State {
    pub(super) fn new(cfg: &Config) -> State {
        let folder = Folder::new(cfg.data_dir.join("files"));
        // Uploads cut off before.
        if let Ok(rd) = std::fs::read_dir(folder.dir()) {
            for e in rd.flatten() {
                if e.file_name().to_str().is_some_and(|n| n.ends_with(".up.part")) {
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
        let f2 = folder.clone();
        State {
            budget: Budget::new(move || cap.saturating_sub(committed_in(&f2))),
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
        self.fetches.lock_ok().retain(|_, s| Arc::strong_count(s) > 1);
        self.serving.lock_ok().retain(|_, s| Arc::strong_count(s) > 1);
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

    /// Every offer waiting to be fetched.
    fn all_pending(&self) -> Vec<Pending> {
        all_pending_in(&self.folder)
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
        let (folder, cap, extra) = (st.folder.clone(), st.cap, had.map_or(0, |f| f.size));
        let budget = st
            .budget
            .with_room(move || (cap + extra).saturating_sub(committed_in(&folder)));
        lf::receive(body, &st.folder, id, name, st.max, &budget, length, None)
            .await
            .map_err(|e| match e {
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
        let was = st.folder.remove(id)?;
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
            idn_open_protocol::log::log(&format!("files: {id}: telling the machine its copy may go: {e}"));
        }
    }

    /// Offers file `id` to machine `fp` (`POST /api/machines/{fp}/files`): a message
    /// `idn.file.offer` sent down, delivered when the machine is next online; the machine
    /// then fetches it. `name` in place of the file's own. The message's id.
    pub fn offer_file(&self, fp: &str, id: &str, name: Option<&str>) -> Result<String, FileRefused> {
        let st = &self.0.files;
        let Some(info) = st.folder.get(id) else {
            return Err(FileRefused::NotFound);
        };
        let mut to = st.offered_to(id).map_err(FileRefused::Io)?;
        if !to.iter().any(|f| f == fp) {
            to.push(fp.to_owned());
            idn_common::fsutil::write_atomic(
                &st.to_path(id),
                &serde_json::to_vec(&to).unwrap_or_default(),
            )
            .map_err(FileRefused::Io)?;
        }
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
            let status = if p.fp == fp { wire::ST_OK } else { wire::ST_REFUSED };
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
                let name = me.machine(&p.fp).map(|m| m.name).unwrap_or_default();
                match r {
                    Ok(None) => {}
                    Ok(Some(size)) => idn_open_protocol::log::log(&format!(
                        "site manager: {name}'s file {} ({size} bytes) received",
                        p.offer.name
                    )),
                    // For good: the machine no longer has it, or it can't be taken here.
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound
                                | io::ErrorKind::FileTooLarge
                                | io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        idn_open_protocol::log::log(&format!(
                            "site manager: {name}'s file {} not fetched: {e}; dropped",
                            p.offer.name
                        ));
                        let _ = me.delete_file(&id);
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
            });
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
                }
                i
            }
            Some(_) => {
                // Another's file under this id (kept before the offer): the offer can't
                // be taken; the machine's copy goes.
                let _ = std::fs::remove_file(st.offer_path(id));
                self.tell_taken(&p.fp, id);
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "another file has that id here",
                ));
            }
            None => {
                let Some(link) = self.0.online.lock_ok().get(&p.fp).map(|(l, _, _)| l.clone())
                else {
                    return Ok(None);
                };
                let sem = State::semaphore(&st.fetches, &p.fp, st.per_link);
                let _permit = sem.acquire_owned().await.map_err(io::Error::other)?;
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
                let (cap, folder, size, id2) = (st.cap, st.folder.clone(), p.offer.size, id.clone());
                let budget = Budget::new(move || {
                    let own = size.saturating_sub(part_len(&folder, &id2));
                    (cap + own).saturating_sub(committed_in(&folder))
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
                let (got, ack) =
                    lf::fetch(&link, id, &part, Some(p.offer.sha256.as_str()), limits, &budget)
                        .await?;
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
                tokio::task::spawn_blocking(move || lf::keep(&f, &part2, &info2))
                    .await
                    .map_err(io::Error::other)??;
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
        // The machine deletes its copy on this too: one that missed the fetch's end
        // (the link dropped after the last byte) would otherwise keep it.
        self.tell_taken(&p.fp, id);
        Ok(Some(info.size))
    }

    /// A machine fetches a file offered to it (`OP_FETCH` on a stream it opened).
    pub(super) async fn serve_file(
        &self,
        fp: &str,
        mut send: LinkSend,
        recv: LinkRecv,
        it: &Item,
    ) {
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
                idn_open_protocol::log::log(&format!(
                    "site manager: {name} took a file whole"
                ));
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
}
