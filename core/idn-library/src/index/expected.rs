//! Items of a copy of the library (a backup's) expected back with their files: each put
//! aside as an item whose file went away ([`GONE_KEPT_S`]), at the place its file is
//! coming to, so the look that finds that file there with the item's size and time
//! gives it the item's id, title, tags, kind, programs' data and SHA-256 again. A
//! recording (a folder of files) is expected at its folder's place, whatever its size and
//! time then: it grows as its files come. An archived item (its bytes in the library's
//! bucket, no file in the copy) waits for nothing: it is an item here at once, archived as
//! it was. An archived recording is expected as any recording, for its small files.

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
    /// Items not expected back: a recording's folder named as a file, a file of an item
    /// archived in the copy (it comes in as a new item), one named twice, one the copy's
    /// index has in a form that can't be read, or one whose place here is not a library
    /// path, is out of reach or is another item's.
    pub skipped: usize,
    /// The copy's archived items that are items here from now on, archived as they were
    /// (no file comes for them). Not its archived recordings: those are in `expected`.
    pub archived: usize,
    /// The copy's archived recordings put in the place of one here that was only their
    /// small files ([`LibraryServer::expect_back`](crate::server::LibraryServer::expect_back)).
    pub put_right: usize,
    /// The copy's archived items not taken in: its recordings with another item at their
    /// place that isn't known to be only their small files, and its other items whose
    /// object an item in the trash here has. `path: why`; both were left as they are.
    pub left: Vec<String>,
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
        let id = self.unused_id();
        self.put_aside_as(path, by, id)
    }

    /// [`put_aside`](Self::put_aside), the trash's new entry under `id` (one not used here).
    pub(crate) fn put_aside_as(
        &mut self,
        path: &str,
        by: &str,
        id: String,
    ) -> Result<String, String> {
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
        self.share_here(&e.path)?;
        let into = self.trash_dir_of(&e.path).join(&id);
        self.make_folder(&into).map_err(|x| x.to_string())?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        let from = self.full(&e.path).ok_or("no such folder")?;
        if let Err(x) = self.move_to_trash_dir(&from, &into.join(name)) {
            let t = Trashed {
                entry: aside::file_alone(&e, &id),
                at: idn_common::epoch::secs(),
                by: by.to_owned(),
                merged: None,
            };
            self.note_late(&x, &e.path, late::Late::Trashed(t));
            self.remove_empty(&into);
            return Err(x.to_string());
        }
        let now = idn_common::epoch::secs();
        self.trash.insert(
            id.clone(),
            Trashed {
                entry: aside::file_alone(&e, &id),
                at: now,
                by: by.to_owned(),
                merged: None,
            },
        );
        if let Some(mut e) = self.take(&e.id) {
            self.note("removed", &e.id);
            // (Other bytes come to its place: its copy in the bucket is of these.)
            if let Some(a) = e.copy.take() {
                self.let_go_of_copy(&a, &e.id);
            }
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
        self.free_place_asked(path).ok().flatten()
    }

    /// [`free_place_for`](Self::free_place_for); an error: its indexed folder doesn't answer.
    pub(crate) fn free_place_asked(&self, path: &str) -> io::Result<Option<String>> {
        if !is_safe_path(path) {
            return Ok(None);
        }
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let full = self.full(path);
        let Some(into) = full.as_deref().and_then(Path::parent) else {
            return Ok(None);
        };
        self.free_path(folder, into, name).map(Some)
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
    /// however many of its files come; one that is here already just gets them. An archived
    /// one comes back archived, with its small files.
    ///
    /// Each archived item of the copy (not a recording) that is not here yet is put among
    /// the items at once, whatever `files` names, unless an item here or in the trash has
    /// its object already.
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
            // (Archived in the copy: a file there all the same is no longer its. A
            // recording: its files are named, not its folder.)
            if e.archived.is_some() || e.kind == crate::recording::KIND {
                out.skipped += 1;
                continue;
            }
            let (mtime, size) = (e.mtime, e.size);
            if self.expect_one(e, to, now, &mut named, &mut out) {
                out.times.push((to.clone(), mtime, size));
            }
        }
        self.take_archived(copy, files, &mut out);
        out
    }

    /// The archived items of `copy` (its index in readable form), and those it has in both
    /// places whose file is neither here nor among `files`, put among the items, each
    /// with its id, title, tags, programs' data and where its bytes are, marked as taken
    /// from a copy ([`Archived::from_copy`]). At its path, or beside it ("NAME (2).EXT")
    /// when that is taken or one of `files` is coming there. Left out: a recording (it
    /// comes with its small files), an item of an indexed folder, one whose id is used here
    /// (an item, an alias, one merged into another), and one whose object an item here or
    /// in the trash has already: deleted here, it is not brought back beside itself. The
    /// trash's entry with its id, of another object or of a file, is given another id.
    fn take_archived(&mut self, copy: &Value, files: &[(String, String)], out: &mut ExpectedBack) {
        let coming: HashSet<&str> = files.iter().map(|(_, to)| to.as_str()).collect();
        let named: HashSet<&str> = files.iter().map(|(from, _)| from.as_str()).collect();
        let held: HashSet<String> = self
            .items
            .values()
            .chain(self.trash.values().map(|t| &t.entry))
            .filter_map(|e| Some(e.archived.as_ref().or(e.copy.as_ref())?.key.clone()))
            .collect();
        let theirs = copy["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| !(v["archived"].is_null() && v["copy"].is_null()) && !not_held(v));
        for v in theirs {
            let Some(mut e) = Entry::from_json(v) else {
                continue;
            };
            if e.copy.is_some() {
                // (Its file here already, as another item maybe: nothing is missing.)
                let here = self.by_path(&e.path).is_some_and(|h| {
                    h.size == e.size
                        && (h.mtime == e.mtime || h.sha256.is_none() || h.sha256 == e.sha256)
                });
                if here || named.contains(e.path.as_str()) {
                    continue;
                }
                let at = e.copy.as_ref().map_or(0, |a| a.at);
                e.only_in_cloud(at);
            }
            // (A key that can't be read: none.)
            let Some(a) = e.archived.as_mut() else {
                continue;
            };
            a.from_copy = true;
            if held.contains(&a.key)
                || e.kind == crate::recording::KIND
                || e.path.starts_with('@')
                || self.items.contains_key(&e.id)
                || self.aliases.contains_key(&e.id)
            {
                continue;
            }
            let Some(place) = self.free_place_but(&e.path, &coming) else {
                continue;
            };
            if self.trash.contains_key(&e.id) && !self.free_trashed_id(&e.id) {
                continue;
            }
            // (One kept aside with its id: this one.)
            self.gone.retain(|(g, ..)| g.id != e.id);
            e.path = place;
            // (Read by the library the copy is of, not here.)
            (e.unsettled, e.sha_here) = (false, false);
            let id = e.id.clone();
            self.put(e);
            self.note("added", &id);
            out.archived += 1;
        }
    }

    /// Each archived recording of `copy` (its index in readable form) whose place here has
    /// an item under another id that is only its small files, come in with no sound, put
    /// there instead: under its own id, archived, marked as taken from a copy. That item's
    /// id is an alias of it from then on, and what referred to it (sets, marks,
    /// attachments) refers to the recording. The recording's title stays (the other's when
    /// it has none), the other's tags are added, programs' data where it has none, and it
    /// is pinned or protected when either was. No file is touched.
    ///
    /// Only when all of it is certain: the item is a recording, not archived; its folder
    /// can be read whole and has no sound in it; `in_use` (its id, its folder) gives no
    /// reason; and its manifest is of the same recording ([`same_recording`]). Else both
    /// are left as they are. Not looked at: a recording whose id is used here already.
    ///
    /// How many were put so, and `path: why` of each left; with them the copy's other
    /// archived items that [`expect_back`](Self::expect_back) leaves for one in the trash
    /// ([`archived_in_trash`](Self::archived_in_trash)).
    pub(crate) fn put_right_recordings(
        &mut self,
        copy: &Value,
        in_use: &dyn Fn(&str, &Path) -> Option<String>,
    ) -> (usize, Vec<String>) {
        let (mut n, mut left) = (0, self.archived_in_trash(copy));
        let theirs = copy["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| {
                v["kind"] == crate::recording::KIND && !v["archived"].is_null() && !not_held(v)
            })
            .filter_map(Entry::from_json);
        for e in theirs {
            if !crate::recording::item_path(&e.path)
                || !is_safe_path(&e.path)
                || self.items.contains_key(&e.id)
                || self.aliases.contains_key(&e.id)
            {
                continue;
            }
            let Some(here) = self.by_path(&e.path).cloned() else {
                continue;
            };
            let path = e.path.clone();
            match self.only_small_files_of(&here, &e, in_use) {
                Ok(()) if self.trash.contains_key(&e.id) && !self.free_trashed_id(&e.id) => {
                    left.push(format!("{path}: its id is in the trash and can't be freed"));
                }
                Ok(()) => {
                    self.put_in_place_of(e, &here);
                    n += 1;
                }
                Err(why) => left.push(format!("{path}: {why}")),
            }
        }
        (n, left)
    }

    /// The archived items of `copy` (not recordings) that aren't here and whose object an
    /// item in the trash here has: left there when the copy's items are taken in
    /// ([`take_archived`](Self::take_archived)), so each is named, `path: why`.
    fn archived_in_trash(&self, copy: &Value) -> Vec<String> {
        let keys = |e: &Entry| e.archived.as_ref().map(|a| a.key.clone());
        let mut deleted: HashSet<String> =
            self.trash.values().filter_map(|t| keys(&t.entry)).collect();
        if deleted.is_empty() {
            return Vec::new();
        }
        // (Here too, under another id: nothing is missing.)
        for key in self.items.values().filter_map(keys) {
            deleted.remove(&key);
        }
        copy["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| !v["archived"].is_null() && !not_held(v))
            .filter_map(Entry::from_json)
            .filter(|e| {
                e.kind != crate::recording::KIND
                    && !e.path.starts_with('@')
                    && !self.items.contains_key(&e.id)
                    && !self.aliases.contains_key(&e.id)
                    && e.archived
                        .as_ref()
                        .is_some_and(|a| deleted.contains(&a.key))
            })
            .map(|e| format!("{}: deleted here, in the trash: restore it there", e.path))
            .collect()
    }

    /// Whether item `here` is only the small files of the copy's archived recording `e`;
    /// else why that isn't certain.
    fn only_small_files_of(
        &self,
        here: &Entry,
        e: &Entry,
        in_use: &dyn Fn(&str, &Path) -> Option<String>,
    ) -> Result<(), String> {
        let a = e
            .archived
            .as_ref()
            .filter(|a| !a.files.is_empty())
            .ok_or("the copy's index doesn't say which files of it are archived")?;
        if here.kind != crate::recording::KIND || here.archived.is_some() {
            return Err("another item is at its place".into());
        }
        let dir = self
            .full(&here.path)
            .filter(|d| crate::recording::is_recording(d))
            .ok_or("the recording at its place has no manifest in its folder now")?;
        let unread = |x: io::Error| format!("the folder at its place can't be read whole: {x}");
        let mut sound = crate::recording::has_sound(&dir).map_err(unread)?;
        for f in &a.files {
            sound |= dir.join(&f.file).try_exists().map_err(unread)?;
        }
        if sound {
            return Err("a recording with sound of its own is at its place".into());
        }
        if let Some(why) = in_use(&here.id, &dir) {
            return Err(format!("the recording at its place is in use: {why}"));
        }
        if !same_recording(&dir, &a.facts) {
            return Err("the recording at its place may be another one".into());
        }
        Ok(())
    }

    /// The copy's archived recording `e` among the items in place of `here`, the item at
    /// its path, whose id becomes an alias of it.
    fn put_in_place_of(&mut self, mut e: Entry, here: &Entry) {
        if let Some(a) = &mut e.archived {
            a.from_copy = true;
        }
        e.unsettled = false;
        if e.title.is_empty() {
            e.title.clone_from(&here.title);
        }
        crate::merge::add_info(&mut e, here);
        e.pinned |= here.pinned;
        if e.protected.is_none() {
            e.protected.clone_from(&here.protected);
        }
        // (One kept aside with its id, or expected at that place before: this one.)
        self.gone
            .retain(|(g, _, back)| g.id != e.id && !(*back && g.path == e.path));
        let id = e.id.clone();
        let attached = self.attachments_of(&here.id);
        self.take(&here.id);
        self.put(e);
        self.note("added", &id);
        self.note_with("merged", &here.id, Some(json!({"into": id})));
        self.put_alias(&here.id, &id);
        self.move_refs(&here.id, &id);
        for (aid, _) in attached {
            if let Some(mut a) = self.take(&aid) {
                a.attached_to = Some(id.clone());
                self.put(a);
                self.note("changed", &aid);
            }
        }
    }

    /// [`free_place_for`](Self::free_place_for), and none of `coming` either.
    fn free_place_but(&self, path: &str, coming: &HashSet<&str>) -> Option<String> {
        let first = self.free_place_for(path)?;
        if !coming.contains(first.as_str()) {
            return Some(first);
        }
        Some(idn_common::fsutil::free_name(path, |p| {
            coming.contains(p) || self.free_place_for(p).as_deref() != Some(p)
        }))
    }

    /// The copy's recording `v` expected back at `to`, unless the recording there is that
    /// one already. An archived one too, its small files coming: refused, its folder would
    /// come in as another recording, with no sound. (Not put among the items here: until
    /// its manifest is in its folder a look would take it for no recording.)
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
            Some(e) => {
                self.expect_one(e, to, now, named, out);
            }
            None => out.skipped += 1,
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
        // (Known by its place: not another item by its bytes.)
        e.unsettled &= e.sha256.is_some();
        // (Read by the library the copy is of, not here.)
        e.sha_here = false;
        if let Some(a) = &mut e.archived {
            a.from_copy = true;
        }
        // (Which disk of this machine its file comes to is seen once it is here.)
        if let Some(a) = &mut e.copy {
            (a.from_copy, a.disk) = (true, None);
        }
        self.gone.push_back((e, now, true));
        out.expected += 1;
        true
    }
}

/// Whether the manifest in the folder `dir` is of the recording with `facts` (as the
/// catalog listed them when it was archived): it says when it started, and has the same
/// start, desk, and tracks (their channels and files). (Not their names, nor the rate or
/// the length, which may have been read from the sound files.)
fn same_recording(dir: &Path, facts: &Value) -> bool {
    let here = crate::recording::facts(dir);
    let tracks = |v: &Value| -> Vec<(Value, Value)> {
        v["tracks"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| (t["channel"].clone(), t["file"].clone()))
            .collect()
    };
    !here["start"].is_null()
        && ["start", "start_site_ns", "desk"]
            .into_iter()
            .all(|k| here[k] == facts[k])
        && tracks(&here) == tracks(facts)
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
