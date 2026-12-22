//! Looking at the folders and taking in what was found; items' hashes, info, moves and marks.

use super::*;

impl Index {
    /// Looks at the folder again: new files get ids (or the id of the item that went away
    /// with the same size and time: moved or renamed), files gone are removed, rewritten
    /// ones lose their SHA-256 (worked out again). Says whether anything changed.
    pub fn rescan(&mut self) -> bool {
        match look(&self.dir, &self.roots) {
            Some(l) => self.apply(l, false),
            None => false,
        }
    }

    /// What [`look`] found taken in (as [`Index::rescan`]). `recheck`: the look was taken
    /// without the index held, so the index may have changed meanwhile (an upload placed,
    /// an item deleted, a folder indexed or dropped): an item not found is removed only if
    /// its file is gone now, a file found is added only if it is still there.
    pub fn apply(&mut self, look: Look, recheck: bool) -> bool {
        let Look {
            mut found,
            folders,
            recordings,
            unreachable,
        } = look;
        self.folders = folders;
        // (A folder indexed in place no longer: its files not taken in.)
        found.retain(|p, _| {
            !p.starts_with('@')
                || p[1..]
                    .split_once('/')
                    .is_some_and(|(n, _)| self.roots.contains_key(n))
        });
        // An indexed folder (or any folder, or file) out of reach now: its items kept as
        // they were, not removed for a share that is down a moment.
        for e in self.items.values() {
            if unreachable.iter().any(|u| out_of_reach(&e.path, u)) {
                found.insert(e.path.clone(), (e.size, e.mtime));
            }
        }
        // An archived item: its bytes in the library's bucket, not in its folder. Kept as
        // it is (a file put at its place since is not taken in while it is archived).
        for e in self.items.values().filter(|e| e.archived.is_some()) {
            found.insert(e.path.clone(), (e.size, e.mtime));
        }
        let here = |ix: &Index, path: &str| {
            ix.full(path).is_some_and(|f| {
                f.is_file()
                    || (crate::recording::item_path(path) && crate::recording::is_recording(&f))
            })
        };
        // An item's new kind, when the look found it another: a recording is one by its
        // place and its folder alone. (One out of reach: as it was.)
        let kind_now = |path: &str, kind: &str| -> Option<String> {
            let rec = recordings.contains(path);
            if rec == (kind == crate::recording::KIND)
                || unreachable.iter().any(|u| out_of_reach(path, u))
            {
                return None;
            }
            Some(if rec {
                crate::recording::KIND.to_owned()
            } else {
                kind_for(path)
            })
        };
        let mut changed = false;
        let now = idn_common::epoch::secs();
        self.let_go_of_gone(now);
        // Gone: their paths no longer there (kept aside to match a move, by size and time).
        let gone_ids: Vec<String> = self
            .items
            .values()
            .filter(|e| !found.contains_key(&e.path) && !(recheck && here(self, &e.path)))
            .map(|e| e.id.clone())
            .collect();
        let mut gone: HashMap<(u64, u64), Vec<Entry>> = HashMap::new();
        let mut gone_order = Vec::with_capacity(gone_ids.len());
        for id in gone_ids {
            if let Some(e) = self.take(&id) {
                gone_order.push(id);
                gone.entry((e.size, e.mtime)).or_default().push(e);
            }
        }
        for (path, (size, mtime)) in found {
            // (By the path lookup kept with the items: a map of every item was made here
            // at each rescan.)
            let id = self.paths.get(&path).and_then(|ids| ids.first()).cloned();
            // (A file where a recording was, or the other way: its kind as found now.)
            if let Some(id) = &id
                && let Some(k) = self.items.get(id).and_then(|e| kind_now(&path, &e.kind))
            {
                if let Some(e) = self.items.get_mut(id) {
                    e.kind = k;
                }
                self.note("changed", id);
                changed = true;
            }
            if let Some(e) = id.and_then(|id| self.items.get_mut(&id)) {
                if (e.size, e.mtime) != (size, mtime) {
                    (e.size, e.mtime) = (size, mtime);
                    let id = e.id.clone();
                    if let Some(sha) = e.sha256.take() {
                        unlink(&mut self.shas, &sha, &id);
                    }
                    // (Rewritten in place: itself, never an item come back by its bytes.)
                    self.fresh.remove(&id);
                    self.note("changed", &id);
                    changed = true;
                }
                continue;
            }
            if recheck && !here(self, &path) {
                continue;
            }
            // A moved or renamed item: one gone with the same size and time.
            let moved = gone
                .get_mut(&(size, mtime))
                .filter(|v| !v.is_empty())
                .map(|v| v.remove(0));
            if let Some(mut e) = moved {
                if let Some(k) = kind_now(&path, &e.kind) {
                    e.kind = k;
                }
                e.path = path;
                let id = e.id.clone();
                self.put(e);
                self.note("changed", &id);
            } else if let Some(mut e) =
                self.back_from_gone(&path, size, mtime, recordings.contains(&path))
            {
                // An item a look found gone before: its file back (its old place first).
                if let Some(k) = kind_now(&path, &e.kind) {
                    e.kind = k;
                }
                // (A recording from a copy: as much of it as is here by now.)
                (e.path, e.size, e.mtime) = (path, size, mtime);
                let id = e.id.clone();
                self.put(e);
                self.note("added", &id);
            } else {
                let id = new_id();
                let mut e = Entry::new(id.clone(), path, size, mtime);
                if let Some(k) = kind_now(&e.path, &e.kind) {
                    e.kind = k;
                }
                self.put(e);
                if self.fresh.len() < GONE_KEPT_MAX {
                    self.fresh.insert(id.clone());
                }
                self.note("added", &id);
            }
            changed = true;
        }
        // The rest gone (told in the order they were found gone), kept aside a while: a
        // file that comes back is that item again.
        let mut left: HashMap<String, Entry> = gone
            .into_values()
            .flatten()
            .map(|e| (e.id.clone(), e))
            .collect();
        for id in gone_order {
            if let Some(e) = left.remove(&id) {
                self.note("removed", &id);
                self.gone.push_back((e, now, false));
                changed = true;
            }
        }
        // (The oldest let go first; those expected back from a copy not counted, nor let
        // go of so: a restore of more files than that still finds each of its items.)
        let mut over = self
            .gone
            .iter()
            .filter(|(.., back)| !back)
            .count()
            .saturating_sub(GONE_KEPT_MAX);
        if over > 0 {
            self.gone.retain(|(.., back)| {
                if over > 0 && !back {
                    over -= 1;
                    return false;
                }
                true
            });
        }
        changed
    }

    /// How long an item whose file went away is kept aside ([`GONE_KEPT_S`]); 0: that.
    pub fn set_gone_kept_s(&mut self, s: u64) {
        self.gone_kept_s = s;
    }

    /// Items kept aside longer than [`Self::set_gone_kept_s`] let go of (at `now`).
    pub(super) fn let_go_of_gone(&mut self, now: u64) {
        let keep = if self.gone_kept_s == 0 {
            GONE_KEPT_S
        } else {
            self.gone_kept_s
        };
        // (One expected back from a copy: for as long as a large restore may take.)
        self.gone.retain(|(_, at, back)| {
            now.saturating_sub(*at)
                < if *back {
                    keep.max(super::EXPECTED_KEPT_S)
                } else {
                    keep
                }
        });
    }

    /// The item kept aside that a file at `path` with `size` and `mtime` is: the same
    /// size and time at that path first, else anywhere (the latest gone first; not one
    /// expected back from a copy, which is that item only at its own place); taken out of
    /// those kept aside. A `recording` expected back at `path` is that one whatever its
    /// size and time (its files come one after the other). Never one whose id is an item
    /// now.
    pub(super) fn back_from_gone(
        &mut self,
        path: &str,
        size: u64,
        mtime: u64,
        recording: bool,
    ) -> Option<Entry> {
        let fits = |e: &Entry| (e.size, e.mtime) == (size, mtime);
        let i = self
            .gone
            .iter()
            .rposition(|(e, _, back)| {
                let coming = recording && *back && e.kind == crate::recording::KIND;
                (fits(e) || coming) && e.path == path && !self.items.contains_key(&e.id)
            })
            .or_else(|| {
                self.gone
                    .iter()
                    .rposition(|(e, _, back)| fits(e) && !back && !self.items.contains_key(&e.id))
            })?;
        self.gone.remove(i).map(|(e, ..)| e)
    }

    /// The library's folders as last looked at ("Sunday", "Backgrounds/Easter"; not the
    /// indexed folders').
    pub fn folders(&self) -> &[String] {
        &self.folders
    }

    /// The library's folder and its indexed folders, for [`look`] taken without the index
    /// held.
    pub fn look_at(&self) -> (PathBuf, BTreeMap<String, Root>) {
        (self.dir.clone(), self.roots.clone())
    }

    /// Items still without a SHA-256: (id, path). Not recordings: a folder has none.
    pub fn unhashed(&self) -> Vec<(String, String)> {
        self.items
            .values()
            .filter(|e| {
                e.sha256.is_none() && e.kind != crate::recording::KIND && e.archived.is_none()
            })
            .map(|e| (e.id.clone(), e.path.clone()))
            .collect()
    }

    /// Item `id`'s SHA-256, worked out for the file at size and time `(size, mtime)` (not
    /// taken if the file changed since). Another item with it already: this one is the
    /// same file again (a copy), kept as its own item.
    ///
    /// A file that came in after an item went away (kept aside, [`GONE_KEPT_S`]) with
    /// that item's SHA-256 is that item again (copied back with another time): its new
    /// id is removed and the old one added at its place. Not one held in use.
    pub fn set_sha(&mut self, id: &str, at: (u64, u64), sha: String) {
        let Some(e) = self.items.get(id) else {
            return;
        };
        if (e.size, e.mtime) != at || e.sha256.is_some() {
            return;
        }
        let back = if self.fresh.remove(id) && self.holders(id).is_empty() {
            self.gone.iter().rposition(|(g, ..)| {
                g.sha256.as_deref() == Some(sha.as_str()) && !self.items.contains_key(&g.id)
            })
        } else {
            None
        };
        if let Some(i) = back
            && let Some((mut old, ..)) = self.gone.remove(i)
            && let Some(new) = self.take(id)
        {
            (old.path, old.size, old.mtime) = (new.path, new.size, new.mtime);
            old.sha256 = Some(sha);
            let old_id = old.id.clone();
            self.put(old);
            self.note("removed", id);
            self.note("added", &old_id);
            return;
        }
        if let Some(e) = self.items.get_mut(id) {
            self.shas
                .entry(sha.clone())
                .or_default()
                .insert(id.to_owned());
            e.sha256 = Some(sha);
            self.note("changed", id);
        }
    }

    /// A file just put in the library (an upload, an import): its item, given its
    /// SHA-256 at once, and a font's names `font` as read from its file: the background
    /// never hashes it, so never reads them as it does for a file found in the folder.
    pub fn add(&mut self, path: &str, sha: String, font: Option<FontNames>) -> io::Result<Entry> {
        let full = self
            .full(path)
            .ok_or_else(|| idn_common::err::invalid_input("no such folder"))?;
        let m = std::fs::metadata(full)?;
        let mut e = Entry {
            sha256: Some(sha),
            ..Entry::new(new_id(), path.to_owned(), m.len(), mtime_of(&m))
        };
        if e.kind == "font" {
            e.font = font;
        }
        self.put(e.clone());
        self.note("added", &e.id);
        Ok(e)
    }

    /// Gives item `id` a title (empty: its file's name) and tags (empty ones dropped; at
    /// most [`MAX_TAGS`] of [`MAX_TAG`] characters, a title [`MAX_TITLE`]). Its entry now.
    pub fn set_info(&mut self, id: &str, title: &str, tags: &[String]) -> Result<Entry, String> {
        let id = &self.resolve(id).to_owned();
        let e = self.items.get_mut(id).ok_or("no such item")?;
        e.title = title.trim().chars().take(MAX_TITLE).collect();
        e.tags = tags
            .iter()
            .map(|t| t.trim().chars().take(MAX_TAG).collect::<String>())
            .filter(|t| !t.is_empty())
            .take(MAX_TAGS)
            .collect();
        let e = e.clone();
        self.note("changed", id);
        Ok(e)
    }

    /// Moves item `id` into folder `folder` ("" the library's top, `@NAME/…` an indexed
    /// folder with its write switch on; made if missing), its id kept: "NAME (2)" beside
    /// one of the same name. Refused while anyone holds it in use (a link playing it reads
    /// its old place) unless `confirm` types back its file's name or id, and for an item of
    /// an indexed folder read-only to the library. A recording stays in `Recordings/`
    /// (elsewhere it would be a folder of files), and isn't moved while being made. Its
    /// entry now.
    pub fn move_to(
        &mut self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
    ) -> Result<Entry, String> {
        let (into, folder) = self.folder_place(folder)?;
        let id = &self.resolve(id).to_owned();
        let e = self.items.get(id).cloned().ok_or("no such item")?;
        if !self.may_write(&e.path) {
            return Err(READ_ONLY_SHARE.to_owned() + ": move it there");
        }
        if e.kind == crate::recording::KIND {
            self.not_growing(&e)?;
            if folder != crate::recording::FOLDER {
                return Err(format!(
                    "a recording stays in {}/ (elsewhere it would be a folder of files)",
                    crate::recording::FOLDER
                ));
            }
        }
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        let holders = self.holders(id);
        let typed = confirm.unwrap_or("").trim();
        if !holders.is_empty() && (typed.is_empty() || (typed != name && typed != id)) {
            return Err(format!(
                "in use by {} (moving it anyway needs its name ({name}) or id typed back)",
                holders.join(", ")
            ));
        }
        if e.path.rsplit_once('/').map_or("", |(f, _)| f) == folder {
            return Ok(e);
        }
        // An archived item: its place in the library changes, its object stays where it
        // is in the bucket (its key kept with it). An archived recording's folder (its
        // small files) moves as any recording's, below.
        let folder_here =
            e.kind == crate::recording::KIND && self.full(&e.path).is_some_and(|d| d.is_dir());
        if e.archived.is_some() && !folder_here {
            let path = self.free_path(&folder, &into, &name);
            let Some(mut e) = self.take(id) else {
                return Err("no such item".into());
            };
            e.path = path;
            self.put(e.clone());
            self.note("changed", id);
            return Ok(e);
        }
        std::fs::create_dir_all(&into).map_err(|x| x.to_string())?;
        let to = free_place(&into, &name);
        let from = self.full(&e.path).ok_or("no such folder")?;
        crate::merge::move_file(&from, &to).map_err(|x| x.to_string())?;
        let path = in_folder(&folder, &to);
        let Some(mut e) = self.take(id) else {
            return Err("no such item".into());
        };
        e.path = path;
        self.put(e.clone());
        self.note("changed", id);
        Ok(e)
    }

    /// A library path in folder `folder` (its place on disk `into`) for a file named
    /// `name`: itself, else "NAME (2).EXT"…, free on disk and among the items (an archived
    /// item's place has no file).
    pub(crate) fn free_path(&self, folder: &str, into: &Path, name: &str) -> String {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
            _ => (name.to_owned(), String::new()),
        };
        (1..)
            .map(|n| {
                if n == 1 {
                    name.to_owned()
                } else {
                    format!("{stem} ({n}){ext}")
                }
            })
            .map(|f| (in_folder(folder, &into.join(&f)), into.join(&f)))
            .find(|(path, disk)| !self.paths.contains_key(path) && !disk.exists())
            .map(|(path, _)| path)
            .expect("a free name")
    }

    /// Who holds item `id` in use.
    pub fn holders(&self, id: &str) -> Vec<String> {
        let id = self.resolve(id);
        self.marks
            .iter()
            .filter(|(_, s)| s.contains(id))
            .map(|(h, _)| h.clone())
            .collect()
    }

    /// `holder`'s marks: `set` replaces them all (re-synced after a restart), `add` and
    /// `remove` change some. The holder's marks now.
    ///
    /// Bounded (any machine could grow them without end): only ids of
    /// items here or in the trash are kept, at most [`MAX_MARKS`] a holder and
    /// [`MAX_HOLDERS`] holders.
    pub fn mark(&mut self, holder: &str, how: &str, ids: &[String]) -> Result<usize, String> {
        if holder.is_empty() || holder.len() > MAX_HOLDER_NAME {
            return Err(format!(
                "holder: a name of up to {MAX_HOLDER_NAME} characters"
            ));
        }
        if !self.marks.contains_key(holder) && self.marks.len() >= MAX_HOLDERS && how != "remove" {
            return Err(format!("at most {MAX_HOLDERS} holders"));
        }
        // (An alias marks the item it answers as.)
        let known: Vec<String> = ids
            .iter()
            .map(|id| self.resolve(id))
            .filter(|id| self.items.contains_key(*id) || self.trash.contains_key(*id))
            .map(str::to_owned)
            .collect();
        // Checked before the holder is made (a refused request left an
        // empty holder, and 256 of them shut real holders out).
        let room = {
            let empty = BTreeSet::new();
            let set = self.marks.get(holder).unwrap_or(&empty);
            set.len() + known.iter().filter(|i| !set.contains(*i)).count() <= MAX_MARKS
        };
        match how {
            "set" if known.len() > MAX_MARKS => {
                return Err(format!("at most {MAX_MARKS} marks a holder"));
            }
            "add" if !room => return Err(format!("at most {MAX_MARKS} marks a holder")),
            "set" | "add" | "remove" => {}
            _ => return Err("how: set, add or remove".into()),
        }
        let set = self.marks.entry(holder.to_owned()).or_default();
        match how {
            "set" => *set = known.into_iter().collect(),
            "add" => set.extend(known),
            _ => {
                for id in ids {
                    set.remove(id);
                }
                for id in &known {
                    set.remove(id);
                }
            }
        }
        let n = set.len();
        if n == 0 {
            self.marks.remove(holder);
        }
        Ok(n)
    }

    /// The items `holder` holds in use (by id, in order); none: not a holder.
    pub fn marked_by(&self, holder: &str) -> Vec<String> {
        self.marks
            .get(holder)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The file of library path `path`: in the library's folder, or (`@NAME/…`) in an
    /// indexed folder.
    pub fn full(&self, path: &str) -> Option<PathBuf> {
        match path.strip_prefix('@') {
            Some(rest) => {
                let (name, rel) = rest.split_once('/')?;
                Some(self.roots.get(name)?.path.join(rel))
            }
            None => Some(self.dir.join(path)),
        }
    }
}

/// What a look at the library's folders found ([`look`], [`Index::apply`]).
#[derive(Debug, Default)]
pub struct Look {
    /// Path → (size, time) of every media file.
    pub(super) found: BTreeMap<String, (u64, u64)>,
    /// The library's folders.
    pub(super) folders: Vec<String>,
    /// The recordings among `found`: folders, each one item ([`crate::recording`]).
    pub(super) recordings: BTreeSet<String>,
    /// What was out of reach: a folder as `FOLDER/` (an indexed one `@NAME/`; the
    /// library's own as an empty path), a file as its path ([`out_of_reach`]).
    pub(super) unreachable: Vec<String>,
}

/// Whether the item at `path` is in `u`, a part of the library out of reach ([`Look`]):
/// `u` itself, or under it when it is a folder.
pub(super) fn out_of_reach(path: &str, u: &str) -> bool {
    path == u || ((u.is_empty() || u.ends_with('/')) && path.starts_with(u))
}

impl Look {
    /// The library's folders it found ("Sunday", "Backgrounds/Easter").
    pub fn folders(&self) -> &[String] {
        &self.folders
    }
}

/// Looks at the library's folder `dir` and its indexed folders `roots` (no index held:
/// a big folder or a slow share takes a while). None when the library's own folder is out
/// of reach (a drive not mounted yet): nothing changed then, not every item gone (their
/// ids and marks would be lost).
pub fn look(dir: &Path, roots: &BTreeMap<String, Root>) -> Option<Look> {
    if !dir.is_dir() {
        return None;
    }
    let mut l = Look::default();
    walk(
        dir,
        dir,
        &mut l.found,
        Some((&mut l.folders, &mut l.recordings)),
        "",
        &mut l.unreachable,
        crate::filekinds::OWN_FOLDER_ALL_FILES,
    );
    for (name, root) in roots {
        let all = root.all_files;
        let root = &root.path;
        // (One with nothing in it at all is taken for a share not mounted, an empty mount
        // point, rather than for every file deleted: its items are kept as they were.)
        if !root.is_dir() || empty_dir(root) {
            l.unreachable.push(format!("@{name}/"));
            continue;
        }
        let mut here = BTreeMap::new();
        let prefix = format!("@{name}/");
        walk(
            root,
            root,
            &mut here,
            None,
            &prefix,
            &mut l.unreachable,
            all,
        );
        l.found
            .extend(here.into_iter().map(|(p, v)| (format!("@{name}/{p}"), v)));
    }
    l.folders.sort();
    Some(l)
}

/// The library's files under `at` (shown names only; not the metadata folder; media only
/// unless `all_files`, [`crate::filekinds::taken`]): path → (size, time); its folders
/// and its recordings into `own` when given (the library's own folder: a recording, a
/// folder in `Recordings/` with a `session.json`, is one entry with its folder's bytes
/// and newest time, nothing in it looked at). (Links are not followed.)
/// What can't be read now goes into `unreachable`, each path after `prefix` ([`Look`]):
/// a folder that failed to list was taken as empty, and every item in it removed with
/// its id, for a share's error of a moment.
pub(super) fn walk(
    root: &Path,
    at: &Path,
    out: &mut BTreeMap<String, (u64, u64)>,
    mut own: Option<(&mut Vec<String>, &mut BTreeSet<String>)>,
    prefix: &str,
    unreachable: &mut Vec<String>,
    all_files: bool,
) {
    let this = match rel(root, at) {
        Some(p) => format!("{prefix}{p}/"),
        None => prefix.to_owned(),
    };
    let Ok(rd) = std::fs::read_dir(at) else {
        unreachable.push(this);
        return;
    };
    for e in rd {
        let Ok(e) = e else {
            // (Which entry is unknown: the whole folder kept.)
            unreachable.push(this.clone());
            continue;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if !crate::filekinds::shown_name(&name) {
            continue;
        }
        let Ok(m) = e.metadata() else {
            // (A file or a folder: kept as either.)
            if let Some(p) = rel(root, &e.path()) {
                unreachable.push(format!("{prefix}{p}"));
                unreachable.push(format!("{prefix}{p}/"));
            }
            continue;
        };
        if m.is_dir() {
            if let Some((f, recs)) = own.as_mut()
                && let Some(p) = rel(root, &e.path())
            {
                if crate::recording::item_path(&p) && crate::recording::is_recording(&e.path()) {
                    match crate::recording::stat(&e.path()) {
                        Ok(st) => {
                            out.insert(p.clone(), st);
                        }
                        Err(_) => unreachable.push(p.clone()),
                    }
                    recs.insert(p);
                    continue;
                }
                f.push(p);
            }
            walk(
                root,
                &e.path(),
                out,
                own.as_mut().map(|(f, r)| (&mut **f, &mut **r)),
                prefix,
                unreachable,
                all_files,
            );
        } else if m.is_file()
            && crate::filekinds::taken(&name, all_files)
            && let Some(p) = rel(root, &e.path())
        {
            out.insert(p, (m.len(), mtime_of(&m)));
        }
    }
}

/// The SHA-256 of the file at `path` (64 hex digits), read at most `bytes_per_s` (0: as
/// fast as it goes): background hashing must not stall a disk others use.
pub fn sha256_of(path: &Path, bytes_per_s: u64) -> io::Result<String> {
    sha256_of_until(
        path,
        bytes_per_s,
        &std::sync::atomic::AtomicBool::new(false),
    )
}

/// [`sha256_of`], given up (`Interrupted`) once `stop` is set: the library stopping
/// doesn't wait for a big file's hash.
pub fn sha256_of_until(
    path: &Path,
    bytes_per_s: u64,
    stop: &std::sync::atomic::AtomicBool,
) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let start = std::time::Instant::now();
    let mut done = 0u64;
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        done += n as u64;
        if bytes_per_s > 0 {
            let due = std::time::Duration::from_secs_f64(done as f64 / bytes_per_s as f64);
            if let Some(wait) = due.checked_sub(start.elapsed()) {
                std::thread::sleep(wait.min(std::time::Duration::from_millis(200)));
            }
        }
    }
    Ok(idn_common::hex::hex(&h.finalize()))
}
