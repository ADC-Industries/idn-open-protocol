//! What a step given up on an indexed folder's disk ([`Index::reached`]) did after all, once the
//! folder answered: taken up before the folder is looked at again ([`Index::settle_late`]), as
//! an open of the library takes up what a stop in the middle of a change left. (The look alone
//! found a file moved into the trash gone, with nothing in the trash to put back, and one moved
//! out of it as a new item, under a new id.)

use super::*;

/// A move given up, by what it was made for.
#[derive(Debug, Clone)]
pub(crate) enum Late {
    /// An item's file into the trash: what the trash is to list then.
    Trashed(Trashed),
    /// The file of item `drop` into the trash, merged into item `keep` by `by`.
    Merged {
        keep: String,
        drop: Entry,
        by: String,
    },
    /// The bytes item `was` had into the trash as version `kept`, for others to take their
    /// place.
    Version { kept: Replaced, was: Entry },
    /// The file of `t` out of the trash to library path `to`, put back as `how` says
    /// ([`Index::restore_as`]; "": as an ordinary one).
    Back {
        t: Trashed,
        how: &'static str,
        to: String,
    },
    /// The bytes of version `version` out of the trash to the place of the item at library path
    /// `to`.
    Given { version: String, to: String },
}

/// The indexed folders a step was given up on since they were last put right, and the moves
/// among those steps, each with its folder's name. (Not kept in the file: the next open looks
/// for what they did by itself.)
#[derive(Debug, Default)]
pub(crate) struct LateSteps {
    pub(super) folders: BTreeSet<String>,
    moves: VecDeque<(String, Late)>,
}

/// The size and time of what is at `at`, a recording's folder or a file.
fn stat_of(at: &Path, recording: bool) -> Option<(u64, u64)> {
    if recording {
        return crate::recording::stat(at).ok();
    }
    let m = std::fs::metadata(at).ok()?;
    m.is_file().then(|| (m.len(), mtime_of(&m)))
}

/// Whether what has size and time `at` is trashed item `e`'s. (A recording's folder has another
/// time once anything in it was read or moved.)
fn is_its(e: &Entry, at: (u64, u64)) -> bool {
    at.0 == e.size && (e.kind == crate::recording::KIND || at.1 == e.mtime)
}

impl Index {
    /// The move of the thing at library path `path` failed with `e`: when it was given up, what
    /// it was for is kept until its folder answers.
    pub(crate) fn note_late(&self, e: &io::Error, path: &str, what: Late) {
        let name = path.strip_prefix('@').and_then(|p| p.split_once('/'));
        if e.kind() == io::ErrorKind::TimedOut
            && let Some((name, _)) = name
        {
            let mut late = self.late.borrow_mut();
            late.folders.insert(name.to_owned());
            late.moves.push_back((name.to_owned(), what));
        }
    }

    /// Whether a step was given up whose folder hasn't been put right since.
    pub(crate) fn has_late(&self) -> bool {
        !self.late.borrow().folders.is_empty()
    }

    /// The indexed folders a step was given up on put right, those that answer again and whose
    /// step has ended: what it did after all is taken up as what it was for, then what an open
    /// takes up. Whether anything changed. (Asked first whether they are there:
    /// [`answered`](Self::answered).)
    pub(crate) fn settle_late(&mut self) -> bool {
        let names: Vec<String> = self.late.borrow().folders.iter().cloned().collect();
        let mut changed = false;
        for name in names {
            let Some(at) = self.roots.get(&name).map(|r| r.path.clone()) else {
                // (No longer indexed.)
                let mut late = self.late.borrow_mut();
                late.folders.remove(&name);
                late.moves.retain(|(n, _)| *n != name);
                continue;
            };
            let prefix = format!("@{name}/");
            if self.out(&name).is_none()
                && !reach::left_hanging(&at)
                && self.share_here(&prefix).is_ok()
            {
                changed |= self.settle_folder(&name, &at);
            }
        }
        changed
    }

    /// Indexed folder `name`, at `at`, put right ([`settle_late`](Self::settle_late)).
    fn settle_folder(&mut self, name: &str, at: &Path) -> bool {
        let (mut its, others): (VecDeque<_>, VecDeque<_>) =
            std::mem::take(&mut self.late.borrow_mut().moves)
                .into_iter()
                .partition(|(n, _)| n == name);
        self.late.borrow_mut().moves = others;
        let mut n = 0;
        while let Some((_, l)) = its.front() {
            let l = l.clone();
            match self.settle(&l) {
                Ok(did) => n += usize::from(did),
                // (It hangs again: the rest once it answers.)
                Err(_) => {
                    self.late.borrow_mut().moves.append(&mut its);
                    return n > 0;
                }
            }
            its.pop_front();
        }
        if n > 0 {
            idn_open_protocol::log::log(&format!(
                "library: {n} changes given up on the indexed folder {name} had been made after \
                 all: taken up"
            ));
        }
        self.late.borrow_mut().folders.remove(name);
        let mut changed = n > 0;
        changed |= self.take_in_aside_note();
        changed |= self.take_in_trash_left(Some(name));
        changed |= self.take_in_put_back(Some(name));
        if reach::left_hanging(at) {
            self.late.borrow_mut().folders.insert(name.to_owned());
        }
        changed
    }

    /// Whether anything is at the place `at`; an error: its indexed folder doesn't answer.
    fn is_there(&self, at: &Path) -> io::Result<bool> {
        let p = at.to_owned();
        self.reached(&[at], move || Ok(p.symlink_metadata().is_ok()))
    }

    /// Whether the file of the thing at library path `path` is in the trash, in the folder of
    /// `id`, and whether one is at its place. (The trash's folder removed when it is empty.)
    fn trash_and_place(&self, path: &str, id: &str) -> io::Result<(bool, bool)> {
        let dir = self.trashed_at(path, id);
        let in_trash = self.is_there(&dir.join(crate::merge::file_name(path)))?;
        if !in_trash {
            self.remove_empty(&dir);
        }
        let at_place = match self.full(path) {
            Some(p) => self.is_there(&p)?,
            None => false,
        };
        Ok((in_trash, at_place))
    }

    /// Item `id` as it is now, here or kept aside, no longer either.
    fn no_more_here(&mut self, id: &str) -> Option<Entry> {
        let here = self.take(id);
        let aside = self.gone.iter().position(|(g, ..)| g.id == id);
        let aside = aside.and_then(|i| self.gone.remove(i));
        here.or(aside.map(|(e, ..)| e))
    }

    /// What the move `l` did after all taken up, if it was made: whether it was.
    fn settle(&mut self, l: &Late) -> io::Result<bool> {
        match l {
            Late::Trashed(t) => {
                let id = t.entry.id.as_str();
                if self.trash.contains_key(id)
                    || self.trash_and_place(&t.entry.path, id)? != (true, false)
                {
                    return Ok(false);
                }
                self.list_late(t);
            }
            Late::Merged { keep, drop, by } => {
                let id = drop.id.as_str();
                if self.trash.contains_key(id)
                    || self.trash_and_place(&drop.path, id)? != (true, false)
                {
                    return Ok(false);
                }
                let keep = self.resolve(keep).to_owned();
                if keep != drop.id && self.items.contains_key(&keep) {
                    if !self.items.contains_key(id) {
                        // (Found gone by a look since.)
                        let e = self.no_more_here(id).unwrap_or_else(|| drop.clone());
                        self.put(e);
                    }
                    self.merged_into(&keep, drop, by);
                    self.note("changed", &keep);
                } else {
                    self.list_late(&Trashed {
                        entry: drop.clone(),
                        at: idn_common::epoch::secs(),
                        by: by.clone(),
                        merged: None,
                    });
                }
            }
            Late::Version { kept, was } => {
                match self.trash_and_place(&was.path, &kept.id)? {
                    (true, false) => {}
                    (true, true) => return Ok(false),
                    // (Its bytes are back at their place, or never left it.)
                    (false, true) => return Ok(self.replaced.remove(&kept.id).is_some()),
                    // (Or they were given to the item in the trash.)
                    (false, false) => {
                        let id = was.id.as_str();
                        if self.trash.contains_key(id) || !self.trash_and_place(&was.path, id)?.0 {
                            return Ok(false);
                        }
                        self.replaced.remove(&kept.id);
                        self.list_late(&Trashed {
                            entry: was.clone(),
                            at: idn_common::epoch::secs(),
                            by: kept.by.clone(),
                            merged: None,
                        });
                        return Ok(true);
                    }
                }
                // (The item goes into the trash with them; while it can't, they are its
                // version.)
                self.replaced.insert(kept.id.clone(), kept.clone());
                let d = self.trashed_at(&was.path, &kept.id);
                let e = self.no_more_here(&was.id).unwrap_or_else(|| was.clone());
                self.put(e.clone());
                self.keep_what_it_had(&e, Some(&kept.id), &d, &kept.by, "");
            }
            Late::Back { t, how, to } => return self.settle_back(t, how, to),
            Late::Given { version, to } => {
                let Some(r) = self.replaced.get(version) else {
                    return Ok(false);
                };
                let placed = match self.full(to) {
                    Some(p) => self.is_there(&p)?,
                    None => false,
                };
                if !placed || self.version_file(r)?.is_some() {
                    return Ok(false);
                }
                self.replaced.remove(version);
            }
        }
        Ok(true)
    }

    /// `t`, whose file is in the trash's folder, listed there with what the item has now.
    fn list_late(&mut self, t: &Trashed) {
        let id = t.entry.id.clone();
        let entry = self.no_more_here(&id).unwrap_or_else(|| t.entry.clone());
        self.trash
            .insert(id.clone(), Trashed { entry, ..t.clone() });
        self.note("removed", &id);
    }

    /// Trashed item `t`, whose file was moved to library path `to` after all, put back as `how`
    /// says ([`Late::Back`]). Whether it was moved.
    fn settle_back(&mut self, t: &Trashed, how: &str, to: &str) -> io::Result<bool> {
        let id = t.entry.id.as_str();
        if !self.trash.contains_key(id) || self.trash_and_place(&t.entry.path, id)?.0 {
            return Ok(false);
        }
        let Some(place) = self.full(to) else {
            return Ok(false);
        };
        let recording = t.entry.kind == crate::recording::KIND;
        let p = place.clone();
        let at = self.reached(&[&place], move || Ok(stat_of(&p, recording)))?;
        if !at.is_some_and(|at| is_its(&t.entry, at)) {
            return Ok(false);
        }
        // (Taken in as a new item by a look since.)
        if let Some(other) = self.by_path(to).map(|e| e.id.clone()) {
            self.take(&other);
            self.note("removed", &other);
        }
        let to = to.to_owned();
        let done = match (how, &t.merged) {
            ("new", _) => self.back_as_new(t, to).map(drop),
            ("unmerge", Some(had)) => self.unmerged(t, had, to).map(drop),
            _ => {
                self.back_from_trash(t, to);
                Ok(())
            }
        };
        Ok(done.is_ok())
    }

    /// The deleted items whose file isn't in the trash any more but at the place it is put back
    /// at, where nothing lists it: put back, with their ids. A stop, or an index that couldn't be
    /// written, between a file's move back and that write; in indexed folder `only` alone, if
    /// given. Whether there were any. Before the folder is looked at. (The file came in as a new
    /// item, and the trash kept one with nothing to put back.) Not one merged into another: how
    /// it was to come back isn't known. One of a share that doesn't answer is left.
    pub(crate) fn take_in_put_back(&mut self, only: Option<&str>) -> bool {
        /// The names looked at for one file: its own, then "NAME (2)"….
        const NAMES: u32 = 20;
        /// One deleted item to look for.
        struct Sought {
            entry: Entry,
            /// Where the trash may hold its file.
            trashed: Vec<PathBuf>,
            /// The places it may be at: on disk, and in the library.
            places: Vec<(PathBuf, String)>,
        }
        let mut sought: BTreeMap<String, Vec<Sought>> = BTreeMap::new();
        for t in self.trash.values() {
            let e = &t.entry;
            let root = e
                .path
                .strip_prefix('@')
                .and_then(|p| p.split_once('/'))
                .map(|(n, _)| n);
            if t.merged.is_some()
                || e.archived.is_some()
                || only.is_some_and(|n| root != Some(n))
                || root.is_some_and(|n| self.roots.get(n).is_none_or(|r| !r.write))
            {
                continue;
            }
            let (folder, name) = e.path.rsplit_once('/').unwrap_or(("", &e.path));
            let share = root.and_then(|n| self.roots.get(n)).map(|r| &r.path);
            let trashed = std::iter::once(&self.dir)
                .chain(share)
                .map(|d| d.join(META_DIR).join(TRASH_DIR).join(&e.id).join(name))
                .collect();
            let places = (1..=NAMES)
                .map(|i| idn_common::fsutil::numbered_name(name, i))
                .map(|n| match folder {
                    "" => n,
                    f => format!("{f}/{n}"),
                })
                .filter(|p| !self.paths.contains_key(p))
                .filter_map(|p| Some((self.full(&p)?, p)))
                .collect();
            let prefix = root.map_or(String::new(), |n| format!("@{n}/"));
            sought.entry(prefix).or_default().push(Sought {
                entry: e.clone(),
                trashed,
                places,
            });
        }
        let mut n = 0;
        for (prefix, sought) in sought {
            let found = self.on_disk(&prefix, move |steps: &reach::Steps| {
                let look = |s: Sought| {
                    if s.trashed.iter().any(|t| t.symlink_metadata().is_ok()) {
                        return None;
                    }
                    let recording = s.entry.kind == crate::recording::KIND;
                    for (at, path) in s.places {
                        // (Put back at the first name that was free.)
                        if is_its(&s.entry, stat_of(&at, recording)?) {
                            return Some((s.entry.id, path));
                        }
                    }
                    None
                };
                sought
                    .into_iter()
                    .take_while(|_| steps.one())
                    .filter_map(look)
                    .collect::<Vec<_>>()
            });
            for (id, path) in found.into_iter().flatten() {
                // (Two of the same file: the first has the place.)
                if !self.paths.contains_key(&path)
                    && let Some(t) = self.trash.get(&id).cloned()
                {
                    self.back_from_trash(&t, path);
                    n += 1;
                }
            }
        }
        if n > 0 {
            idn_open_protocol::log::log(&format!(
                "library: {n} files put back from the trash before a stop listed again"
            ));
        }
        n > 0
    }
}
