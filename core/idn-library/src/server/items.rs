//! The catalog and the items: listing, reading and changing them, the folders and the trash.

use super::*;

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
        tags: e.tags.clone(),
        archived: e.archived.is_some(),
        archived_at: e.archived.as_ref().map_or(0, |a| a.at),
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

/// The catalog of index `ix` for the machine named `name`.
pub(super) fn catalog_of(
    ix: &Index,
    name: String,
    meta: &BTreeMap<String, Value>,
    facts: &BTreeMap<String, (u64, u64, Value)>,
) -> Catalog {
    Catalog {
        version: ix.seq(),
        name,
        folders: ix.folders().to_vec(),
        items: ix
            .items()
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
    );
    c.folders = folders;
    Ok(c)
}

impl LibraryServer {
    /// The catalog: every item with its lasting id, path and SHA-256 (none until worked
    /// out), title and tags, and what IDN Data found of it (duration, size in pixels,
    /// codec, thumbnail).
    pub fn catalog(&self) -> Catalog {
        // (Files copied in by hand since the last look: listed at once.)
        self.rescan();
        self.catalog_as_known()
    }

    /// The catalog as of the last look at the folder.
    pub(super) fn catalog_as_known(&self) -> Catalog {
        let name = self.name.lock_ok().clone();
        let meta = self.meta();
        let mut c = {
            let facts = self.known.facts.lock_ok();
            let ix = self.index.lock_ok();
            // (From the index and the look it just took: the folder isn't walked again.)
            let mut c = catalog_of(&ix, name, &meta, &facts);
            self.list_coming(&ix, &mut c, &meta, &facts);
            c
        };
        self.annotate_transcripts(&mut c.items);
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
            self.work.facts_dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Item `id`'s file, if it is in the library now. Its file is looked for on disk at
    /// each call: `None` as soon as the file is gone, before the library's next look
    /// (every [`RESCAN_EVERY`]) tells `removed` on [`changes`](Self::changes), and the
    /// file again once it is back; the item's id stays meanwhile.
    pub fn path_of(&self, id: &str) -> Option<PathBuf> {
        let ix = self.index.lock_ok();
        let p = ix.full(&ix.get(id)?.path)?;
        p.is_file().then_some(p)
    }

    /// Where item `id`'s file is on this machine, for a program here that plays it from
    /// there: `{"id", "path", "file"}` (its own id, its library path, the full path with
    /// links followed). Refused with [`NO_SUCH_ITEM`], with [`crate::ARCHIVED`] while its
    /// bytes are in the bucket, with [`COMING`] while a restore still owes them, and when
    /// its file is away, a recording's folder or, through a link, outside the library's
    /// folder and its indexed one.
    pub(super) fn file_answer(&self, id: &str) -> Result<Value, String> {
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

    /// As [`id_of`](Self::id_of), and for a file that is in the library's folder but not
    /// yet in its index (put there since the last look), after a look now. Nothing is
    /// looked at for a path with no file.
    pub fn id_at(&self, path: &str) -> Option<String> {
        if let Some(id) = self.id_of(path) {
            return Some(id);
        }
        // (A path leading out of the library never has it looked at.)
        let inside = !path.split('/').any(|c| c == ".." || c.is_empty());
        let there = inside && self.index.lock_ok().full(path).is_some_and(|p| p.is_file());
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
    /// `"thumbnails": {"made_here": true, "error"?, "code"?}` (`error`: the
    /// program missing; `code`: [`idn_common::ffmpeg::NOT_FOUND`]).
    pub fn space(&self) -> Value {
        let (free, total) = idn_open_protocol::diag::free_space(&self.dir).unwrap_or((0, 0));
        let ix = self.index.lock_ok();
        let mut v = json!({"library_bytes": ix.bytes(), "free_bytes": free, "total_bytes": total,
            "items": ix.items().count(), "trash": ix.trash().len(),
            "trash_days": ix.trash_days(), "keep_free": KEEP_FREE,
            "previews": self.previews_json(&ix)});
        v["archive"] = self.archive_status_of(&ix);
        if let Some(r) = self.thumbnail_maker() {
            let mut t = json!({"made_here": true});
            if let Err(e) = r {
                t["error"] = json!(e);
            }
            v["thumbnails"] = idn_common::ffmpeg::with_code(t);
        }
        v
    }

    /// Whether `size` more bytes fit (leaving [`KEEP_FREE`]).
    pub(super) fn fits(&self, size: u64) -> Result<(), String> {
        let (free, _) = idn_open_protocol::diag::free_space(&self.dir).unwrap_or((u64::MAX, 0));
        // (Uploads already taken and still to come count: each alone would fit.)
        let coming: u64 = self
            .inbound
            .uploads
            .lock_ok()
            .values()
            .filter(|u| matches!(u.state, "waiting" | "receiving" | "cut"))
            .map(|u| u.size.saturating_sub(u.done.load(Ordering::Relaxed)))
            .sum();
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
    /// nothing copied or moved.
    pub fn import(&self, path: &Path, folder: &str, copy: bool) -> io::Result<Entry> {
        use idn_common::err::invalid_input as bad;
        let name = safe_file_name(&path.file_name().unwrap_or_default().to_string_lossy())
            .ok_or_else(|| bad("not a file name the library takes"))?;
        let folder = safe_folder(folder).ok_or_else(|| bad(FOLDER_RULE))?;
        let sha = index::sha256_of(path, 0)?;
        if let Some(e) = self.index.lock_ok().holding_sha(&sha).cloned() {
            return Ok(e);
        }
        let size = std::fs::metadata(path)?.len();
        self.fits(size).map_err(io::Error::other)?;
        let into = self.dir.join(&folder);
        std::fs::create_dir_all(&into)?;
        // Moved (or copied: kept, or another disk) into the incoming folder first,
        // outside the lock; put in its place under it (two files of one name at once:
        // "NAME (2)", not one over the other).
        let tmp = self.dir.join(META_DIR).join(INCOMING_DIR).join(format!(
            "import-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        std::fs::create_dir_all(tmp.parent().unwrap_or(&self.dir))?;
        let moved = !copy && std::fs::rename(path, &tmp).is_ok();
        if !moved && let Err(e) = std::fs::copy(path, &tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        let font = crate::filekinds::names_if_font(&index::kind_for(&name), &tmp);
        let mut ix = self.index.lock_ok();
        let to = index::free_place(&into, &name);
        if let Err(e) = std::fs::rename(&tmp, &to) {
            // (Moved: put back where it was; copied: the copy goes.)
            if moved {
                let _ = std::fs::rename(&tmp, path);
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
            return Err(e);
        }
        // A move across disks: the original goes once the copy is in its place.
        if !copy && !moved {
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
        // (The facts before the index, as everywhere: for the refusal's item.)
        let held = seen
            .checks()
            .then(|| (self.meta(), self.known.facts.lock_ok()));
        let mut ix = self.index.lock_ok();
        if let Some((meta, facts)) = &held {
            crate::merge::check_rev(&ix, id, seen, meta, facts)?;
        }
        let r = match confirm {
            Some(c) => ix.delete_in_use(id, by, c),
            None => ix.delete(id, by).map(|()| Vec::new()),
        };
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
        let held = seen
            .checks()
            .then(|| (self.meta(), self.known.facts.lock_ok()));
        let mut ix = self.index.lock_ok();
        if let Some((meta, facts)) = &held {
            crate::merge::check_rev(&ix, id, seen, meta, facts)?;
        }
        let kept = ix.keep_overwritten(id, seen, by);
        let r = ix.move_to(id, folder, confirm);
        ix.settle_kept(kept);
        let e = r?;
        self.saved(&ix);
        Ok(e)
    }

    /// The items `holder` holds in use, by id (read only).
    pub fn marked(&self, holder: &str) -> Vec<String> {
        self.index.lock_ok().marked_by(holder)
    }

    /// The marks of `holder` changed (`set` replaces all of them).
    pub fn marks(&self, holder: &str, how: &str, ids: &[String]) -> Result<usize, String> {
        if holder.trim().is_empty() || holder.len() > crate::index::MAX_HOLDER_NAME {
            return Err(format!(
                "holder: a name of up to {} characters",
                crate::index::MAX_HOLDER_NAME
            ));
        }
        let mut ix = self.index.lock_ok();
        let n = ix.mark(holder.trim(), how, ids)?;
        self.saved(&ix);
        Ok(n)
    }

    /// Indexes the folder `path` (a NAS share) in place as `name` (read-only; its items
    /// `@NAME/…`), looked at at once.
    pub fn add_root(&self, name: &str, path: &Path) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        ix.add_root(name, path)?;
        ix.rescan();
        self.saved(&ix);
        Ok(())
    }

    /// Stops indexing folder `name` (its files untouched).
    pub fn remove_root(&self, name: &str) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        ix.remove_root(name)?;
        self.saved(&ix);
        Ok(())
    }

    /// Indexed folder `name`'s switches, those `v` gives: `"write"` (the library may move,
    /// delete, merge and upload there), `"all_files"` (every file an item, not only
    /// media), `"shared_index"` (its part of the index kept on the share itself, for every
    /// server indexing it: [`Index::set_shared_index`]).
    pub fn set_share(&self, name: &str, v: &Value) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        if !ix.roots().contains_key(name) {
            return Err("no such indexed folder".into());
        }
        if let Some(on) = v["shared_index"].as_bool() {
            ix.set_shared_index(name, on)?;
        }
        if ix.set_share(name, v["write"].as_bool(), v["all_files"].as_bool())? {
            ix.rescan();
        }
        self.saved(&ix);
        Ok(())
    }

    /// The folders indexed in place: `{"roots": {name: path}, "shares": {name: {"path",
    /// "write", "all_files", "shared_index"}}}`.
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
            .map(|(n, r)| (n.clone(), r.to_json()))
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
        let mut ix = self.index.lock_ok();
        let e = ix.restore_as(id, how)?;
        self.saved(&ix);
        Ok(e)
    }

    /// How long deleted items stay in the trash (1–365 days).
    pub fn set_trash_days(&self, days: u64) -> Result<(), String> {
        let mut ix = self.index.lock_ok();
        ix.set_trash_days(days)?;
        self.saved(&ix);
        Ok(())
    }

    /// Changes the preview copies' settings (`{"on"?, "height"?, "kbps"?}`; IDN Data makes
    /// the copies, or this library itself, [`make_previews`](Self::make_previews)): the
    /// settings now, as [`space`](Self::space) tells them.
    pub fn set_previews(&self, v: &Value) -> Result<Value, String> {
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
