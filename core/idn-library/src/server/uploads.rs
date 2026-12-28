//! Uploads: offers, what arrives on the channel and how a push ends.

use super::*;

/// An upload, from its offer to its item.
#[derive(Debug, Clone)]
pub(super) struct Upload {
    /// The uploading machine's fingerprint (only it may send the file).
    pub(super) from: String,
    pub(super) folder: String,
    pub(super) name: String,
    pub(super) size: u64,
    /// `waiting`, `receiving`, `cut` (stopped part way: what arrived is kept, and a push
    /// again goes on after it), `done` or `failed`. The uploading program goes by it alone:
    /// which of `cut` and `failed` an ended push leaves is decided once, by
    /// [`state_after`].
    pub(super) state: &'static str,
    pub(super) done: Arc<AtomicU64>,
    pub(super) item: Option<String>,
    /// The item was in the library already (same SHA-256): that one is answered.
    pub(super) existing: bool,
    pub(super) error: String,
    pub(super) at: Instant,
    /// Its bytes arrived when last looked at, and when it last showed life (offered, its
    /// push begun, a byte more since the look before): [`UPLOAD_IDLE`].
    pub(super) seen: u64,
    pub(super) active: Instant,
    /// Its pushes under way, and the newest one's number: a push still going when a newer
    /// began writes nothing more, and its end says nothing of the upload.
    pub(super) pushes: u32,
    pub(super) latest: Arc<Mutex<u64>>,
    /// When a push last showed life (begun, a byte written): [`UPLOAD_STALLED`].
    pub(super) stirred: Arc<Mutex<Instant>>,
    /// What it is for beyond a new item: an item's new bytes, or an entry made or changed
    /// with it ([`crate::replace`]); and that entry once in.
    pub(super) then: Option<crate::replace::Then>,
    pub(super) entry: Option<Value>,
}

impl Upload {
    /// Whether it is still to come, or arriving.
    pub(super) fn open(&self) -> bool {
        matches!(self.state, "waiting" | "receiving" | "cut")
    }

    /// How long it may show no life before it ends: one whose push never began less long.
    fn idle(&self) -> Duration {
        if *self.latest.lock_ok() == 0 {
            (UPLOAD_UNSENT + Duration::from_secs(self.size / UPLOAD_READ)).min(UPLOAD_IDLE)
        } else {
            UPLOAD_IDLE
        }
    }
}

/// An upload's file put beside its place, removed when it isn't taken in.
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl LibraryServer {
    /// An upload offered by machine `from`: its token, once the name, folder and size are
    /// good and it fits.
    pub(super) fn upload_offer(&self, from: &Peer, v: &Value) -> Result<Value, String> {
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
            let mut ups = self.inbound.uploads.lock_ok();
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
        let free = idn_open_protocol::diag::free_room(&self.dir).unwrap_or(u64::MAX);
        self.fits_in(free, Some(&from.fingerprint), size)?;
        let token = idn_common::hex::hex(&idn_open_protocol::random::secure_random::<12>());
        let mut ups = self.inbound.uploads.lock_ok();
        let of = |fp: Option<&str>| {
            ups.values()
                .filter(|u| u.open() && fp.is_none_or(|fp| u.from == fp))
                .count()
        };
        if of(Some(&from.fingerprint)) >= UPLOADS_OF_ONE {
            return Err(format!(
                "too many uploads at once: this machine has {UPLOADS_OF_ONE} under way"
            ));
        }
        if of(None) >= UPLOADS_MOST {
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
    /// after [`UPLOAD_IDLE`] without a byte (sooner when its push never began,
    /// [`UPLOAD_UNSENT`]), any other a day old, or the oldest of too many
    /// ([`UPLOADS_ENDED`]). One whose bytes keep coming stays, however long it takes.
    pub(crate) fn end_old_uploads(&self, now: Instant) {
        let mut ups = self.inbound.uploads.lock_ok();
        // (The newest ended are kept: a program just told of its end still asks.)
        let mut ended: Vec<(Instant, String, String)> = ups
            .iter()
            .filter(|(_, u)| !u.open())
            .map(|(t, u)| (u.active, t.clone(), u.from.clone()))
            .collect();
        ended.sort_by_key(|a| std::cmp::Reverse(a.0));
        let (mut all, mut of): (usize, BTreeMap<&str, usize>) = (0, BTreeMap::new());
        let mut over = std::collections::BTreeSet::new();
        for (_, token, from) in &ended {
            let own = of.entry(from.as_str()).or_default();
            if all >= UPLOADS_ENDED || *own >= UPLOADS_ENDED_OF_ONE {
                over.insert(token.as_str());
            } else {
                *own += 1;
                all += 1;
            }
        }
        ups.retain(|token, u| {
            let keep = if u.open() {
                let done = u.done.load(Ordering::Relaxed);
                if done != u.seen {
                    (u.seen, u.active) = (done, now);
                }
                now.saturating_duration_since(u.active) < u.idle()
            } else {
                !over.contains(token.as_str())
                    && now.saturating_duration_since(u.at) < Duration::from_secs(24 * 3600)
            };
            if !keep {
                self.remove_incoming(token);
            }
            keep
        });
    }

    pub(super) fn upload_state(&self, token: &str) -> Result<Value, String> {
        let ups = self.inbound.uploads.lock_ok();
        let u = ups.get(token).ok_or("no such upload")?;
        let mut v = json!({"state": u.state, "done": u.done.load(Ordering::Relaxed),
            "total": u.size, "item": u.item, "existing": u.existing, "error": u.error});
        // (An entry made or changed with the file: the entry, once in.)
        if let Some(e) = &u.entry {
            v["entry"] = e.clone();
        }
        Ok(v)
    }

    /// The incoming folder, made if missing; an error when it is a link to elsewhere (made by
    /// whoever may write beside the media: what comes in would be written there).
    pub(crate) fn incoming_dir(&self) -> io::Result<PathBuf> {
        let dir = self.dir.join(META_DIR).join(INCOMING_DIR);
        self.own_folder(&dir)?;
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Refused when `dir`, a folder in the library's own by its name, is a link out of it.
    pub(crate) fn own_folder(&self, dir: &Path) -> io::Result<()> {
        if idn_common::fsutil::stays_inside(&self.dir, dir) {
            return Ok(());
        }
        Err(led_out(dir))
    }

    pub(super) fn incoming(&self, token: &str) -> PathBuf {
        self.dir.join(META_DIR).join(INCOMING_DIR).join(token)
    }

    /// An upload's files in the incoming folder (whole, partial, its version) removed.
    pub(super) fn remove_incoming(&self, token: &str) {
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
    pub(super) fn upload_arrived(
        &self,
        token: &str,
        sha: &str,
    ) -> Result<(String, bool, Option<Value>), String> {
        let u = self
            .inbound
            .uploads
            .lock_ok()
            .get(token)
            .cloned()
            .ok_or("no such upload")?;
        // (Its disk gone since it was offered: not put into the empty folder.)
        self.may_change()?;
        let file = self.incoming(token);
        let sha = sha.to_ascii_lowercase();
        // (An item's new bytes, or an entry's content: in as that, or dropped.)
        if let Some(then) = &u.then {
            return crate::replace::arrived(self, then, &u.name, &u.folder, &file, &sha)
                .map(|(item, entry)| (item, false, entry));
        }
        let font = crate::filekinds::names_if_font(&index::kind_for(&u.name), &file);
        // (For a share: copied there first, with the index let go, under a hidden name. Every
        // request waited for a big file's whole copy.)
        let here = self.index.lock_ok().holding_sha(&sha).is_some();
        let staged = if here {
            None
        } else {
            self.staged_for(&u.folder, &file)?
        };
        let file = staged.as_ref().map_or(file, |s| s.0.clone());
        // Placed under the lock: two uploads of one name at once get "NAME (2)", not one
        // file over the other. (An indexed folder's write switch turned off since the
        // offer: refused.)
        let mut ix = self.index.lock_ok();
        if let Some(e) = ix.holding_sha(&sha).cloned() {
            ix.remove_file(&file);
            return Ok((e.id, true, None));
        }
        let (into, folder) = ix.folder_place(&u.folder)?;
        ix.make_folder(&into).map_err(|e| e.to_string())?;
        let to = ix
            .free_place_in(&into, &u.name)
            .map_err(|e| e.to_string())?;
        ix.move_file(&file, &to).map_err(|e| e.to_string())?;
        let rel = index::in_folder(&folder, &to);
        let e = ix.add(&rel, sha, font).map_err(|e| e.to_string())?;
        self.saved(&ix);
        Ok((e.id, false, None))
    }

    /// `file` moved beside its place in library folder `folder` when that is an indexed
    /// folder ([`crate::merge::beside`]); `None`: it needs no copy, being in the library's own.
    fn staged_for(&self, folder: &str, file: &Path) -> Result<Option<Staged>, String> {
        if !folder.trim_start_matches('/').starts_with('@') {
            return Ok(None);
        }
        let (into, _) = self.index.lock_ok().folder_place(folder)?;
        let made = self.index.lock_ok().make_folder(&into);
        made.map_err(|e| e.to_string())?;
        let staged = Staged(crate::merge::beside(&into.join("upload")));
        crate::merge::move_file_until(file, &staged.0, &self.work.stop)
            .map_err(|e| e.to_string())?;
        Ok(Some(staged))
    }

    /// An upload's file offered by `from` (`upload:<token>`): where it is received. None is
    /// taken while the library's disk is away.
    pub fn on_push(&self, from: &Peer, offer: &FileInfo) -> Option<Box<dyn FileSink>> {
        let token = offer.id.strip_prefix(UPLOAD_PREFIX)?;
        self.may_change().ok()?;
        let mut ups = self.inbound.uploads.lock_ok();
        let u = ups.get_mut(token)?;
        if u.from != from.fingerprint || u.size != offer.size || u.state == "done" {
            return None;
        }
        let path = self.incoming(token);
        self.incoming_dir().ok()?;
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
            stop: self.work.stop.clone(),
            dir: self.dir.clone(),
            unlooked: 0,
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
        if let Some(u) = self.inbound.uploads.lock_ok().get_mut(token) {
            u.pushes = u.pushes.saturating_sub(1);
            if let Err(e) = &result
                && (u.pushes > 0 || u.state == "done" || is_superseded(e))
            {
                return;
            }
        }
        let outcome = result
            .map_err(|e| (state_after(&e), e.to_string()))
            .and_then(|()| {
                self.upload_arrived(token, &offer.version)
                    .map_err(|e| ("failed", e))
            });
        match self.inbound.uploads.lock_ok().get_mut(token) {
            Some(u) => {
                u.active = Instant::now();
                match outcome {
                    Ok((id, existing, entry)) => {
                        (u.state, u.item, u.existing, u.entry) = ("done", Some(id), existing, entry)
                    }
                    Err((state, e)) => (u.state, u.error) = (state, e),
                }
            }
            // Ended meanwhile ([`UPLOAD_IDLE`]): what arrived isn't kept.
            None => self.remove_incoming(token),
        }
    }
}

/// A sink that counts what it writes (an upload's progress), for one push of the upload:
/// once a newer push began, it changes nothing more.
pub(super) struct Counting {
    pub(super) inner: PathSink,
    pub(super) done: Arc<AtomicU64>,
    /// The upload's newest push ([`Upload::latest`]), and this one's number.
    pub(super) latest: Arc<Mutex<u64>>,
    pub(super) push: u64,
    /// When a byte was last written ([`Upload::stirred`]).
    pub(super) stirred: Arc<Mutex<Instant>>,
    /// Set once the library closes: no more is taken (a cut).
    pub(super) stop: Arc<AtomicBool>,
    /// The library's folder, and the bytes written since the room on its disk was last
    /// looked at.
    pub(super) dir: PathBuf,
    pub(super) unlooked: u64,
}

impl Counting {
    pub(super) fn newest(&self) -> io::Result<()> {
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
        if self.stop.load(Ordering::Relaxed) {
            return Err(Code::NotRunning.io(LIBRARY_CLOSING));
        }
        // (Several uploads may have been taken that don't fit together: the disk is never
        // filled up.)
        self.unlooked += data.len() as u64;
        if self.unlooked >= ROOM_EVERY {
            self.unlooked = 0;
            let free = idn_open_protocol::diag::free_room(&self.dir);
            if free.is_some_and(|free| free < KEEP_FREE / 2) {
                return Err(own_side(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "no room left on the library's disk",
                )));
            }
        }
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
pub(super) struct OwnSide(io::Error);

impl std::fmt::Display for OwnSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for OwnSide {}

pub(super) fn own_side(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), OwnSide(e))
}

/// A push's error once a newer push of its upload began.
#[derive(Debug)]
pub(super) struct Superseded;

impl std::fmt::Display for Superseded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a newer push of this upload took over")
    }
}

impl std::error::Error for Superseded {}

pub(super) fn superseded() -> io::Error {
    io::Error::other(Superseded)
}

pub(super) fn is_superseded(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<Superseded>())
}

/// The [`Upload::state`] a push that ended with `e` leaves. `failed`: the library's own side
/// failed, the file isn't the one offered, or its machine refused it. `cut`: anything else,
/// as its bytes stopped coming (a connection lost, a stall, the uploading program gone): a
/// push again goes on after those that arrived.
pub(super) fn state_after(e: &io::Error) -> &'static str {
    let own = e.get_ref().is_some_and(|i| i.is::<OwnSide>());
    let final_kind = matches!(
        e.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
    );
    if own || final_kind { "failed" } else { "cut" }
}

/// The items the uploads `ups` still open bring new bytes for.
fn replaced_by(ups: &BTreeMap<String, Upload>) -> std::collections::BTreeSet<String> {
    ups.values()
        .filter(|u| u.open())
        .filter_map(|u| match &u.then {
            Some(crate::replace::Then::Replace { id, .. }) => Some(id.clone()),
            _ => None,
        })
        .collect()
}

impl LibraryServer {
    /// The items whose new bytes are coming in now (an upload replacing them, offered and
    /// not yet in or failed): never archived meanwhile ([`crate::archive`]).
    pub(crate) fn replacing(&self) -> std::collections::BTreeSet<String> {
        replaced_by(&self.inbound.uploads.lock_ok())
    }

    /// `then` done while no upload is taken or ends and no edit list is opened elsewhere or
    /// let go of, with what those say is in use ([`crate::archive::Busy`]): for a file about to
    /// be removed. `then` may take the index (these are taken before it everywhere), and asks
    /// nothing of a store.
    pub(crate) fn held_still<T>(&self, then: impl FnOnce(&crate::archive::Busy) -> T) -> T {
        let holds = self.inbound.holds.lock_ok();
        let uploads = self.inbound.uploads.lock_ok();
        then(&crate::archive::Busy {
            arriving: replaced_by(&uploads),
            edits: held_open(&holds),
        })
    }
}
