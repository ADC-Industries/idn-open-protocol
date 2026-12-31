//! The library's background work, one kind after the other on one thread: the folder looked
//! at again, shares followed, the trash emptied, fonts' names, facts and thumbnails read
//! from the files. Reading files whole is [`hashing`]'s.

use super::*;

/// What the thread keeps between its rounds.
struct Background {
    lib: Weak<LibraryServer>,
    stop: Arc<AtomicBool>,
    last_scan: Instant,
    /// How long after it the next look is ([`look_rest`]).
    scan_rest: Duration,
    last_purge: Option<Instant>,
    /// The system clock (Unix seconds) at the last purge, or one put off.
    clock: Option<(Instant, u64)>,
    /// Fonts whose names can't be read, by item: each file as it was then.
    no_names: BTreeMap<String, FileThen>,
    probe_waits: make::ProbeWaits,
    /// Items whose thumbnail couldn't be made for now ([`make::Thumb::Later`]).
    thumb_waits: make::ProbeWaits,
    /// Files probed since the preview copies were last told.
    probed: bool,
    /// When the preview copies were last told of files probed.
    told: Option<Instant>,
    /// When the facts were last written, and how long they wait for the next time while files
    /// are being read ([`facts_wait`]).
    facts_saved: Instant,
    facts_rest: Duration,
    /// When it was last looked at whether thumbnails can be made.
    thumbs_looked: Option<Instant>,
    /// When all items were last looked through for a font, a probe or a thumbnail to do.
    pass: Pass,
}

/// The thread's work, until `stop` is set or the library is gone: each step in turn, from
/// the first again as soon as one that takes a file at a time did one.
pub(super) fn run(lib: Weak<LibraryServer>, stop: Arc<AtomicBool>) {
    let mut b = Background {
        lib,
        stop,
        last_scan: Instant::now(),
        scan_rest: RESCAN_EVERY,
        last_purge: None,
        clock: None,
        no_names: Default::default(),
        probe_waits: Default::default(),
        thumb_waits: Default::default(),
        probed: false,
        told: None,
        facts_saved: Instant::now(),
        facts_rest: SAVE_EVERY,
        thumbs_looked: None,
        pass: Pass::default(),
    };
    while !b.stop.load(Ordering::Relaxed) {
        let Some(s) = b.lib.upgrade() else { return };
        b.look(&s);
        b.purge(&s);
        // (Each gives the library back when it had nothing to do, and lets go of it while
        // its file is read. None while the library's disk is away: files that aren't there
        // were kept as ones that say nothing.)
        let changes = s.work.changes();
        let s = if s.away() || !b.pass.due(changes) {
            Some(s)
        } else {
            let s = b
                .font(s)
                .and_then(|s| b.probe(s))
                .and_then(|s| b.thumbnail(s));
            if s.is_some() {
                b.pass.done(changes);
            }
            s
        };
        let Some(s) = s else {
            continue;
        };
        b.tell_previews(&s);
        b.write(&s);
        drop(s);
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The shares whose index is kept on them, until `stop` is set or the library is gone: other
/// servers' changes there taken in every [`SHARES_FOLLOW_EVERY`], this one's written there as
/// soon as they are saved. On a thread of its own, so a share that is slow to answer holds up
/// nothing else.
pub(super) fn follow(lib: &Weak<LibraryServer>, stop: &AtomicBool) {
    let mut last = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
        let Some(s) = lib.upgrade() else { return };
        if s.work.shares_due.load(Ordering::Relaxed) || last.elapsed() >= SHARES_FOLLOW_EVERY {
            s.ask_shares(true);
            s.follow_shares(false, index::shared::Wait::No);
            last = Instant::now();
        }
    }
}

impl Background {
    /// The folder looked at again, every [`RESCAN_EVERY`], less often where a look takes long
    /// ([`look_rest`]).
    fn look(&mut self, s: &LibraryServer) {
        if self.last_scan.elapsed() < self.scan_rest {
            return;
        }
        // Recordings a killed desk left: their headers put right first, so the look
        // takes in their whole length.
        for line in crate::recording::finish_abandoned_in(&s.dir) {
            idn_open_protocol::log::log(&format!("library: {line}"));
        }
        let began = Instant::now();
        s.rescan();
        self.last_scan = Instant::now();
        self.scan_rest = look_rest(began.elapsed());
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
        // (A clock that jumped ahead by more than the trash's days emptied it at once: not by
        // the first round after a jump, which may be put right.)
        let now = idn_common::epoch::secs();
        let jumped = self
            .clock
            .replace((Instant::now(), now))
            .is_some_and(|(at, was)| {
                was.saturating_add(at.elapsed().as_secs()).abs_diff(now) > 86_400
            });
        if jumped {
            idn_open_protocol::log::log(
                "library: the system clock changed by more than a day: the trash is left as it \
                 is for an hour",
            );
            self.last_purge = Some(Instant::now());
            if ix.clock_jumped(now) {
                s.saved(&ix);
            }
            return;
        }
        let dated = ix.date_the_undated(now);
        if ix.purge_trash() || dated {
            s.saved(&ix);
        }
        self.probe_waits.retain(|id| ix.known(id));
        self.thumb_waits.retain(|id| ix.known(id));
        drop(ix);
        s.drop_stale_facts();
        // (Transcripts of items gone for good, or of their old bytes: removed.)
        s.transcripts_tidy();
        self.last_purge = Some(Instant::now());
    }

    /// A font that has no names yet (one added before they were read at once): read
    /// from its file, one at a time, outside the lock. One that can't be read is not
    /// tried again while this runs, unless its file is another or elsewhere.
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
                    && self.no_names.get(&e.id).is_none_or(|then| !then.is(e))
                    && !waits.has(e)
            })
            .map(|e| (e.id.clone(), FileThen::of(e)));
        let Some((id, then)) = nameless else {
            return Some(s);
        };
        let file = s.index.lock_ok().full(&then.path).unwrap_or_default();
        match crate::filekinds::font_names(&file) {
            Some(n) => {
                let mut ix = s.index.lock_ok();
                if let Some(e) = ix.items.get_mut(&id)
                    && then.is(e)
                    && e.font.is_none()
                {
                    e.font = Some(n);
                    ix.note("changed", &id);
                    s.touched(&ix);
                }
            }
            None => {
                self.no_names.insert(id, then);
            }
        }
        None
    }

    /// One file probed (a host that reads facts), outside the locks. One whose probe ran
    /// out of time (a slow share, a disk spinning up) or whose file isn't there (renamed since
    /// the last look at the folder) waits, longer each time, rather than being kept without
    /// details.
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
        let got = unharmed(&path, || p(&file)).flatten();
        let later = got.is_none() && (make::probe_timed_out() || !file.exists());
        let s = self.lib.upgrade()?;
        if later {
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
        s.work.facts_changed();
        if self.facts_saved.elapsed() >= self.facts_rest {
            self.write_facts(&s);
        }
        let mut ix = s.index.lock_ok();
        ix.note_changed(&id);
        s.touched(&ix);
        self.probed = true;
        None
    }

    /// One thumbnail made once the files are probed (a host that makes them,
    /// [`LibraryServer::make_thumbnails`]), outside the locks; whether they can be
    /// made looked at again every [`RESCAN_EVERY`].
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
            s.next_thumb(&self.thumb_waits)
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
            Some(m) => {
                let run = || m(&j.path, j.kind, j.duration, &to, &self.stop);
                match unharmed("a thumbnail", run) {
                    Some(true) => make::Thumb::Made,
                    // (Its file away: not the file's fault.)
                    Some(false) if !j.path.exists() => make::Thumb::Later,
                    _ => make::Thumb::Refused,
                }
            }
            None => make::try_thumbnail(&j.path, j.kind, j.duration, &to, &self.stop),
        };
        let s = self.lib.upgrade()?;
        // (None can be made here: not kept as an item without one.)
        if made != make::Thumb::Made && s.thumbs_ready().is_err() {
            return None;
        }
        if made == make::Thumb::Later {
            self.thumb_waits.timed_out(&j.id, j.file);
            return None;
        }
        self.thumb_waits.probed(&j.id);
        // (Stopped part way: made at the next start.)
        if !self.stop.load(Ordering::Relaxed) {
            s.thumb_made(&j.id, j.file, made == make::Thumb::Made);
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
    /// hashed, or the last write failed, at most every [`SAVE_EVERY`]; the facts then less
    /// often as their file grows, [`facts_wait`]).
    fn write(&mut self, s: &LibraryServer) {
        let hashing = s.work.hashing.load(Ordering::Relaxed);
        let due = |last: Instant, rest: Duration| !hashing || last.elapsed() >= rest;
        let index_saved = *s.work.saved_at.lock_ok();
        let again = !s.index_unsaved() || index_saved.elapsed() >= SAVE_EVERY;
        if s.work.index_dirty.load(Ordering::Relaxed) && due(index_saved, SAVE_EVERY) && again {
            s.saved(&s.index.lock_ok());
        }
        if due(self.facts_saved, self.facts_rest) {
            self.write_facts(s);
        }
    }

    /// The facts written, if they changed.
    fn write_facts(&mut self, s: &LibraryServer) {
        if s.work.facts_dirty.load(Ordering::Relaxed) {
            self.facts_saved = Instant::now();
            if let Some(bytes) = s.save_facts() {
                self.facts_rest = facts_wait(bytes);
            }
        }
    }
}
