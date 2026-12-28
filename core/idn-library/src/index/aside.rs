//! Files put aside many at a time, for a copy's files to take their places
//! ([`LibraryServer::put_aside_all`](crate::server::LibraryServer::put_aside_all)): the
//! index is written once for all of them. What the trash is to hold is noted beside the
//! index first ([`NOTE_FILE`]), so a stop between the moves and that write loses nothing:
//! the next open of the library lists the files moved as the trash's
//! ([`Index::take_in_aside_note`]).

use super::*;

/// The note in the library's [`META_DIR`]: the trash's entries of the files being put
/// aside now, as JSON. There only until the index is written.
pub(crate) const NOTE_FILE: &str = "aside.json";

/// Item `e`'s file on its own, as the trash holds it under `id` once put aside: not
/// attached to another item, no program's data, which belong to the item kept aside.
pub(super) fn file_alone(e: &Entry, id: &str) -> Entry {
    Entry {
        id: id.to_owned(),
        path: e.path.clone(),
        size: e.size,
        mtime: e.mtime,
        sha256: e.sha256.clone(),
        added: e.added,
        title: e.title.clone(),
        tags: e.tags.clone(),
        kind: e.kind.clone(),
        font: e.font.clone(),
        unsettled: e.unsettled && e.sha256.is_some(),
        ..Default::default()
    }
}

/// A file in a trash's folder that nothing lists ([`Index::take_in_trash_left`]).
struct LeftFile {
    id: String,
    name: String,
    recording: bool,
    /// Its size and time (a recording's folder's), when they can be read.
    at: Option<(u64, u64)>,
}

impl LeftFile {
    /// The one in `dir`, the trash's folder of the id `id`, when that was last changed
    /// `settled` seconds before `now` or earlier. `None`: nothing whole in it (a copy cut part
    /// way, its original still at its place).
    fn of(dir: &Path, id: String, settled: u64, now: u64) -> Option<LeftFile> {
        // (Not a link's folder.)
        let m = std::fs::symlink_metadata(dir).ok()?;
        if !m.is_dir() || mtime_of(&m).saturating_add(settled) > now {
            return None;
        }
        let (name, file) = std::fs::read_dir(dir).ok()?.flatten().find_map(|f| {
            let name = f.file_name().into_string().ok()?;
            crate::filekinds::shown_name(&name).then(|| (name, f.path()))
        })?;
        let recording = crate::recording::is_recording(&file);
        let at = if recording {
            crate::recording::stat(&file).ok()
        } else {
            std::fs::metadata(&file)
                .ok()
                .map(|m| (m.len(), mtime_of(&m)))
        };
        Some(LeftFile {
            id,
            name,
            recording,
            at,
        })
    }
}

impl Index {
    fn aside_note(&self) -> PathBuf {
        self.dir.join(META_DIR).join(NOTE_FILE)
    }

    /// The note as it is on the disk (none, or one that can't be read: empty).
    fn aside_noted(&self) -> Vec<Value> {
        std::fs::read(self.aside_note())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// `files` (each a library path, and whether a copy's file takes its place) about to be
    /// put aside by `by`: noted on the disk. An id free for each one's own entry in the
    /// trash ([`Index::put_aside_as`]; one deleted as an item keeps its own), or why
    /// nothing was noted. (Those of an earlier note still there stay in it: the index
    /// could not be written since.)
    pub(crate) fn note_aside(
        &self,
        files: &[(&str, bool)],
        by: &str,
    ) -> (Vec<String>, io::Result<()>) {
        let gone: HashSet<&str> = self.gone.iter().map(|(e, ..)| e.id.as_str()).collect();
        let free_id = || loop {
            let id = new_id();
            if !self.known(&id) && !gone.contains(id.as_str()) {
                break id;
            }
        };
        let at = idn_common::epoch::secs();
        let trashed = |entry: Entry| {
            Trashed {
                entry,
                at,
                by: by.to_owned(),
                merged: None,
            }
            .to_json()
        };
        let mut ids = Vec::with_capacity(files.len());
        let mut note = self.aside_noted();
        for (path, coming) in files {
            let id = free_id();
            if let Some(e) = self.by_path(path) {
                if *coming {
                    note.push(trashed(file_alone(e, &id)));
                } else {
                    // (What is attached to an item goes to the trash with it.)
                    let with = self.attached.get(&e.id).into_iter().flatten();
                    let with = with.filter_map(|a| self.items.get(a));
                    note.extend(std::iter::once(e).chain(with).cloned().map(&trashed));
                }
            }
            ids.push(id);
        }
        let wrote = if note.is_empty() {
            Ok(())
        } else {
            idn_common::fsutil::write_private(
                &self.aside_note(),
                Value::Array(note).to_string().as_bytes(),
            )
        };
        (ids, wrote)
    }

    /// The index is written: the note is needed no more.
    pub(crate) fn forget_aside_note(&self) {
        let note = self.aside_note();
        if let Err(e) = std::fs::remove_file(&note)
            && e.kind() != io::ErrorKind::NotFound
        {
            idn_open_protocol::log::log(&format!("library: {}: {e}", note.display()));
        }
    }

    /// The files a stop left moved into the trash and not listed there (the note says
    /// which) listed as the trash's; one still at its place is left as it is, as is one
    /// the trash lists already. Whether there were any. Then, once the index is written:
    /// [`forget_aside_note`](Self::forget_aside_note).
    pub(crate) fn take_in_aside_note(&mut self) -> bool {
        let mut n = 0;
        for t in self.aside_noted().iter().filter_map(Trashed::from_json) {
            let e = &t.entry;
            let name = e.path.rsplit('/').next().unwrap_or(&e.path);
            let in_trash = self.trashed_at(&e.path, &e.id).join(name);
            let (at, was) = (self.full(&e.path), (e.size, e.mtime));
            let went = self.on_disk(&e.path, move |_| {
                // (At its place still: cut while it was copied to another disk.)
                let still = at
                    .and_then(|p| std::fs::metadata(p).ok())
                    .is_some_and(|m| m.is_dir() || (m.len(), mtime_of(&m)) == was);
                in_trash.symlink_metadata().is_ok() && !still
            });
            // (One of an indexed folder out of reach: found in the trash's folder at a later
            // open, [`take_in_trash_left`](Self::take_in_trash_left).)
            if went != Some(true) || self.trash.contains_key(&e.id) {
                continue;
            }
            // (Deleted as an item: no longer one. One whose file alone was put aside is
            // found gone by the next look, and kept aside.)
            let id = e.id.clone();
            self.take(&id);
            self.gone.retain(|(g, ..)| g.id != id);
            self.trash.insert(id.clone(), t);
            self.note("removed", &id);
            n += 1;
        }
        if n > 0 {
            idn_open_protocol::log::log(&format!(
                "library: {n} files put aside before a stop listed in the trash"
            ));
        }
        n > 0
    }

    /// The files in the trash's folders (the library's, and each share's whose index is kept
    /// on it) that neither the trash nor the versions list, listed in the trash: a stop, or an
    /// index that couldn't be written, between a file's move there and that write. (They
    /// stayed for ever, seen by no one.) As the item it was, when the index still has it and
    /// its file is gone; else as a file not known. Of indexed folder `only` alone, if given.
    /// Whether there were any. Before the folder is looked at. A share out of reach, or that doesn't answer, is left for the next open. (One
    /// that hung was asked whether it is mounted, and the library never opened.)
    pub(crate) fn take_in_trash_left(&mut self, only: Option<&str>) -> bool {
        /// One moved into a share's trash since may be another server's, not written yet.
        const SETTLED: u64 = 600;
        let now = idn_common::epoch::secs();
        let mut trashes = Vec::new();
        if only.is_none() {
            trashes.push((String::new(), self.dir.join(META_DIR).join(TRASH_DIR), 0));
        }
        for n in self.shared_roots() {
            if only.is_some_and(|o| o != n) {
                continue;
            }
            if let Some(r) = self.roots.get(&n) {
                let dir = r.path.join(META_DIR).join(TRASH_DIR);
                trashes.push((format!("@{n}/"), dir, SETTLED));
            }
        }
        let mut n = 0;
        for (prefix, trash, settled) in trashes {
            let names = self.on_disk(&prefix, {
                let trash = trash.clone();
                move |steps: &reach::Steps| {
                    std::fs::read_dir(trash)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .take_while(|_| steps.one())
                        .filter_map(|d| d.file_name().into_string().ok())
                        .collect::<Vec<_>>()
                }
            });
            let unlisted: Vec<String> = names
                .into_iter()
                .flatten()
                .filter(|id| {
                    is_id(id)
                        && !self.trash.contains_key(id)
                        && !self.replaced.contains_key(id)
                        && !self.aliases.contains_key(id)
                })
                .collect();
            if unlisted.is_empty() {
                continue;
            }
            let left = self.on_disk(&prefix, move |steps: &reach::Steps| {
                unlisted
                    .into_iter()
                    .take_while(|_| steps.one())
                    .filter_map(|id| LeftFile::of(&trash.join(&id), id, settled, now))
                    .collect::<Vec<_>>()
            });
            for f in left.into_iter().flatten() {
                if self.list_left(&prefix, f, now) {
                    n += 1;
                }
            }
        }
        if n > 0 {
            idn_open_protocol::log::log(&format!(
                "library: {n} files left in the trash by a stop listed there"
            ));
        }
        n > 0
    }

    /// The file `f` in a trash's folder listed in the trash
    /// ([`take_in_trash_left`](Self::take_in_trash_left)); `prefix`: its share's. Whether it
    /// was: not an item's still at its place, or whose place can't be looked at now.
    fn list_left(&mut self, prefix: &str, f: LeftFile, now: u64) -> bool {
        let id = f.id.as_str();
        let was = self.items.get(id).cloned();
        let aside = self.gone.iter().find(|(g, ..)| g.id == id);
        let entry = match was.or_else(|| aside.map(|(g, ..)| g.clone())) {
            Some(e) => {
                if e.archived.is_some() || !e.path.ends_with(&f.name) {
                    return false;
                }
                let at = self.full(&e.path);
                let there = self.on_disk(&e.path, move |_| at.is_some_and(|p| p.exists()));
                if there != Some(false) {
                    return false;
                }
                e
            }
            None => {
                let Some((size, mtime)) = f.at else {
                    return false;
                };
                // (A recording goes back where recordings are.)
                let folder = if f.recording && prefix.is_empty() {
                    format!("{}/", crate::recording::FOLDER)
                } else {
                    prefix.to_owned()
                };
                let path = format!("{folder}{}", f.name);
                let mut e = Entry::new(id.to_owned(), path, size, mtime);
                if f.recording {
                    e.kind = crate::recording::KIND.to_owned();
                }
                e
            }
        };
        self.take(id);
        self.gone.retain(|(g, ..)| g.id != id);
        self.trash.insert(
            id.to_owned(),
            Trashed {
                entry,
                at: now,
                by: "?".to_owned(),
                merged: None,
            },
        );
        self.note("removed", id);
        true
    }
}
