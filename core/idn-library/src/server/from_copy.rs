//! A copy of the library (a backup's) put back into the open library: its files' places,
//! its items expected back with their files, its sets, and what is kept per item beside
//! the index (facts, thumbnails, preview copies, transcripts).

use super::*;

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
        let mut ix = self.index.lock_ok();
        let r = ix.put_aside(path, by);
        if r.is_ok() {
            self.saved(&ix);
        }
        r
    }

    /// The items of a copy of the library expected back with their files
    /// ([`Index::expect_back`]): `readable` is the copy's index in its readable form
    /// ([`index::readable_index`], `.library/index-readable.json` in a backup), `files`
    /// the files coming, each as (its path in the copy's index, its path here).
    ///
    /// Call it before the files are in their places. Each item expected comes back as
    /// itself (its id, title, tags, kind, programs' data, SHA-256, when it came in) when a
    /// look at the folder ([`rescan`](Self::rescan), or the background's every
    /// [`RESCAN_EVERY`]) finds a file at its place here with the size and time
    /// [`ExpectedBack::times`](index::ExpectedBack::times) gives; so write each file under
    /// a name the library doesn't take (a leading `.`, or ending `.part`), give it that
    /// time, then rename it into its place. One found otherwise is a new item, until its
    /// SHA-256 is worked out: the item's again then, when the copy knew it. Each is
    /// expected for [`index::GONE_KEPT_S`]; kept in the index's files meanwhile.
    pub fn expect_back(&self, readable: &Value, files: &[(String, String)]) -> index::ExpectedBack {
        let mut ix = self.index.lock_ok();
        let r = ix.expect_back(readable, files, idn_common::epoch::secs());
        if r.expected > 0 {
            self.saved(&ix);
        }
        r
    }

    /// The sets of a copy of the library taken in (`readable`: its index in its readable
    /// form): those it has and this library doesn't added; with `replace`, those it has
    /// too put in place of those here (each kept as a version, by this machine). Sets only
    /// here stay. Their members are kept as the copy has them, also items not here yet
    /// (they are listed once their files are back). Told on the feed as `set_changed`.
    /// How many sets were added or replaced.
    pub fn take_sets(&self, readable: &Value, replace: bool) -> usize {
        let by = self.name.lock_ok().clone();
        let mut ix = self.index.lock_ok();
        let n = ix.take_sets(readable, replace, &by);
        if n > 0 {
            self.saved(&ix);
        }
        n
    }

    /// What is kept per item in the library's [`META_DIR`] was put there while the library
    /// is open (a copy's, put back): taken in. The prober's facts in `facts.json` (with
    /// what they say of each item's thumbnail and preview copy) of each item here or in
    /// the trash whose file they are of (the same size and time), and that has none of
    /// that file in memory now; the items' transcripts read again. Call it once the
    /// items' files are back (a [`rescan`](Self::rescan) took them in): facts of items not
    /// here are not taken. The facts in `library.json`, thumbnails and preview copies are
    /// read from their files when asked for: nothing more is needed for those. The
    /// facts in memory are written to `facts.json` again (those it had and those taken):
    /// call it soon after putting that file in place.
    pub fn sidecars_changed(&self) {
        let disk = load_facts(&self.dir);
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
        self.work.facts_dirty.store(true, Ordering::Relaxed);
        self.save_facts();
        // Thumbnails and preview copies looked at again, the transcripts read again.
        self.thumbs.thumbs_recheck.store(true, Ordering::Relaxed);
        if let Some(c) = self.previews.copies.get() {
            self.previews.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
        }
        self.transcripts_tidy();
    }
}
