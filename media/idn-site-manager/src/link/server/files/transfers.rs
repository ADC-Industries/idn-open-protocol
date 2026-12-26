//! Uploads, offers and fetches over the link, and serving files to machines.

use super::*;
use crate::link::server::machine_limits::{Limit, OFFERS_ALL, OFFERS_EACH};

impl SiteManager {
    /// The files kept (uploads and machines' files), oldest first.
    pub fn files(&self) -> Vec<FileInfo> {
        self.0.files.folder.list()
    }

    /// The files machines offered that aren't here whole yet: their room is promised.
    pub fn files_waiting(&self) -> Vec<FileInfo> {
        let mut all: Vec<FileInfo> = self
            .0
            .files
            .pending_all()
            .into_iter()
            .map(|p| FileInfo {
                id: p.offer.id,
                name: lf::clean_name(&p.offer.name),
                size: p.offer.size,
                sha256: p.offer.sha256,
                from: Some(p.fp),
                time_ms: p.time_ms,
            })
            .collect();
        all.sort_by(|a, b| (a.time_ms, &a.id).cmp(&(b.time_ms, &b.id)));
        all
    }

    /// The offers of the machines `fps` (revoked) dropped, with what came of them: their room
    /// is free again. (The machines aren't told: nothing goes down to them any more.)
    pub(in crate::link::server) fn drop_offers_of(&self, fps: &[String]) {
        let st = &self.0.files;
        let gone: HashSet<&str> = fps.iter().map(String::as_str).collect();
        let _ups = st.uploads.lock_ok();
        for p in st.pending_all() {
            if !gone.contains(p.fp.as_str()) || !lf::valid_id(&p.offer.id) {
                continue;
            }
            let id = &p.offer.id;
            // (The offer first: a fetch under way finds it gone and keeps nothing.)
            if let Err(e) = std::fs::remove_file(st.offer_path(id))
                && e.kind() != io::ErrorKind::NotFound
            {
                self.log(&format!("files: {id}: a revoked machine's offer: {e}"));
            }
            let parts = [st.folder.part(id), st.folder.version_part(id)];
            for part in parts.into_iter().flatten() {
                let _ = std::fs::remove_file(part);
            }
            st.index.touched(id);
        }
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
        st.held_changed();
        let was = was?;
        // A machine's offer dropped before it was fetched: its copy may go too.
        if pending && let Some(p) = offer {
            self.tell_taken(&p.fp, id);
        }
        Ok(was || pending)
    }

    /// Tells machine `fp` its copy of file `id` may go (`idn.file.taken`, store and
    /// forward): the file is here whole, or its offer was dropped for good.
    pub(super) fn tell_taken(&self, fp: &str, id: &str) {
        let taken = Item::new(
            wire::OP_MESSAGE,
            lf::TAKEN,
            serde_json::to_vec(&serde_json::json!({ "id": id })).unwrap_or_default(),
        );
        if let Err(e) = self.send_down(fp, &taken) {
            self.log(&format!(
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
    /// and fetched in the background. The item's status: refused for good when it can never
    /// be taken here (too large, an id that isn't the machine's); [`wire::ST_LATER`] while
    /// there is no room for it, which the machine offers again.
    pub(in crate::link::server) async fn file_offered(&self, fp: &str, it: &Item) -> u8 {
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
    pub(super) fn keep_offer(&self, fp: &str, it: &Item) -> (u8, bool) {
        let st = &self.0.files;
        let Ok(mut o) = serde_json::from_slice::<Offer>(&it.payload) else {
            return (wire::ST_REFUSED, false);
        };
        // (As it is kept once here: the offer's own record is no larger than its name.)
        o.name = lf::clean_name(&o.name);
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
        // Never here: too large. (Said to be so, whatever room there is.)
        if o.size > st.max {
            self.log(&format!(
                "site manager: {m}'s file {} ({} bytes) refused: over IDN_FILE_MAX_GB",
                o.name, o.size
            ));
            return (wire::ST_REFUSED, false);
        }
        // One machine's files and promises: so many, and so much of the store, so that
        // others' still find room. (One machine promised the whole store away and sent
        // nothing.) Past them, and with the store full, not now: the machine keeps the file.
        let all = st.pending_all();
        let count = all.iter().filter(|p| p.fp == fp).count();
        let awake = all.iter().filter(|p| !p.asleep).count();
        let why = if count >= OFFERS_EACH || awake >= OFFERS_ALL {
            Some("too many files offered are waiting already")
        } else if st.over_share(fp, o.size, &all) {
            Some("over the machine's share of the file store (IDN_FILES_MACHINE_SHARE)")
        } else {
            None
        };
        if let Some(why) = why {
            drop(ups);
            self.limit_hit(fp, Limit::Files);
            self.say_no_room(&m, &o, why);
            return (wire::ST_LATER, false);
        }
        // Its room reserved until the offer is kept (from then on it counts as promised).
        let Some(hold) = st.budget.hold(o.size) else {
            self.say_no_room(&m, &o, "the file store is full (IDN_FILES_MAX_GB)");
            return (wire::ST_LATER, false);
        };
        let p = Pending {
            fp: fp.to_owned(),
            item: it.id_hex(),
            time_ms: it.time_ms,
            offer: o,
            asleep: false,
        };
        // (Counted as promised from the next ask on, before its room is let go.)
        let saved = st.keep_pending(&p);
        drop(hold);
        drop(ups);
        if saved.is_err() {
            return (wire::ST_ERROR, false);
        }
        (wire::ST_OK, true)
    }

    /// A machine's file there is no room for now, in the log: at most once a minute.
    fn say_no_room(&self, machine: &str, o: &Offer, why: &str) {
        static SAID: Mutex<idn_open_protocol::log::Throttle> = Mutex::new(
            idn_open_protocol::log::Throttle::new(Duration::from_secs(60)),
        );
        SAID.lock_ok().log(
            &named_line(
                self.0.cfg.log_name.as_deref(),
                &format!(
                    "site manager: {machine}'s file {} ({} bytes) not taken now: {why}; tried again later",
                    o.name, o.size
                ),
            ),
            "files not taken now",
        );
    }

    /// The room kept for the files of machines long away let go ([`PROMISE_KEPT`]). Blocking.
    pub(in crate::link::server) fn files_let_sleep(&self) {
        let online: HashSet<String> = self.0.online.lock_ok().keys().cloned().collect();
        let n = (self.0.files).let_sleep(SystemTime::now(), |fp| online.contains(fp));
        if n > 0 {
            self.log(&format!(
                "site manager: {n} file(s) offered by machines away for {} days: no room is kept for them until their machines are back",
                PROMISE_KEPT.as_secs() / 86_400
            ));
        }
    }

    /// Fetches machine `fp`'s offers again while `link` lasts (they also start when an
    /// offer comes).
    pub(in crate::link::server) async fn follow_files(self, fp: String, link: Link) {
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
    pub(super) fn start_fetches(&self, fp: &str) {
        let st = &self.0.files;
        for p in st.pending_from(fp) {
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
    pub(super) fn fetch_ended(&self, p: &Pending, r: io::Result<Option<u64>>) {
        let name = self.machine(&p.fp).map(|m| m.name).unwrap_or_default();
        match r {
            Ok(None) => {}
            Ok(Some(size)) => self.log(&format!(
                "site manager: {name}'s file {} ({size} bytes) received",
                p.offer.name
            )),
            // For good: the machine no longer has it, refused it, or it can't be taken
            // here. Not on a failure here (the disk, the folder's permissions), though of
            // the same kind: dropped, the machine deleted the only copy.
            Err(e) if lf::is_final_answer(&e) => {
                self.log(&format!(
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
                    &named_line(
                        self.0.cfg.log_name.as_deref(),
                        &format!(
                            "site manager: {name}'s file {} not fetched yet: {e} (tried again)",
                            p.offer.name
                        ),
                    ),
                    "file fetch failures",
                );
            }
        }
    }

    /// One offer fetched (while the machine is online), kept, and its file event stored
    /// for the application; the file's size once done, `None` when the machine is offline.
    pub(super) async fn fetch_one(&self, p: &Pending) -> io::Result<Option<u64>> {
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
                // file came back and its event reached the application.
                if !st.offer_path(id).exists() {
                    return Ok(None);
                }
                // (One asleep: once there is room for it again.)
                if p.asleep {
                    let (me, id2) = (self.clone(), id.clone());
                    let woken = tokio::task::spawn_blocking(move || me.0.files.wake(&id2)).await;
                    if !woken.map_err(io::Error::other)?? {
                        let m = self.machine(&p.fp).map(|m| m.name).unwrap_or_default();
                        self.say_no_room(&m, &p.offer, "its room was let go meanwhile");
                        return Ok(None);
                    }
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
                // Where it goes on from; started again from 0 if the file changed.
                let held = std::fs::metadata(&part).map_or(0, |m| m.len());
                if held > 0 {
                    let name = self.machine(&p.fp).map(|m| m.name).unwrap_or_default();
                    self.log(&format!(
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
                st.held_changed();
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
    pub(in crate::link::server) async fn serve_file(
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
            let _ = wire::write_refusal(
                &mut send,
                wire::ST_ERROR,
                idn_common::code::Code::Busy.why("busy: too many fetches"),
            )
            .await;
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
                self.log(&format!("site manager: {name} took a file whole"));
            }
            Ok(false) => {}
            Err(e) => self.log(&format!(
                "site manager: a file fetch by {}: {e}",
                &fp[..fp.len().min(8)]
            )),
        }
    }
}
