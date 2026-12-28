//! A copy of the library (a backup's) put back into the open library: its files' places,
//! its items expected back with their files, its sets, and what is kept per item beside
//! the index (facts, thumbnails, preview copies, transcripts).

use super::*;
use std::collections::BTreeSet;

/// A file of a copy's [`META_DIR`] kept per item.
enum SideFile<'a> {
    /// A transcript of the item with this id.
    Transcript(&'a str),
    /// A thumbnail or a preview copy, by its item's [`crate::id_hash`].
    Picture(&'a str),
    /// The prober's facts, of all items.
    Facts,
}

/// The side file `path` of a copy is (from the library's folder), if it is one.
fn side_file(path: &str) -> Option<SideFile<'_>> {
    let rest = path.strip_prefix(META_DIR)?.strip_prefix('/')?;
    if rest == FACTS_FILE {
        return Some(SideFile::Facts);
    }
    let (dir, name) = rest.split_once('/')?;
    let hash = |ending: &str| {
        name.strip_suffix(ending)
            .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(SideFile::Picture)
    };
    match dir {
        // (`ID.LANG.json`, and `ID.track-K.LANG.json`.)
        crate::transcripts::ITEMS_DIR => {
            let (id, lang) = name.strip_suffix(".json")?.split_once('.')?;
            (index::is_id(id) && !lang.is_empty() && !lang.contains('/'))
                .then_some(SideFile::Transcript(id))
        }
        crate::THUMBS_DIR => hash(".jpg"),
        crate::proxy::DIR => hash(".mp4"),
        _ => None,
    }
}

impl LibraryServer {
    /// A free place beside library path `path` (`FOLDER/NAME.EXT`, `/` between folders):
    /// itself, else "NAME (2).EXT"…, free on disk and among the items (never an archived
    /// item's place, which has no file). A path that is not a library path (empty, `..`,
    /// an indexed folder not here) is answered as it is. (Places it answers are not held:
    /// one asked again before a file is there is answered again.)
    pub fn free_place_for(&self, path: &str) -> String {
        self.index
            .lock_ok()
            .free_place_for(path)
            .unwrap_or_else(|| path.to_owned())
    }

    /// The item at library path `path` put aside for a copy's file to take its place
    /// ([`Index::put_aside`]): its file into the trash as an entry of its own under a new
    /// id (by `by`), restorable as any deleted item; the item kept aside with its id, so
    /// [`expect_back`](Self::expect_back) called next with the copy's item at that place
    /// gives the copy's file that id again (with the copy's title, tags and data; its
    /// sets keep it). Put aside even while held in use. Refused, saying why, when no item
    /// is at `path`, or it is archived (no file here), protected, a recording being made,
    /// or in an indexed folder read-only to the library. The trash's new entry's id.
    pub fn put_aside(&self, path: &str, by: &str) -> Result<String, String> {
        self.may_change()?;
        let copies = self.copied(|ix| {
            ix.by_path(path)
                .map_or_else(Vec::new, |e| ix.to_trash(&e.id))
        });
        let mut ix = self.index.lock_ok();
        let r = ix.with_copies(copies, |ix| ix.put_aside(path, by));
        if r.is_ok() {
            self.saved(&ix);
        }
        r
    }

    /// `files` put aside at once for a restore, by `by`, the index written once for them
    /// all: each a library path, and whether a copy's file takes its place
    /// ([`put_aside`](Self::put_aside)) or not (its item deleted, with what is attached to
    /// it, although held in use). What came of each, in their order; `None`: no item is
    /// at that path (any more: one attached to an item before it went with that one), and
    /// nothing was done. The folder is not looked at: [`rescan`](Self::rescan) first.
    /// While the library's disk is away each is refused.
    ///
    /// Stopped at any point (a power cut), each file is at its place, or in the trash and
    /// listed there once the library is open again.
    pub fn put_aside_all(
        &self,
        files: &[(&str, bool)],
        by: &str,
    ) -> Vec<Option<Result<(), String>>> {
        if let Err(away) = self.may_change() {
            return files.iter().map(|_| Some(Err(away.clone()))).collect();
        }
        let copies = self.copied(|ix| {
            let ids = files.iter().filter_map(|(path, _)| ix.by_path(path));
            ids.flat_map(|e| ix.to_trash(&e.id)).collect()
        });
        let mut ix = self.index.lock_ok();
        let (ids, noted) = ix.note_aside(files, by);
        if let Err(e) = &noted {
            // (Each written as it is moved, then.)
            idn_open_protocol::log::log(&format!(
                "library: what is put aside can't be noted, so one at a time: {e}"
            ));
        }
        let mut out = Vec::with_capacity(files.len());
        ix.with_copies(copies, |ix| {
            for ((path, coming), new) in files.iter().zip(ids) {
                let Some(id) = ix.by_path(path).map(|e| e.id.clone()) else {
                    out.push(None);
                    continue;
                };
                let r = if *coming {
                    ix.put_aside_as(path, by, new).map(|_| ())
                } else {
                    // (Held in use or not: the restore was asked for.)
                    ix.delete_in_use(&id, by, &id).map(|_| ())
                };
                if noted.is_err() && r.is_ok() {
                    self.saved(ix);
                }
                out.push(Some(r));
            }
        });
        // (Kept while a move given up may still be made.)
        if noted.is_ok() && self.saved_whether(&ix) && !ix.has_late() {
            ix.forget_aside_note();
        }
        out
    }

    /// The items of a copy of the library expected back with their files
    /// ([`Index::expect_back`]): `readable` is the copy's index in its readable form
    /// ([`index::readable_index`], `.library/index-readable.json` in a backup), `files`
    /// the files coming, each as (its path in the copy's index, its path here). A file
    /// inside a recording's folder brings the recording back: put its `session.json`
    /// first, so the folder is a recording to the first look that finds it. An archived
    /// one comes back archived.
    ///
    /// The copy's archived items are items here at once, archived as they were, none of
    /// `files` needed ([`ExpectedBack::archived`](index::ExpectedBack::archived)): they are
    /// read from this library's archive once it is set to the same location and folder, and
    /// their objects are never deleted by this library (another may have the same items).
    ///
    /// An archived recording of the copy whose place has only its small files, come in
    /// before as a recording with no sound under another id, takes that place
    /// ([`ExpectedBack::put_right`](index::ExpectedBack::put_right)): that id answers as it
    /// from then on. One with another item at its place, or one that can't be told, is
    /// left with why ([`ExpectedBack::left`](index::ExpectedBack::left)).
    ///
    /// Call it before the files are in their places. Each item expected comes back as
    /// itself (its id, title, tags, kind, programs' data, SHA-256, when it came in) when a
    /// look at the folder ([`rescan`](Self::rescan), or the background's every
    /// [`RESCAN_EVERY`]) finds a file at its place here with the size and time
    /// [`ExpectedBack::times`](index::ExpectedBack::times) gives; so write each file under
    /// a name the library doesn't take (a leading `.`, or ending `.part`), give it that
    /// time, then rename it into its place. One found otherwise is a new item, until its
    /// SHA-256 is worked out: the item's again then, when the copy knew it. (A recording is
    /// itself at its place whatever is in it yet.) Each is expected for
    /// [`index::EXPECTED_KEPT_S`]; kept in the index's files meanwhile.
    ///
    /// Refused, nothing expected, while the library's disk is away.
    pub fn expect_back(
        &self,
        readable: &Value,
        files: &[(String, String)],
    ) -> Result<index::ExpectedBack, String> {
        self.may_change()?;
        let busy = self.busy();
        // (Only read lately is not in use here: no file is moved.)
        let in_use = |id: &str, dir: &Path| {
            if busy.arriving.contains(id) {
                return Some("new bytes are coming in for it".to_owned());
            }
            self.recording_in_use(id, dir, &busy, Duration::ZERO)
        };
        let mut ix = self.index.lock_ok();
        // (First: the files coming into such a recording's folder are then its own.)
        let (put_right, left) = ix.put_right_recordings(readable, &in_use);
        let mut r = ix.expect_back(readable, files, idn_common::epoch::secs());
        (r.put_right, r.left) = (put_right, left);
        if r.expected > 0 || r.archived > 0 || r.put_right > 0 {
            self.saved(&ix);
        }
        Ok(r)
    }

    /// The sets of a copy of the library taken in (`readable`: its index in its readable
    /// form): those it has and this library doesn't added; with `replace`, those it has
    /// too put in place of those here (each kept as a version, by this machine). Sets only
    /// here stay. Their members are kept as the copy has them, also items not here yet
    /// (they are listed once their files are back). Told on the feed as `set_changed`.
    /// How many sets were added or replaced. Refused while the library's disk is away.
    pub fn take_sets(&self, readable: &Value, replace: bool) -> Result<usize, String> {
        self.may_change()?;
        let by = self.name.lock_ok().clone();
        let mut ix = self.index.lock_ok();
        let n = ix.take_sets(readable, replace, &by);
        if n > 0 {
            self.saved(&ix);
        }
        Ok(n)
    }

    /// Whether `path` of a copy of the library (from its folder: `.library/…`) is kept per
    /// item beside the index and may come back with its items
    /// ([`side_files_wanted`](Self::side_files_wanted)): the items' transcripts, the
    /// thumbnails, the preview copies and the facts. The rest of [`META_DIR`] is the open
    /// library's own.
    pub fn is_side_file(path: &str) -> bool {
        side_file(path).is_some()
    }

    /// Which of a copy's side files `paths` ([`is_side_file`](Self::is_side_file)) come
    /// back, once the items' files are here (looked at now): those of an item that is
    /// here as the copy's index `readable` has it (its id, with the same bytes: SHA-256,
    /// or size and time; a recording by its id), not here already. Each with the place
    /// it is to be put at, from the library's folder (another than its own for the facts,
    /// which the open library writes itself). Then [`sidecars_changed`](Self::sidecars_changed).
    /// Refused while the library's disk is away: none could be put there.
    pub fn side_files_wanted(
        &self,
        readable: &Value,
        paths: &[String],
    ) -> Result<Vec<(String, String)>, String> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        self.rescan();
        self.may_change()?;
        // (Transcripts of bytes an item no longer has go first: the copy's take their
        // places.)
        self.transcripts_tidy();
        let ids: BTreeSet<String> = {
            let ix = self.index.lock_ok();
            readable["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| {
                    let theirs = Entry::from_json(v)?;
                    let here = ix.items.get(&theirs.id)?;
                    let same = here.kind == crate::recording::KIND
                        || match (&here.sha256, &theirs.sha256) {
                            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                            _ => (here.size, here.mtime) == (theirs.size, theirs.mtime),
                        };
                    same.then_some(theirs.id)
                })
                .collect()
        };
        let hashes: BTreeSet<String> = ids.iter().map(|id| crate::id_hash(id)).collect();
        Ok(paths
            .iter()
            .filter_map(|p| {
                let to = match side_file(p)? {
                    SideFile::Transcript(id) => ids.contains(id).then(|| p.clone())?,
                    SideFile::Picture(hash) => hashes.contains(hash).then(|| p.clone())?,
                    SideFile::Facts => {
                        (!ids.is_empty()).then(|| format!("{META_DIR}/{COPY_FACTS_FILE}"))?
                    }
                };
                let there = to.split('/').fold(self.dir.clone(), |d, part| d.join(part));
                (!there.exists()).then(|| (p.clone(), to))
            })
            .collect())
    }

    /// What is kept per item in the library's [`META_DIR`] was put there while the library
    /// is open (a copy's, put back): taken in. The prober's facts in `facts.json`, and in
    /// `facts.copy.json` (a copy's, put beside it; removed once taken in), with what they
    /// say of each item's thumbnail and preview copy, of each item here or in
    /// the trash whose file they are of (the same size and time), and that has none of
    /// that file in memory now; the items' transcripts read again. Call it once the
    /// items' files are back (a [`rescan`](Self::rescan) took them in): facts of items not
    /// here are not taken. The facts in `library.json`, thumbnails and preview copies are
    /// read from their files when asked for: nothing more is needed for those. The
    /// facts in memory are written to `facts.json` again (those it had and those taken):
    /// call it soon after putting that file in place. Refused while the library's disk is
    /// away.
    pub fn sidecars_changed(&self) -> Result<(), String> {
        self.may_change()?;
        let copied = self.dir.join(META_DIR).join(COPY_FACTS_FILE);
        let disk = facts_in(&copied).into_iter().chain(load_facts(&self.dir));
        let mut taken = Vec::new();
        {
            // (The facts locked before the index, as everywhere.)
            let mut facts = self.known.facts.lock_ok();
            let ix = self.index.lock_ok();
            for (id, (size, mtime, f)) in disk {
                let file = ix
                    .items
                    .get(&id)
                    .or_else(|| ix.trash.get(&id).map(|t| &t.entry))
                    .map(|e| (e.size, e.mtime));
                if file != Some((size, mtime))
                    || facts
                        .get(&id)
                        .is_some_and(|(s, m, _)| (*s, *m) == (size, mtime))
                {
                    continue;
                }
                facts.insert(id.clone(), (size, mtime, f));
                taken.push(id);
            }
        }
        if !taken.is_empty() {
            let mut ix = self.index.lock_ok();
            for id in &taken {
                ix.note_changed(id);
            }
            self.saved(&ix);
        }
        // (Written now: the file put in place holds only the copy's.)
        self.work.facts_changed();
        self.save_facts();
        if let Err(e) = std::fs::remove_file(&copied)
            && e.kind() != io::ErrorKind::NotFound
        {
            idn_open_protocol::log::log(&format!(
                "library: {}: not removed: {e}",
                copied.display()
            ));
        }
        // Thumbnails and preview copies looked at again, the transcripts read again.
        self.thumbs.thumbs_recheck.store(true, Ordering::Relaxed);
        if let Some(c) = self.previews.copies.get() {
            self.previews.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
        }
        self.transcripts_tidy();
        Ok(())
    }
}
