//! The catalog and the items: listing, reading and changing them, the folders and the trash.

use super::*;
use crate::index::Marks;
use crate::index::reach::Answer;
use std::collections::BTreeSet;

/// Index `ix`'s entry `e` as the catalog lists it: its title and tags, what IDN Data
/// found of it (`meta`, by id) and the prober's facts where IDN Data hasn't them.
pub(crate) fn entry_item(
    ix: &Index,
    e: &Entry,
    meta: &BTreeMap<String, Value>,
    facts: &BTreeMap<String, (u64, u64, Value)>,
) -> Option<crate::Item> {
    let name = e.path.rsplit('/').next()?;
    let mut it = crate::Item {
        id: e.id.clone(),
        path: e.path.clone(),
        sha256: e.sha256.clone(),
        kind: e.kind.clone(),
        attached_to: e.attached_to.clone(),
        role: e.role.clone(),
        attachments: ix
            .attachments_of(&e.id)
            .into_iter()
            .map(|(id, role)| crate::Attachment { id, role })
            .collect(),
        data: e
            .data
            .keys()
            .filter_map(|h| Some((h.clone(), e.data_of(h)?)))
            .collect(),
        rev: e.rev,
        aliases: ix.aliases_of(&e.id),
        font: e.font.clone(),
        // (A recording's folder name has no ending to leave off.)
        title: if e.title.is_empty() && e.kind == crate::recording::KIND {
            name.to_owned()
        } else if e.title.is_empty() {
            name.rsplit_once('.').map_or(name, |(s, _)| s).to_owned()
        } else {
            e.title.clone()
        },
        folder: e.path.rsplit_once('/').map_or("", |(f, _)| f).to_owned(),
        size: e.size,
        modified: e.mtime,
        used: e.used,
        local_only: e.local_only(),
        growing: ix.growing.contains(&e.path),
        tags: e.tags.clone(),
        archived: e.archived.is_some(),
        archived_at: e.archived.as_ref().map_or(0, |a| a.at),
        cloud: crate::Cloud {
            state: e.cloud_state().to_owned(),
            verified: e.cloud_verified().map(str::to_owned),
            ..Default::default()
        },
        pinned: e.pinned,
        protected: e.protected.clone(),
        ..Default::default()
    };
    crate::apply_meta(&mut it, meta.get(&e.id).unwrap_or(&Value::Null));
    if let Some((size, mtime, f)) = facts.get(&e.id) {
        // (A preview copy and a thumbnail made here, for this very file:
        // [`LibraryServer::make_previews`], [`LibraryServer::make_thumbnails`].)
        if (*size, *mtime) == (e.size, e.mtime) {
            if it.proxy.is_none() {
                it.proxy = crate::Proxy::from_json(&f["proxy"]);
            }
            it.thumb = it.thumb || f["thumb"] == true;
        }
        it.duration = it.duration.or(f["duration"].as_f64());
        it.width = it.width.or(f["width"].as_u64().map(|x| x as u32));
        it.height = it.height.or(f["height"].as_u64().map(|x| x as u32));
        it.codec = it.codec.clone().or(f["codec"].as_str().map(str::to_owned));
        it.alpha = it.alpha.or(f["alpha"].as_bool());
        it.audio_tracks = it
            .audio_tracks
            .or(f["audio_tracks"].as_u64().map(|x| x as u32));
        if it.sound_tracks.is_empty() {
            it.sound_tracks = crate::SoundTrack::of_facts(f);
        }
    }
    // A copy being made: the bytes made so far (by IDN Data or here alike).
    if let Some(p) = it.proxy.as_mut()
        && p.state == "making"
        && p.size.is_none()
    {
        p.size = [
            meta.get(&e.id).map(|m| &m["proxy"]),
            facts.get(&e.id).map(|(_, _, f)| &f["proxy"]),
        ]
        .into_iter()
        .flatten()
        .find_map(|v| crate::proxy::making_size(&ix.dir, v));
    }
    // A recording's facts, read from its folder (again only once it changed); an archived
    // one's as they were when its tracks went to the bucket.
    // (One a restore is still bringing back whole has no folder to read.)
    if e.kind == crate::recording::KIND && ix.items.contains_key(&e.id) {
        let r = match e.archived.as_ref().filter(|a| !a.facts.is_null()) {
            Some(a) => {
                let mut r = a.facts.clone();
                r["growing"] = json!(false);
                Some(r)
            }
            None => ix
                .full(&e.path)
                .map(|dir| crate::recording::listing(&dir, e.size, e.mtime)),
        };
        if let Some(r) = r {
            it.duration = r["seconds"].as_f64();
            it.recording = Some(r);
        }
    }
    Some(it)
}

/// A request's `tags` (strings only).
pub(super) fn tags_of(v: &Value) -> Vec<String> {
    v["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_owned))
        .collect()
}

/// The catalog of index `ix` for the machine named `name`: the items `listed` says.
pub(super) fn catalog_of(
    ix: &Index,
    name: String,
    meta: &BTreeMap<String, Value>,
    facts: &BTreeMap<String, (u64, u64, Value)>,
    listed: &dyn Fn(&Entry) -> bool,
) -> Catalog {
    Catalog {
        version: ix.seq(),
        name,
        folders: ix.folders().to_vec(),
        items: ix
            .items()
            .filter(|e| listed(e))
            .filter_map(|e| entry_item(ix, e, meta, facts))
            .collect(),
    }
}

/// The catalog of the library at `dir` as its index file has it, read by a program on
/// the library's machine beside the program that keeps it (IDN Data beside the IDN Node:
/// ask it to look at the folder first, [`LibraryServer::local`]'s `rescan`). Its folders
/// as they are now; an error when the index can't be read.
pub fn read_catalog(dir: &Path, name: &str) -> io::Result<Catalog> {
    let ix = Index::load(dir)?;
    let folders = index::look(dir, ix.roots())
        .map(|l| l.folders().to_vec())
        .unwrap_or_default();
    let mut c = catalog_of(
        &ix,
        name.to_owned(),
        &crate::read_meta(dir),
        &load_facts(dir),
        &|_| true,
    );
    c.folders = folders;
    // (Not in the index file: as it is on the disk now.)
    for it in c.items.iter_mut().filter(|it| it.recording.is_none()) {
        it.growing = crate::recording::path_growing(dir, &it.path);
    }
    Ok(c)
}

impl LibraryServer {
    /// The catalog: every item with its lasting id, path and SHA-256 (none until worked
    /// out), title and tags, and what IDN Data found of it (duration, size in pixels,
    /// codec, thumbnail).
    pub fn catalog(&self) -> Catalog {
        // (Files copied in by hand since the last look: listed at once.)
        self.rescan();
        self.catalog_as_known(false)
    }

    /// [`catalog`](Self::catalog) for another machine: a look that has just ended is good
    /// enough for it where a look takes long ([`Looks::look`]). (Every machine that follows
    /// a library asks for it at the same times, and each had the whole folder looked at.)
    pub(super) fn catalog_for_a_machine(&self) -> Catalog {
        self.looks.look(true, || self.look_now());
        self.catalog_as_known(false)
    }

    /// The catalog as of the last look at the folder; `coming`: only the items a restore is
    /// still bringing back.
    pub(super) fn catalog_as_known(&self, coming: bool) -> Catalog {
        let name = self.name.lock_ok().clone();
        let meta = self.meta();
        let mut c = {
            let facts = self.known.facts.lock_ok();
            let ix = self.index.lock_ok();
            // (From the index and the look it just took: the folder isn't walked again.)
            let listed = |e: &Entry| !coming || self.coming_state(&e.id).is_some();
            let mut c = catalog_of(&ix, name, &meta, &facts, &listed);
            self.list_coming(&ix, &mut c, &meta, &facts);
            c
        };
        self.annotate_transcripts(&mut c.items);
        self.annotate_cloud(&mut c.items);
        c
    }

    /// Item `id` as the catalog lists it (without a look at the folder or a whole
    /// catalog made).
    pub fn item(&self, id: &str) -> Option<crate::Item> {
        let meta = self.meta();
        let mut it = {
            let facts = self.known.facts.lock_ok();
            let ix = self.index.lock_ok();
            match ix.get(id) {
                Some(e) => {
                    let mut it = entry_item(&ix, e, &meta, &facts)?;
                    it.coming = self.coming_state(&e.id);
                    it
                }
                None => self.coming_item(&ix, id, &meta, &facts)?,
            }
        };
        self.annotate_transcripts(std::slice::from_mut(&mut it));
        self.annotate_cloud(std::slice::from_mut(&mut it));
        Some(it)
    }

    /// IDN Data's facts ([`crate::read_meta`]): as last read while their file is the same.
    pub(crate) fn meta(&self) -> Arc<BTreeMap<String, Value>> {
        // (Stamped before it is read: a file replaced meanwhile is only read again.)
        let now = stamp(&self.dir.join(META_DIR).join(META_FILE));
        if let Some((at, m)) = &*self.known.meta.lock_ok()
            && *at == now
        {
            return m.clone();
        }
        let m = Arc::new(crate::read_meta(&self.dir));
        // (A file there but read as empty, maybe unreadable a moment: not kept.)
        if now.is_none() || !m.is_empty() {
            *self.known.meta.lock_ok() = Some((now, m.clone()));
        }
        m
    }

    /// The prober's facts of items gone for good (removed, or out of the trash) dropped,
    /// in `facts.json` too at its next write (kept for ever), with the preview copies and
    /// thumbnails made here of them.
    pub(super) fn drop_stale_facts(&self) {
        // (The facts locked before the index, as everywhere.)
        let mut facts = self.known.facts.lock_ok();
        let ix = self.index.lock_ok();
        let before = facts.len();
        facts.retain(|id, (_, _, f)| {
            let keep = ix.known(id);
            if !keep {
                forget_made_here(&self.dir, id, f);
            }
            keep
        });
        if facts.len() != before {
            self.work.facts_changed();
        }
    }

    /// Item `id`'s file, if it is in the library now. Its file is looked for on disk at
    /// each call: `None` as soon as the file is gone, before the library's next look
    /// (every [`RESCAN_EVERY`]) tells `removed` on [`changes`](Self::changes), and the
    /// file again once it is back; the item's id stays meanwhile. `None` for a recording
    /// still being written ([`growing`](Self::growing)).
    pub fn path_of(&self, id: &str) -> Option<PathBuf> {
        let (p, growing) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id)?;
            (ix.full(&e.path)?, ix.growing_look(e))
        };
        // (Looked at with the index let go: a share that hangs held up every request.)
        (p.is_file() && !growing.now()).then_some(p)
    }

    /// Whether item `id` is a recording still being written, looked at now.
    pub fn growing(&self, id: &str) -> bool {
        let look = {
            let ix = self.index.lock_ok();
            ix.get(id).map(|e| ix.growing_look(e))
        };
        look.is_some_and(|l| l.now())
    }

    /// Where item `id`'s file is on this machine, for a program here that plays it from
    /// there: `{"id", "path", "file"}` (its own id, its library path, the full path with
    /// links followed). Refused with [`NO_SUCH_ITEM`], with [`crate::ARCHIVED`] while its
    /// bytes are in the bucket, with [`COMING`] while a restore still owes them, with
    /// [`crate::recording::GROWING`] while its recorder still writes it, and when
    /// its file is away, a recording's folder or, through a link, outside the library's
    /// folder and its indexed one.
    pub(super) fn file_answer(&self, id: &str) -> Result<Value, String> {
        // (About to be opened by whoever asks; for longer it takes a hold.)
        self.note_item_read(id);
        let found = {
            let ix = self.index.lock_ok();
            ix.get(id).map(|e| {
                let root = e.path.strip_prefix('@').and_then(|p| p.split_once('/'));
                let inside = match root {
                    Some((name, _)) => ix.roots().get(name).map(|r| r.path.clone()),
                    None => Some(self.dir.clone()),
                };
                let file = ix.full(&e.path).zip(inside);
                (e.id.clone(), e.path.clone(), file, e.archived.is_some())
            })
        };
        let Some((own, path, file, archived)) = found else {
            return Err(self.not_here(id));
        };
        if archived {
            return Err(crate::archive::archived_refusal());
        }
        if crate::recording::path_growing(&self.dir, &path) {
            return Err(crate::recording::GROWING.to_owned());
        }
        // (Looked for with the index let go: an indexed share may be slow to answer.)
        let file =
            file.and_then(|(f, inside)| idn_common::fsutil::file_inside(&[inside], &f, None));
        match file {
            Some(f) => Ok(json!({"id": own, "path": path, "file": f.to_string_lossy()})),
            None if self.coming_state(&own).is_some() => Err(COMING.to_owned()),
            None => Err("its file isn't in the library's folder now".to_owned()),
        }
    }

    /// The SHA-256 the index has for the file behind a channel file id (`lib:<id>`).
    pub(crate) fn version_of(&self, id: &str) -> Option<String> {
        let ix = self.index.lock_ok();
        ix.get(id.strip_prefix(FILE_PREFIX)?)?.sha256.clone()
    }

    /// Item `id`'s path in the library ("Sunday/Welcome.mp4").
    pub fn rel_path(&self, id: &str) -> Option<String> {
        self.index.lock_ok().get(id).map(|e| e.path.clone())
    }

    /// The id of the item at library path `path` ("Sunday/Welcome.mp4").
    pub fn id_of(&self, path: &str) -> Option<String> {
        self.index.lock_ok().by_path(path).map(|e| e.id.clone())
    }

    /// The SHA-256 the index has of the file at `at` (a full path in the library's folder), if
    /// it was read from that file and the file is still of the size and time it had then.
    /// `None` for any other: one taken over with an item that moved or came from a copy says
    /// nothing of the file.
    pub fn sha256_read(&self, at: &Path, size: u64, modified: u64) -> Option<String> {
        let parts: Option<Vec<&str>> = at
            .strip_prefix(self.dir())
            .ok()?
            .iter()
            .map(|p| p.to_str())
            .collect();
        let index = self.index.lock_ok();
        let e = index.by_path(&parts?.join("/"))?;
        let read = e.sha_here && !e.unsettled && e.archived.is_none();
        (read && (e.size, e.mtime) == (size, modified))
            .then(|| e.sha256.clone())
            .flatten()
    }

    /// As [`id_of`](Self::id_of), and for a file that is in the library's folder but not
    /// yet in its index (put there since the last look), after a look now. Nothing is
    /// looked at for a path with no file.
    pub fn id_at(&self, path: &str) -> Option<String> {
        if let Some(id) = self.id_of(path) {
            return Some(id);
        }
        // (A path leading out of the library never has it looked at.)
        let inside = !path.split('/').any(|c| c == ".." || c.is_empty());
        let file = self.index.lock_ok().full(path);
        let there = inside && file.is_some_and(|p| p.is_file());
        if !there {
            return None;
        }
        self.rescan();
        self.id_of(path)
    }

    /// Changes after place `since`, waiting up to `wait` for one: (changes, next place,
    /// whether some were no longer kept).
    pub fn changes(&self, since: u64, wait: Duration) -> (Vec<index::Change>, u64, bool) {
        let end = Instant::now() + wait.min(CHANGES_WAIT);
        let mut ix = self.index.lock_ok();
        // (A place past the newest is answered at once: `missed`.)
        while ix.seq() == since {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || self.work.stop.load(Ordering::Relaxed) {
                break;
            }
            ix = self
                .changed
                .wait_timeout(ix, left.min(Duration::from_secs(1)))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        ix.changes(since)
    }

    /// The library's size, the disk's free and total bytes, and its settings; while it
    /// makes its thumbnails here ([`make_thumbnails`](Self::make_thumbnails)),
    /// `"thumbnails": {"made_here": true, "error"?, "code"?}` (`error`: why none can be
    /// made; `code`: `no_media_worker`). While its folder is out of reach `"away"`, and while its index can't be written `"unsaved"`: why.
    pub fn space(&self) -> Value {
        let (free, total) = idn_open_protocol::diag::free_space(&self.dir).unwrap_or((0, 0));
        let ix = self.index.lock_ok();
        let mut v = json!({"library_bytes": ix.bytes(), "free_bytes": free, "total_bytes": total,
            "items": ix.items().count(), "trash": ix.trash().len(),
            "trash_days": ix.trash_days(), "keep_free": KEEP_FREE,
            "previews": self.previews_json(&ix),
            "backup_switcher_recordings": ix.backup_switcher_recordings()});
        v["archive"] = self.archive_status_of(&ix);
        if let Some(r) = self.thumbnail_maker() {
            let mut t = json!({"made_here": true});
            if let Err(e) = r {
                t["error"] = json!(e);
            }
            v["thumbnails"] = idn_common::code::with_code(t);
        }
        drop(ix);
        self.with_trouble(v)
    }

    /// Whether `size` more bytes fit (leaving [`KEEP_FREE`]).
    pub(crate) fn fits(&self, size: u64) -> Result<(), String> {
        let free = idn_open_protocol::diag::free_room(&self.dir).unwrap_or(u64::MAX);
        self.fits_in(free, None, size)
    }

    /// Whether `size` more bytes, of the machine with fingerprint `from`, fit in `free`
    /// bytes (leaving [`KEEP_FREE`]). What others announced and haven't sent keeps no
    /// machine from its own part ([`ROOM_OF_ONE`]).
    pub(super) fn fits_in(&self, free: u64, from: Option<&str>, size: u64) -> Result<(), String> {
        // (Uploads already taken and still to come count: each alone would fit.)
        let (mut coming, mut own) = (0u64, 0u64);
        for u in self.inbound.uploads.lock_ok().values().filter(|u| u.open()) {
            let rest = u.size.saturating_sub(u.done.load(Ordering::Relaxed));
            coming = coming.saturating_add(rest);
            if from == Some(u.from.as_str()) {
                own = own.saturating_add(rest);
            }
        }
        if from.is_some()
            && own.saturating_add(size) <= free.saturating_sub(KEEP_FREE) / ROOM_OF_ONE
        {
            return Ok(());
        }
        let size = size.saturating_add(coming);
        if free < size.saturating_add(KEEP_FREE) {
            return Err(format!(
                "no room: {} MB free on the library's disk, {} MB needed (and {} GB kept free)",
                free / 1_000_000,
                size / 1_000_000,
                KEEP_FREE / 1_000_000_000
            ));
        }
        Ok(())
    }

    /// A file on the library's machine taken into the library (a host's media moved over,
    /// imported shows): copied (or moved) into `folder` under its name ("NAME (2)" when
    /// taken), its SHA-256 kept. One already there with the same SHA-256: that item, and
    /// nothing copied or moved (known by its path being another than asked). Only into the
    /// library's own folder, not into an indexed one (`@NAME/…`: an upload goes there).
    /// Refused while the library's disk is away; given up when the library closes meanwhile.
    pub fn import(&self, path: &Path, folder: &str, copy: bool) -> io::Result<Entry> {
        use idn_common::err::invalid_input as bad;
        self.may_change().map_err(|e| Code::Busy.io(e))?;
        let name = safe_file_name(&path.file_name().unwrap_or_default().to_string_lossy())
            .ok_or_else(|| bad("not a file name the library takes"))?;
        let folder = safe_folder(folder).ok_or_else(|| bad(FOLDER_RULE))?;
        let sha =
            index::sha256_of_until(path, 0, &self.work.stop).map_err(|e| self.or_closing(e))?;
        if let Some(e) = self.index.lock_ok().holding_sha(&sha).cloned() {
            return Ok(e);
        }
        let size = std::fs::metadata(path)?.len();
        self.fits(size).map_err(|e| Code::NoRoom.io(e))?;
        let into = self.dir.join(&folder);
        self.own_folder(&into)?;
        std::fs::create_dir_all(&into)?;
        // Moved on the library's own disk: straight to its place, chosen under the lock (two
        // files of one name at once: "NAME (2)", not one over the other). (It went by the
        // incoming folder, which the next open empties: a stop between lost it.)
        if !copy {
            let mut ix = self.index.lock_ok();
            if let Some(e) = ix.holding_sha(&sha).cloned() {
                return Ok(e);
            }
            let to = index::free_place(&into, &name);
            if std::fs::rename(path, &to).is_ok() {
                let font = crate::filekinds::names_if_font(&index::kind_for(&name), &to);
                let rel = index::rel(&self.dir, &to).ok_or_else(|| bad("outside the library"))?;
                return match ix.add(&rel, sha, font) {
                    Ok(e) => {
                        self.saved(&ix);
                        Ok(e)
                    }
                    Err(e) => {
                        let _ = std::fs::rename(&to, path);
                        Err(e)
                    }
                };
            }
        }
        // Copied (kept, or from another disk) into the incoming folder first, outside the
        // lock; put in its place under it.
        let tmp = self.incoming_dir()?.join(format!(
            "import-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        crate::merge::copy_until(path, &tmp, &self.work.stop)?;
        let font = crate::filekinds::names_if_font(&index::kind_for(&name), &tmp);
        let mut ix = self.index.lock_ok();
        let to = index::free_place(&into, &name);
        if let Err(e) = std::fs::rename(&tmp, &to) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        // A move across disks: the original goes once the copy is in its place.
        if !copy {
            let _ = idn_common::fsutil::sync_dir(&into);
            let _ = std::fs::remove_file(path);
        }
        let rel = index::rel(&self.dir, &to).ok_or_else(|| bad("outside the library"))?;
        let e = ix.add(&rel, sha, font)?;
        self.saved(&ix);
        Ok(e)
    }

    /// Deletes item `id` (`by`: who, for the trash): refused while held in use, unless
    /// `confirm` types back its name or id. The holders overridden.
    pub fn delete(&self, id: &str, by: &str, confirm: Option<&str>) -> Result<Vec<String>, String> {
        self.delete_rev(id, by, confirm, crate::merge::Rev::default())
    }

    /// [`delete`](Self::delete) made against revision `seen` of the item: refused with
    /// [`index::changed_elsewhere`] when it changed since (unless `seen` overwrites).
    pub fn delete_rev(
        &self,
        id: &str,
        by: &str,
        confirm: Option<&str>,
        seen: crate::merge::Rev,
    ) -> Result<Vec<String>, String> {
        self.may_change()?;
        self.items_there(&[id])?;
        let copies = self.copied(|ix| ix.to_delete(id, confirm, seen));
        // (The facts before the index, as everywhere: for the refusal's item.)
        let held = seen
            .checks()
            .then(|| (self.meta(), self.known.facts.lock_ok()));
        let mut ix = self.index.lock_ok();
        if let Some((meta, facts)) = &held {
            crate::merge::check_rev(&ix, id, seen, meta, facts)?;
        }
        let r = ix.with_copies(copies, |ix| match confirm {
            Some(c) => ix.delete_in_use(id, by, c),
            None => ix.delete(id, by).map(|()| Vec::new()),
        });
        if r.is_ok() {
            self.saved(&ix);
        }
        r
    }

    /// Gives item `id` a title (empty: its file's name) and tags. The item now.
    pub fn set_info(&self, id: &str, title: &str, tags: &[String]) -> Result<crate::Item, String> {
        self.set_info_rev(id, title, tags, crate::merge::Rev::default())
    }

    /// [`set_info`](Self::set_info) made against revision `seen` of the item: refused with
    /// [`index::changed_elsewhere`] when it changed since (unless `seen` overwrites: what
    /// it replaces is kept then, [`LibraryServer::replaced`]).
    pub fn set_info_rev(
        &self,
        id: &str,
        title: &str,
        tags: &[String],
        seen: crate::merge::Rev,
    ) -> Result<crate::Item, String> {
        self.set_info_by(id, title, tags, seen, "")
    }

    /// [`set_info_rev`](Self::set_info_rev) by `by` (as a version it replaces says).
    pub(crate) fn set_info_by(
        &self,
        id: &str,
        title: &str,
        tags: &[String],
        seen: crate::merge::Rev,
        by: &str,
    ) -> Result<crate::Item, String> {
        self.may_change()?;
        self.items_there(&[id])?;
        {
            let held = seen
                .checks()
                .then(|| (self.meta(), self.known.facts.lock_ok()));
            let mut ix = self.index.lock_ok();
            if let Some((meta, facts)) = &held {
                crate::merge::check_rev(&ix, id, seen, meta, facts)?;
            }
            let kept = ix.keep_overwritten(id, seen, by);
            let r = ix.set_info(id, title, tags);
            ix.settle_kept(kept);
            r?;
            self.saved(&ix);
        }
        self.item(id).ok_or_else(|| "no such item".into())
    }

    /// Moves item `id` into `folder` ("" the top), its id kept: refused while held in use
    /// unless `confirm` types back its name or id. Its entry now.
    pub fn move_item(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
    ) -> Result<Entry, String> {
        self.move_item_rev(id, folder, confirm, crate::merge::Rev::default())
    }

    /// [`move_item`](Self::move_item) made against revision `seen` of the item: refused
    /// with [`index::changed_elsewhere`] when it changed since (unless `seen` overwrites:
    /// what it replaces is kept then, [`LibraryServer::replaced`]).
    pub fn move_item_rev(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
        seen: crate::merge::Rev,
    ) -> Result<Entry, String> {
        self.move_item_by(id, folder, confirm, seen, "")
    }

    /// [`move_item_rev`](Self::move_item_rev) by `by` (as a version it replaces says).
    pub(crate) fn move_item_by(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
        seen: crate::merge::Rev,
        by: &str,
    ) -> Result<Entry, String> {
        self.may_change()?;
        self.items_there(&[id])?;
        let copies = self.copied(|ix| ix.to_move(id, folder, confirm, seen));
        let held = seen
            .checks()
            .then(|| (self.meta(), self.known.facts.lock_ok()));
        let mut ix = self.index.lock_ok();
        if let Some((meta, facts)) = &held {
            crate::merge::check_rev(&ix, id, seen, meta, facts)?;
        }
        let kept = ix.keep_overwritten(id, seen, by);
        let r = ix.with_copies(copies, |ix| ix.move_to(id, folder, confirm));
        ix.settle_kept(kept);
        let e = r?;
        self.saved(&ix);
        Ok(e)
    }

    /// The items `holder` holds in use, by id (read only).
    pub fn marked(&self, holder: &str) -> Vec<String> {
        self.index.lock_ok().marked_by(holder)
    }

    /// The marks of `holder` changed (`set` replaces all of them). Refused when that marks an
    /// item of an indexed folder out of reach, or lets one go; those there already may be
    /// named again. Ids no item has are passed over, the others marked: [`Marks::unknown`]
    /// says which. (Only the count was answered, as if they had been marked.)
    pub fn marks(&self, holder: &str, how: &str, ids: &[String]) -> Result<Marks, String> {
        if holder.trim().is_empty() || holder.len() > crate::index::MAX_HOLDER_NAME {
            return Err(format!(
                "holder: a name of up to {} characters",
                crate::index::MAX_HOLDER_NAME
            ));
        }
        self.may_change()?;
        let changed: Vec<String> = {
            let ix = self.index.lock_ok();
            let held: BTreeSet<String> = ix.marked_by(holder.trim()).into_iter().collect();
            let given: BTreeSet<String> = ids.iter().map(|id| ix.resolve(id).to_owned()).collect();
            match how {
                "set" => held.symmetric_difference(&given).cloned().collect(),
                "add" => given.difference(&held).cloned().collect(),
                _ => given.intersection(&held).cloned().collect(),
            }
        };
        let changed: Vec<&str> = changed.iter().map(String::as_str).collect();
        self.items_there(&changed)?;
        let mut ix = self.index.lock_ok();
        let unknown = ix.unknown_marks(holder.trim(), how, ids);
        let count = ix.mark(holder.trim(), how, ids)?;
        self.saved(&ix);
        Ok(Marks { count, unknown })
    }

    /// Indexes the folder `path` (a NAS share) in place as `name` (read-only; its items
    /// `@NAME/…`), looked at at once.
    ///
    /// For the program that has the library: any folder it may read. A request over the site
    /// goes through [`add_root_asked`](Self::add_root_asked).
    pub fn add_root(&self, name: &str, path: &Path) -> Result<(), String> {
        self.may_change()?;
        // (Asked with the index let go: one that hangs is refused, not waited for with it.)
        let root = index::Root {
            path: path.to_owned(),
            ..Default::default()
        };
        let silent = || format!("{}: {}", path.display(), index::reach::NO_ANSWER);
        let answers = index::reach::ask(&BTreeMap::from([(name.to_owned(), root)]));
        if answers.values().any(|a| *a == Answer::Silent) {
            return Err(silent());
        }
        let p = path.to_owned();
        let found = index::reach::within(path, move |_| index::reach::folder_at(&p));
        let found = found.ok_or_else(silent)?;
        let mut ix = self.index.lock_ok();
        ix.add_root_seen(name, path, found)?;
        ix.rescan();
        self.saved(&ix);
        Ok(())
    }

    /// [`add_root`](Self::add_root) asked for by an administrator of the site, who is not one
    /// of this machine: not the system's folders, those programs keep their own files in, nor
    /// one kept out ([`set_kept_out`](Self::set_kept_out)). (Its files are served to the whole
    /// site, and with its write switch on new ones are put there with this program's rights.)
    pub(super) fn add_root_asked(&self, name: &str, path: &Path) -> Result<(), String> {
        self.may_index(path)?;
        self.add_root(name, path)
    }

    /// Whether an administrator of the site may have the folder `path` indexed, or opened for
    /// writing.
    pub(super) fn may_index(&self, path: &Path) -> Result<(), String> {
        use idn_common::offlimits::{OffLimits, of_programs, off_limits};
        let why = if idn_common::fsutil::on_network(path) {
            // (A share is what indexed folders are for; a machine's hidden ones, `C$`, are the
            // whole of its disks, this machine's too.)
            let hidden = path.components().next().is_some_and(|c| {
                let c = c.as_os_str().to_string_lossy();
                c.trim_end_matches('\\').ends_with('$') || c.starts_with(r"\\.\")
            });
            hidden.then_some("a hidden share or a device")
        } else {
            match off_limits(path, &self.kept_out.lock_ok()) {
                Some(OffLimits::KeptOut) => Some("this program's own folder, or one around it"),
                Some(OffLimits::System) => Some("a folder of the system"),
                None => of_programs(path).then_some("a folder programs keep their own files in"),
            }
        };
        match why {
            Some(w) => Err(format!(
                "{}: {w}: it can't be indexed from the site",
                path.display()
            )),
            None => Ok(()),
        }
    }

    /// The folders no administrator of the site has indexed, with those in and around them:
    /// the host's own state folder, where its keys are.
    pub fn set_kept_out(&self, folders: Vec<PathBuf>) {
        *self.kept_out.lock_ok() = folders;
    }

    /// Stops indexing folder `name` (its files untouched).
    pub fn remove_root(&self, name: &str) -> Result<(), String> {
        self.may_change()?;
        let mut ix = self.index.lock_ok();
        ix.remove_root(name)?;
        self.saved(&ix);
        Ok(())
    }

    /// Indexed folder `name`'s switches, those `v` gives: `"write"` (the library may move,
    /// delete, merge and upload there), `"all_files"` (every file an item, not only
    /// media), `"shared_index"` (its part of the index kept on the share itself, for every
    /// server indexing it: [`Index::set_shared_index`]; refused while the folder is out of
    /// reach).
    pub fn set_share(&self, name: &str, v: &Value) -> Result<(), String> {
        self.may_change()?;
        if let Some(on) = v["shared_index"].as_bool() {
            // (Its items are read from there, or written there.)
            let root = self.index.lock_ok().roots().get(name).cloned();
            if let Some(r) = root.filter(|r| r.shared_index != on) {
                self.roots_there(&BTreeMap::from([(name.to_owned(), r)]))?;
            }
        }
        let mut ix = self.index.lock_ok();
        if !ix.roots().contains_key(name) {
            return Err("no such indexed folder".into());
        }
        if let Some(on) = v["shared_index"].as_bool() {
            ix.set_shared_index(name, on)?;
            if on {
                // (What the share has already is read with the index let go.)
                drop(ix);
                self.follow_shares(false, index::shared::Wait::No);
                ix = self.index.lock_ok();
            }
        }
        if ix.set_share(name, v["write"].as_bool(), v["all_files"].as_bool())? {
            ix.rescan();
        }
        self.saved(&ix);
        Ok(())
    }

    /// The folders indexed in place: `{"roots": {name: path}, "shares": {name: {"path",
    /// "write", "all_files", "shared_index", "away"?}}}` (`away`: why it is out of reach,
    /// its items kept as they were).
    pub fn roots(&self) -> Value {
        let ix = self.index.lock_ok();
        let roots: serde_json::Map<String, Value> = ix
            .roots()
            .iter()
            .map(|(n, r)| (n.clone(), json!(r.path.to_string_lossy())))
            .collect();
        let shares: serde_json::Map<String, Value> = ix
            .roots()
            .iter()
            .map(|(n, r)| {
                let mut v = r.to_json();
                if let Some(o) = v.as_object_mut() {
                    o.remove("mount");
                }
                if let Some(why) = ix.out(n) {
                    v["away"] = json!(why);
                }
                (n.clone(), v)
            })
            .collect();
        json!({ "roots": roots, "shares": shares })
    }

    /// The trash, newest first.
    pub fn trash(&self) -> Value {
        let ix = self.index.lock_ok();
        json!({"trash_days": ix.trash_days(), "items": ix.trash().iter().map(|t| json!({
            "id": t.entry.id, "path": t.entry.path, "size": t.entry.size,
            "sha256": t.entry.sha256, "at": t.at, "by": t.by,
            // (A copy merged into another: its own holders then, not the kept item's
            // through its old id; `merged` tells a program to ask "new" or "unmerge".)
            "holders": t.merged.as_ref().map_or_else(|| json!(ix.holders(&t.entry.id)),
                |m| m["holders"].clone()),
            "merged": t.merged.as_ref().map(|m| m["into"].clone()),
        })).collect::<Vec<_>>()})
    }

    /// Puts item `id` back from the trash (a copy merged into another needs
    /// [`restore_as`](Self::restore_as)).
    pub fn restore(&self, id: &str) -> Result<Entry, String> {
        self.restore_as(id, None)
    }

    /// Puts item `id` back from the trash. A copy merged into another ([`crate::merge`])
    /// comes back as `how` says: `"new"` (a new item with a new id; its old id stays the
    /// kept item's) or `"unmerge"` (its old id back, with its places in sets and its
    /// holders' marks); without one it is refused, asking which.
    pub fn restore_as(&self, id: &str, how: Option<&str>) -> Result<Entry, String> {
        self.may_change()?;
        self.items_there(&[id])?;
        let copies = self.copied(|ix| ix.to_restore(id, how));
        let mut ix = self.index.lock_ok();
        let e = ix.with_copies(copies, |ix| ix.restore_as(id, how))?;
        self.saved(&ix);
        Ok(e)
    }

    /// How long deleted items stay in the trash (1–365 days); on a share whose index is kept
    /// on it, the longest of the servers that may write there.
    pub fn set_trash_days(&self, days: u64) -> Result<(), String> {
        self.not_away()?;
        let mut ix = self.index.lock_ok();
        ix.set_trash_days(days)?;
        self.saved(&ix);
        Ok(())
    }

    /// Whether recordings a video switcher made are in the library's cloud backup (default
    /// on). Off: the videos under `Recordings/` are left out of the next copies; what is at
    /// the destination already stays there.
    pub fn set_backup_switcher_recordings(&self, on: bool) -> Result<(), String> {
        self.may_change()?;
        let mut ix = self.index.lock_ok();
        ix.set_backup_switcher_recordings(on);
        self.saved(&ix);
        Ok(())
    }

    /// The filter rules for what the library's settings leave out of its cloud backup, and
    /// a restore leaves alone.
    pub fn backup_excludes(&self) -> Vec<String> {
        match self.index.lock_ok().backup_switcher_recordings() {
            true => Vec::new(),
            false => crate::recording::switcher_excludes(),
        }
    }

    /// Changes the preview copies' settings (`{"on"?, "height"?, "kbps"?}`; IDN Data makes
    /// the copies, or this library itself, [`make_previews`](Self::make_previews)): the
    /// settings now, as [`space`](Self::space) tells them.
    pub fn set_previews(&self, v: &Value) -> Result<Value, String> {
        self.may_change()?;
        let mut ix = self.index.lock_ok();
        ix.set_previews(v)?;
        self.saved(&ix);
        if let Some(c) = self.previews.copies.get() {
            self.previews.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
        }
        Ok(self.previews_json(&ix))
    }
}
