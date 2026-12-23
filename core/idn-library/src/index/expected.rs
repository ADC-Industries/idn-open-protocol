//! Items of a copy of the library (a backup's) expected back with their files: each put
//! aside as an item whose file went away ([`GONE_KEPT_S`]), at the place its file is
//! coming to, so the look that finds that file there with the item's size and time
//! gives it the item's id, title, tags, kind, programs' data and SHA-256 again. A
//! recording (a folder of files) is expected at its folder's place, whatever its size and
//! time then: it grows as its files come.

use super::*;

/// What [`Index::expect_back`] did with the files it was told of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpectedBack {
    /// Items now expected back with their files.
    pub expected: usize,
    /// Items whose id is used here already (an item that is here, at another place too, or
    /// an id merged into another): their files come in as new items. (One in the trash
    /// here isn't: the trash's entry gets another id.)
    pub in_use: usize,
    /// Files whose path the copy's index has no item at.
    pub unknown: usize,
    /// Items not expected back: archived in the copy (their bytes were in its bucket, not
    /// in the copy), a recording's folder named as a file, one named twice, one the
    /// copy's index has in a form that can't be read, or one whose place here is not a
    /// library path, is out of reach or is another item's.
    pub skipped: usize,
    /// Each item expected back: its path here, and the time (Unix seconds) and size its
    /// file must have there to be taken as it: give the file that time before it is in
    /// its place. Each file of a recording too, when the copy's index has its time.
    pub times: Vec<(String, u64, u64)>,
}

impl Index {
    /// The item at library path `path` put aside for a copy's file to take its place: its
    /// file goes into the trash as an entry of its own under a new id (its name, title,
    /// tags, kind, size and time; deleted by `by`), restorable as any deleted item; the item
    /// itself is kept aside as one whose file went away now (as a look does,
    /// [`GONE_KEPT_S`]), so the copy's item expected back at that place
    /// ([`Index::expect_back`]) takes it over with its id. Put aside even while held in use
    /// (its holders' marks stay on its id). Refused for a protected item, an archived one
    /// (no file here), a recording being made, and one in an indexed folder read-only to
    /// the library. Told on the feed as the item `removed` and the trash's new entry
    /// `removed`. The new entry's id.
    pub fn put_aside(&mut self, path: &str, by: &str) -> Result<String, String> {
        let e = self
            .by_path(path)
            .cloned()
            .ok_or_else(|| format!("no item at {path}"))?;
        if e.archived.is_some() {
            return Err(format!(
                "{path} is archived: its bytes are in the library's bucket, not in its folder"
            ));
        }
        protected_refusal(&e)?;
        if !self.may_write(&e.path) {
            return Err(READ_ONLY_SHARE.to_owned() + ": put it aside there");
        }
        self.not_growing(&e)?;
        let id = self.unused_id();
        let into = self.trash_dir_of(&e.path).join(&id);
        std::fs::create_dir_all(&into).map_err(|x| x.to_string())?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        let from = self.full(&e.path).ok_or("no such folder")?;
        crate::merge::move_file(&from, &into.join(name)).map_err(|x| x.to_string())?;
        let now = idn_common::epoch::secs();
        // (The file as it was, on its own: not attached to another item, no program's
        // data, which belong to the item kept aside.)
        let copy = Entry {
            id: id.clone(),
            path: e.path.clone(),
            size: e.size,
            mtime: e.mtime,
            sha256: e.sha256.clone(),
            added: e.added,
            title: e.title.clone(),
            tags: e.tags.clone(),
            kind: e.kind.clone(),
            font: e.font.clone(),
            ..Default::default()
        };
        self.trash.insert(
            id.clone(),
            Trashed {
                entry: copy,
                at: now,
                by: by.to_owned(),
                merged: None,
            },
        );
        if let Some(e) = self.take(&e.id) {
            self.note("removed", &e.id);
            self.gone.push_back((e, now, false));
        }
        self.note("removed", &id);
        Ok(id)
    }

    /// A free place beside library path `path` (`FOLDER/NAME.EXT`, `/` between folders):
    /// itself, else "NAME (2).EXT"…, free on disk and among the items (never an archived
    /// item's place, which has no file). `None` when `path` is not a library path or its
    /// folder is out of reach (an indexed folder not here).
    pub fn free_place_for(&self, path: &str) -> Option<String> {
        if !is_safe_path(path) {
            return None;
        }
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let full = self.full(path)?;
        let into = full.parent()?;
        Some(self.free_path(folder, into, name))
    }

    /// Items of a copy of the library expected back with their files. `copy` is that
    /// copy's index in its readable form ([`readable_index`]); `files` the files coming,
    /// each as (its path in the copy's index, its path here): usually the same, another
    /// when it comes in beside a file of the same name ("NAME (2).EXT").
    ///
    /// Each item of the copy at such a path whose id is not used here (an item, an alias)
    /// is kept aside with its place here as its path, as an item whose file went away now
    ///  ([`GONE_KEPT_S`]): the look that finds a file at that place with
    /// the item's size and time ([`Index::apply`]), or later one there or elsewhere with
    /// its SHA-256 ([`Index::set_sha`]), takes it in as that item. One already kept aside
    /// here with that id is replaced by the copy's. Items expected back are not counted in
    /// [`GONE_KEPT_MAX`], and each comes back only at its own place.
    ///
    /// An item deleted here since the copy was made comes back as itself all the same: the
    /// trash's entry is given another id, restorable as before, and the copy's item keeps
    /// its own (its sets and what programs keep of it hold that id).
    ///
    /// A file inside a recording's folder brings that recording back: expected once,
    /// however many of its files come; one that is here already just gets them.
    pub fn expect_back(
        &mut self,
        copy: &Value,
        files: &[(String, String)],
        now: u64,
    ) -> ExpectedBack {
        let theirs: HashMap<&str, &Value> = copy["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| Some((v["path"].as_str()?, v)))
            .collect();
        let mut out = ExpectedBack::default();
        let mut named = HashSet::new();
        let mut recordings: HashMap<&str, HashMap<&str, (u64, u64)>> = HashMap::new();
        for (from, to) in files {
            if let (Some((from_rec, file)), Some((to_rec, _))) =
                (in_recording(from), in_recording(to))
                && let Some(v) = theirs.get(from_rec)
                && v["kind"] == crate::recording::KIND
            {
                let first = !recordings.contains_key(from_rec);
                let times = recordings
                    .entry(from_rec)
                    .or_insert_with(|| file_times(&v["files"]));
                if let Some((size, mtime)) = times.get(file) {
                    out.times.push((to.clone(), *mtime, *size));
                }
                if first {
                    self.expect_recording(v, to_rec, now, &mut named, &mut out);
                }
                continue;
            }
            let Some(v) = theirs.get(from.as_str()) else {
                out.unknown += 1;
                continue;
            };
            let Some(e) = Entry::from_json(v) else {
                out.skipped += 1;
                continue;
            };
            // (Archived in the copy: no file comes. A recording: its files are named, not
            // its folder.)
            if e.archived.is_some() || e.kind == crate::recording::KIND {
                out.skipped += 1;
                continue;
            }
            let (mtime, size) = (e.mtime, e.size);
            if self.expect_one(e, to, now, &mut named, &mut out) {
                out.times.push((to.clone(), mtime, size));
            }
        }
        out
    }

    /// The copy's recording `v` expected back at `to`, unless the recording there is that
    /// one already.
    fn expect_recording(
        &mut self,
        v: &Value,
        to: &str,
        now: u64,
        named: &mut HashSet<String>,
        out: &mut ExpectedBack,
    ) {
        match Entry::from_json(v) {
            Some(e) if self.by_path(to).is_some_and(|here| here.id == e.id) => {}
            Some(e) if e.archived.is_none() => {
                self.expect_one(e, to, now, named, out);
            }
            _ => out.skipped += 1,
        }
    }

    /// The copy's item `e` expected back at `to`: whether it is now (counted in `out`
    /// either way).
    fn expect_one(
        &mut self,
        mut e: Entry,
        to: &str,
        now: u64,
        named: &mut HashSet<String>,
        out: &mut ExpectedBack,
    ) -> bool {
        if self.items.contains_key(&e.id) || self.aliases.contains_key(&e.id) {
            out.in_use += 1;
            return false;
        }
        if named.contains(&e.id)
            || !is_safe_path(to)
            || self.full(to).is_none()
            || self.paths.contains_key(to)
        {
            out.skipped += 1;
            return false;
        }
        if self.trash.contains_key(&e.id) && !self.free_trashed_id(&e.id) {
            out.in_use += 1;
            return false;
        }
        named.insert(e.id.clone());
        // (One kept aside with its id, or expected at that place before: this one.)
        self.gone
            .retain(|(g, _, back)| g.id != e.id && !(*back && g.path == to));
        to.clone_into(&mut e.path);
        self.gone.push_back((e, now, true));
        out.expected += 1;
        true
    }
}

/// `path` as a file inside a recording's folder: the recording's library path, and the
/// file's path in it.
pub(crate) fn in_recording(path: &str) -> Option<(&str, &str)> {
    let name = path
        .strip_prefix(crate::recording::FOLDER)?
        .strip_prefix('/')?;
    let end = path.len() - name.len() + name.find('/')?;
    let (rec, file) = (&path[..end], &path[end + 1..]);
    (crate::recording::item_path(rec) && !file.is_empty()).then_some((rec, file))
}

/// The files of a recording as a readable index has them ([`readable_index`]): each one's
/// size and time.
fn file_times(v: &Value) -> HashMap<&str, (u64, u64)> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            Some((
                f["file"].as_str()?,
                (f["size"].as_u64()?, f["mtime"].as_u64()?),
            ))
        })
        .collect()
}
