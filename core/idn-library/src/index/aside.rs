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
            let moved = self
                .trashed_at(&e.path, &e.id)
                .join(name)
                .symlink_metadata()
                .is_ok();
            // (At its place still: cut while it was copied to another disk.)
            let still = self
                .full(&e.path)
                .and_then(|p| std::fs::metadata(p).ok())
                .is_some_and(|m| m.is_dir() || (m.len(), mtime_of(&m)) == (e.size, e.mtime));
            if !moved || still || self.trash.contains_key(&e.id) {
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
}
