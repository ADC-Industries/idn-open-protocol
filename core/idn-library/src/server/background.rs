//! The library's background work, one kind after the other on one thread: the folder looked
//! at again, shares followed, the trash emptied, fonts' names, facts and thumbnails read
//! from the files. Reading files whole is [`hashing`]'s.

use super::*;

/// What the thread keeps between its rounds.
struct Background {
    lib: Weak<LibraryServer>,
    stop: Arc<AtomicBool>,
    last_scan: Instant,
    last_follow: Instant,
    last_purge: Option<Instant>,
    /// Fonts whose names can't be read.
    no_names: std::collections::BTreeSet<String>,
    probe_waits: make::ProbeWaits,
    /// Files probed since the preview copies were last told.
    probed: bool,
    /// When the preview copies were last told of files probed.
    told: Option<Instant>,
    /// When the facts were last written.
    facts_saved: Instant,
    /// When the programs thumbnails need were last looked for.
    thumbs_looked: Option<Instant>,
}

/// The thread's work, until `stop` is set or the library is gone: each step in turn, from
/// the first again as soon as one that takes a file at a time did one.
pub(super) fn run(lib: Weak<LibraryServer>, stop: Arc<AtomicBool>) {
    let mut b = Background {
        lib,
        stop,
        last_scan: Instant::now(),
        last_follow: Instant::now(),
        last_purge: None,
        no_names: Default::default(),
        probe_waits: Default::default(),
        probed: false,
        told: None,
        facts_saved: Instant::now(),
        thumbs_looked: None,
    };
    while !b.stop.load(Ordering::Relaxed) {
        let Some(s) = b.lib.upgrade() else { return };
        b.look(&s);
        b.follow(&s);
        b.purge(&s);
        // (Each gives the library back when it had nothing to do, and lets go of it while
        // its file is read.)
        let Some(s) = b
            .font(s)
            .and_then(|s| b.probe(s))
            .and_then(|s| b.thumbnail(s))
        else {
            continue;
        };
        b.tell_previews(&s);
        b.write(&s);
        drop(s);
        std::thread::sleep(Duration::from_millis(500));
    }
}

impl Background {
    /// The folder looked at again, every [`RESCAN_EVERY`].
    fn look(&mut self, s: &LibraryServer) {
        if self.last_scan.elapsed() < RESCAN_EVERY {
            return;
        }
        // Recordings a killed desk left: their headers put right first, so the look
        // takes in their whole length.
        for line in crate::recording::finish_abandoned_in(&s.dir) {
            idn_open_protocol::log::log(&format!("library: {line}"));
        }
        s.rescan();
        self.last_scan = Instant::now();
    }

    /// Other servers' changes on shares whose index is kept there, every
    /// [`SHARES_FOLLOW_EVERY`].
    fn follow(&mut self, s: &LibraryServer) {
        if self.last_follow.elapsed() < SHARES_FOLLOW_EVERY {
            return;
        }
        let mut ix = s.index.lock_ok();
        if ix.follow_shares() {
            s.saved(&ix);
        }
        drop(ix);
        self.last_follow = Instant::now();
    }

    /// The trash emptied of what is past its days, and what is kept of items gone for good
    /// dropped: hourly.
    fn purge(&mut self, s: &LibraryServer) {
        if self
            .last_purge
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3600))
        {
            return;
        }
        let mut ix = s.index.lock_ok();
        // (Another library's folder, or none: nothing there is for this index to tidy.)
        if !ix.folder_is_same() {
            return;
        }
        let before = ix.trash().len();
        ix.purge_trash();
        if ix.trash().len() != before {
            s.saved(&ix);
        }
        self.probe_waits.retain(|id| ix.known(id));
        drop(ix);
        s.drop_stale_facts();
        // (Transcripts of items gone for good, or of their old bytes: removed.)
        s.transcripts_tidy();
        self.last_purge = Some(Instant::now());
    }

    /// A font that has no names yet (one added before they were read at once): read
    /// from its file, one at a time, outside the lock. One that can't be read is not
    /// tried again while this runs.
    fn font(&mut self, s: Arc<LibraryServer>) -> Option<Arc<LibraryServer>> {
        let waits = s.hash_waits();
        let nameless = s
            .index
            .lock_ok()
            .items()
            .find(|e| {
                e.kind == "font"
                    && e.font.is_none()
                    && e.archived.is_none()
                    && !self.no_names.contains(&e.id)
                    && !waits.has(e)
            })
            .map(|e| (e.id.clone(), e.path.clone(), e.size, e.mtime));
        let Some((id, path, size, mtime)) = nameless else {
            return Some(s);
        };
        let file = s.index.lock_ok().full(&path).unwrap_or_default();
        match crate::filekinds::font_names(&file) {
            Some(n) => {
                let mut ix = s.index.lock_ok();
                if let Some(e) = ix.items.get_mut(&id)
                    && (e.size, e.mtime) == (size, mtime)
                    && e.path == path
                    && e.font.is_none()
                {
                    e.font = Some(n);
                    ix.note("changed", &id);
                    s.touched(&ix);
                }
            }
            None => {
                self.no_names.insert(id);
            }
        }
        None
    }

    /// One file probed (a host that reads facts), outside the locks. One whose `ffprobe` ran
    /// out of time (a slow share, a disk spinning up) waits, longer each time, rather than
    /// being kept without details.
    fn probe(&mut self, s: Arc<LibraryServer>) -> Option<Arc<LibraryServer>> {
        let prober = s.known.prober.lock_ok().clone();
        let Some(p) = prober else {
            return Some(s);
        };
        let waits = s.hash_waits();
        let todo = {
            let facts = s.known.facts.lock_ok();
            s.index
                .lock_ok()
                .items()
                .find(|e| {
                    // (Only media is probed, and only what is in the folder.)
                    matches!(e.kind.as_str(), "video" | "picture" | "sound")
                        && e.archived.is_none()
                        && facts
                            .get(&e.id)
                            .is_none_or(|(sz, mt, _)| (*sz, *mt) != (e.size, e.mtime))
                        && !self.probe_waits.waiting(&e.id, (e.size, e.mtime))
                        && !waits.has(e)
                })
                .map(|e| (e.id.clone(), e.path.clone(), e.size, e.mtime))
        };
        let Some((id, path, size, mtime)) = todo else {
            return Some(s);
        };
        let file = s.index.lock_ok().full(&path).unwrap_or_default();
        drop(s);
        make::forget_probe_timeout();
        let got = p(&file);
        let timed_out = got.is_none() && make::probe_timed_out();
        let s = self.lib.upgrade()?;
        if timed_out {
            self.probe_waits.timed_out(&id, (size, mtime));
            return None;
        }
        self.probe_waits.probed(&id);
        let f = got.unwrap_or(Value::Null);
        {
            let mut facts = s.known.facts.lock_ok();
            // (Its file found to be another item's while it was probed: these are not its
            // facts. The facts held from here on, as they are where items are put right.)
            let same = s
                .index
                .lock_ok()
                .items
                .get(&id)
                .is_some_and(|e| e.path == path);
            if !same {
                return None;
            }
            // A preview copy and a thumbnail of the file as it was: gone (under
            // the same hold as a copy made here is put in place).
            if let Some((_, _, o)) = facts.insert(id.clone(), (size, mtime, f)) {
                forget_made_here(&s.dir, &id, &o);
            }
        }
        s.work.facts_dirty.store(true, Ordering::Relaxed);
        // (Written at most every SAVE_EVERY, as the index.)
        if self.facts_saved.elapsed() >= SAVE_EVERY {
            self.write_facts(&s);
        }
        let mut ix = s.index.lock_ok();
        ix.note_changed(&id);
        s.touched(&ix);
        self.probed = true;
        None
    }

    /// One thumbnail made once the files are probed (a host that makes them,
    /// [`LibraryServer::make_thumbnails`]), outside the locks; the programs looked for again
    /// every [`RESCAN_EVERY`].
    fn thumbnail(&mut self, s: Arc<LibraryServer>) -> Option<Arc<LibraryServer>> {
        if !s.thumbs.thumbs_on.load(Ordering::Relaxed) {
            return Some(s);
        }
        if s.thumbs.thumbs_recheck.swap(false, Ordering::Relaxed)
            || self
                .thumbs_looked
                .is_none_or(|t| t.elapsed() >= RESCAN_EVERY)
        {
            self.thumbs_looked = Some(Instant::now());
            let _ = s.thumbs_ready();
        }
        let next = if s.thumbs.thumbs_waiting.lock_ok().is_none() {
            s.next_thumb()
        } else {
            None
        };
        let Some(j) = next else {
            return Some(s);
        };
        let to = crate::thumb_file(&s.dir, &j.id);
        let maker = s.thumbs.thumb_maker.lock_ok().clone();
        drop(s);
        let made = match maker {
            Some(m) => m(
                j.path.as_path(),
                j.kind,
                j.duration,
                to.as_path(),
                &self.stop,
            ),
            None => make::thumbnail(&j.path, j.kind, j.duration, &to, &self.stop),
        };
        let s = self.lib.upgrade()?;
        // (Its program went away meanwhile: not kept as an item without one, but
        // waited for as when it was missing from the start.)
        if !made && s.thumbs_ready().is_err() {
            return None;
        }
        // (Stopped part way: made at the next start.)
        if !self.stop.load(Ordering::Relaxed) {
            s.thumb_made(&j.id, j.file, made);
        }
        None
    }

    /// Files probed: the preview copies made here planned again now, not at their next
    /// look (while files are still being hashed, and probed after it, at most every
    /// [`SAVE_EVERY`]).
    fn tell_previews(&mut self, s: &LibraryServer) {
        let now = !s.work.hashing.load(Ordering::Relaxed)
            || self.told.is_none_or(|t| t.elapsed() >= SAVE_EVERY);
        if !self.probed || !now {
            return;
        }
        self.probed = false;
        self.told = Some(Instant::now());
        if let Some(c) = s.previews.copies.get() {
            s.previews.previews_replan.store(true, Ordering::Relaxed);
            c.wake();
        }
    }

    /// Nothing to do: what the background changed written now (while files are still being
    /// hashed, or the last write failed, at most every [`SAVE_EVERY`]).
    fn write(&mut self, s: &LibraryServer) {
        let hashing = s.work.hashing.load(Ordering::Relaxed);
        let due = |last: Instant| !hashing || last.elapsed() >= SAVE_EVERY;
        let index_saved = *s.work.saved_at.lock_ok();
        let again = !s.index_unsaved() || index_saved.elapsed() >= SAVE_EVERY;
        if s.work.index_dirty.load(Ordering::Relaxed) && due(index_saved) && again {
            s.saved(&s.index.lock_ok());
        }
        if due(self.facts_saved) {
            self.write_facts(s);
        }
    }

    /// The facts written, if they changed.
    fn write_facts(&mut self, s: &LibraryServer) {
        if s.work.facts_dirty.load(Ordering::Relaxed) {
            self.facts_saved = Instant::now();
            s.save_facts();
        }
    }
}
