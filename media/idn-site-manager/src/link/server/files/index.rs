//! The folder's index kept in memory: its listing, the watch, and what it counts.

use super::*;

/// The folder's watch by the operating system (`IDN_FILE_INDEX_WATCH`), as far as it went.
pub(super) enum Watching {
    /// None: tried at the next listing (unless none is wanted, or there is no folder yet).
    No,
    Yes(Watch),
    /// It couldn't be set: tried again at the next full walk.
    Later,
}

/// The folder's names and what they count, kept between asks.
pub(super) struct Index {
    pub(super) s: IndexSettings,
    /// The Site Manager's name in its log lines ([`Config::log_name`]).
    pub(super) log_name: Option<String>,
    pub(super) names: HashMap<OsString, Entry>,
    /// The names of the offers waiting, by the machine they are from; made from `names` at
    /// the next ask for a machine's when `sorted` is false.
    pub(super) offers: HashMap<String, Vec<OsString>>,
    pub(super) sorted: bool,
    /// An offer couldn't be read when last looked at: looked at again at each ask.
    pub(super) unread: bool,
    /// The folder's modified time when it was last listed (none: no folder there).
    pub(super) stamp: Option<SystemTime>,
    /// List the folder again at the next ask, whatever its time says.
    pub(super) relist: bool,
    /// When it was last walked whole; whether the next ask must walk it whole.
    pub(super) walked: Instant,
    pub(super) full: bool,
    /// File ids changed here since the last ask: their names looked at again then.
    pub(super) touched: HashSet<String>,
    pub(super) watch: Watching,
    /// Names the watch heard of since the last ask: looked at again then.
    pub(super) heard: HashSet<OsString>,
    /// The last listing failed (said once, until one works again).
    pub(super) list_failed: bool,
    /// Listings and full walks of the folder so far (for the tests).
    #[cfg(test)]
    pub(super) lists: u32,
    #[cfg(test)]
    pub(super) walks: u32,
    /// The next this many listings fail as a listing the system refuses (for the tests).
    #[cfg(test)]
    pub(super) fail_lists: u32,
}

impl Index {
    pub(super) fn new(s: IndexSettings, log_name: Option<String>) -> Index {
        Index {
            s,
            log_name,
            names: HashMap::new(),
            offers: HashMap::new(),
            sorted: false,
            unread: false,
            stamp: None,
            relist: true,
            walked: Instant::now(),
            full: false,
            touched: HashSet::new(),
            watch: Watching::No,
            heard: HashSet::new(),
            list_failed: false,
            #[cfg(test)]
            lists: 0,
            #[cfg(test)]
            walks: 0,
            #[cfg(test)]
            fail_lists: 0,
        }
    }

    /// Whether the operating system watches the folder now.
    pub(super) fn watched(&self) -> bool {
        matches!(self.watch, Watching::Yes(_))
    }

    /// The folder watched, when wanted and not watched yet: before a listing, so nothing
    /// changed after the folder is read is missed; after a failure, only before a full walk
    /// (`whole`). Said once (`said`) when it can't be, unless there's no folder there yet.
    pub(super) fn watch_folder(&mut self, dir: &Path, whole: bool, said: &AtomicBool) {
        if !self.s.watching() || self.watched() || (matches!(self.watch, Watching::Later) && !whole)
        {
            return;
        }
        match Watch::new(dir) {
            Ok(w) => {
                self.watch = Watching::Yes(w);
                self.heard.clear();
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.watch = Watching::No,
            Err(e) => {
                self.watch = Watching::Later;
                if !said.swap(true, Ordering::Relaxed) {
                    let on = if self.s.watch == Some(true) {
                        "IDN_FILE_INDEX_WATCH is on, but "
                    } else {
                        ""
                    };
                    log_as(
                        self.log_name.as_deref(),
                        &format!(
                            "site manager: {on}the file store's folder can't be watched: {e}; \
                             changes are seen from its time and a full walk every {} s",
                            self.s.rewalk.as_secs()
                        ),
                    );
                }
            }
        }
    }

    /// What the watch heard since the last ask taken in.
    pub(super) fn hear(&mut self) {
        let mut got = Vec::new();
        if let Watching::Yes(w) = &mut self.watch {
            w.heard(&mut got);
        }
        self.take_in(got);
    }

    /// Names heard kept to look at again (past [`IndexSettings::changed`] of them, the
    /// folder walked whole instead); some lost: walked whole; the watch ended (the folder
    /// removed or moved): dropped, the folder walked whole and watched again.
    pub(super) fn take_in(&mut self, got: Vec<Heard>) {
        for h in got {
            match h {
                Heard::Name(_) if self.full => {}
                Heard::Name(n) => {
                    if self.heard.len() >= self.s.changed {
                        self.heard.clear();
                        self.full = true;
                    } else {
                        self.heard.insert(n);
                    }
                }
                Heard::Lost => {
                    self.heard.clear();
                    self.full = true;
                }
                Heard::Ended => {
                    self.watch = Watching::No;
                    self.heard.clear();
                    self.full = true;
                }
            }
        }
    }

    /// Lists `dir`: names gone dropped, new ones looked at, and one listed before looked
    /// at again only when another file is under it now, it is live, its id was changed
    /// here, the watch heard of it, or `whole` (every name looked at, every offer read).
    /// False when the folder has more names than the index holds (it is then dropped). A
    /// folder there that can't be listed changes nothing but that: listed again at the
    /// next ask.
    pub(super) fn list(&mut self, dir: &Path, whole: bool, said: &AtomicBool) -> bool {
        self.watch_folder(dir, whole, said);
        #[cfg(test)]
        {
            self.lists += 1;
            self.walks += u32::from(whole);
        }
        // (The clock read before the folder's time: a change after this shows in that time
        // once the folder had been still `still` when it was read.)
        let started = SystemTime::now();
        let stamp = folder_time(dir);
        let rd = std::fs::read_dir(dir);
        #[cfg(test)]
        let rd = if self.fail_lists > 0 {
            self.fail_lists -= 1;
            Err(io::Error::other("too many open files (a test's)"))
        } else {
            rd
        };
        let rd = match rd {
            Ok(rd) => Some(rd),
            // No folder (not made yet, or removed): nothing in it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            // Not listed (the process out of descriptors, no access, the disk): the names
            // kept as they were, not taken for gone, and the folder listed again at the next
            // ask (walked whole again, if this was to be a full walk; its timer not
            // restarted). Said once until a listing works again.
            Err(e) => {
                if !self.list_failed {
                    log_as(
                        self.log_name.as_deref(),
                        &format!(
                            "site manager: the file store's folder can't be listed: {e}; its \
                             room and offers are counted as last listed until it can be"
                        ),
                    );
                }
                self.list_failed = true;
                self.relist = true;
                self.full |= whole;
                return true;
            }
        };
        self.list_failed = false;
        self.sorted = false;
        let touched = std::mem::take(&mut self.touched);
        let heard = std::mem::take(&mut self.heard);
        for e in self.names.values_mut() {
            e.seen = false;
        }
        let listed = match rd {
            Some(rd) => {
                let mut n = 0usize;
                for d in rd.flatten() {
                    n += 1;
                    if n > self.s.names {
                        return false;
                    }
                    let name = d.file_name();
                    let ident = ident_listed(&d);
                    let changed = heard.contains(&name)
                        || id_of(&name).is_some_and(|id| touched.contains(id));
                    if let Some(o) = self.names.get_mut(&name)
                        && !whole
                        && !changed
                        && !o.live
                        && o.ident.is_some()
                        && o.ident == ident
                    {
                        o.seen = true;
                        continue;
                    }
                    let t = d.file_type().ok();
                    let e = Entry::look(dir, &name, t, || d.metadata().ok(), ident);
                    self.names.insert(name, e);
                }
                true
            }
            None => false,
        };
        self.names.retain(|_, e| e.seen);
        self.names.shrink_to(self.names.len() * 2);
        self.stamp = stamp;
        // (Watched: the watch tells what changes, not the folder's time. A folder there
        // whose time can't be read: listed at every ask.)
        self.relist = match stamp {
            _ if self.watched() => false,
            Some(t) => !started.duration_since(t).is_ok_and(|d| d >= self.s.still),
            None => listed,
        };
        if whole {
            self.walked = Instant::now();
            self.full = false;
        }
        true
    }

    /// Brought up to date with the disk before an ask; false when the folder has more
    /// names than the index holds.
    pub(super) fn refresh(&mut self, dir: &Path, said: &AtomicBool) -> bool {
        self.hear();
        if self.full || self.walked.elapsed() >= self.s.rewalk {
            return self.list(dir, true, said);
        }
        if self.relist || (!self.watched() && folder_time(dir) != self.stamp) {
            return self.list(dir, false, said);
        }
        // The folder's names as they were: only those of the ids changed here, and those
        // the watch heard of, looked at.
        let touched = std::mem::take(&mut self.touched);
        let heard = std::mem::take(&mut self.heard);
        let names = touched
            .iter()
            .flat_map(|id| names_of(id))
            .map(OsString::from)
            .chain(heard.iter().cloned());
        let mut unsure = false;
        for name in names {
            self.sorted = false;
            match std::fs::symlink_metadata(dir.join(&name)) {
                Ok(m) => {
                    let e = Entry::look(
                        dir,
                        &name,
                        Some(m.file_type()),
                        || Some(m.clone()),
                        ident_of(&m),
                    );
                    self.names.insert(name, e);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.names.remove(&name);
                }
                Err(_) => {
                    unsure = true;
                    break;
                }
            }
        }
        if unsure {
            // (Not looked at now: the folder listed, those names looked at again.)
            self.touched = touched;
            self.heard = heard;
            return self.list(dir, false, said);
        }
        self.names.len() <= self.s.names
    }

    /// The live names looked at again (their bytes now, their offers read again); one gone
    /// or something else now: the folder listed again at the next ask.
    pub(super) fn look_live(&mut self, dir: &Path) {
        let mut changed = false;
        for (name, e) in self.names.iter_mut() {
            if e.live {
                changed |= !e.refresh(dir, name);
            }
        }
        if changed {
            self.relist = true;
        }
    }

    /// Bytes held and promised: what [`committed_in`] counts.
    pub(super) fn count(&mut self, dir: &Path) -> u64 {
        self.look_live(dir);
        let held: u64 = self
            .names
            .iter()
            .map(|(name, e)| match e.kind {
                Kind::File => e.len,
                Kind::Dir => lf::dir_bytes(&dir.join(name)),
                Kind::Other => 0,
            })
            .sum();
        let promised: u64 = self
            .names
            .values()
            .filter_map(|e| e.promise.as_deref())
            .map(|p| p.promised().saturating_sub(self.part_len(dir, p)))
            .sum();
        held + promised
    }

    /// Machine `fp`'s offers waiting to be fetched: those of [`all_pending_in`] from it.
    /// (Every machine's task went through every machine's offers, each time it looked.)
    pub(super) fn pending_from(&mut self, dir: &Path, fp: &str) -> Vec<Pending> {
        if self.unread {
            self.look_live(dir);
            self.sorted = false;
        }
        if !self.sorted {
            self.sort_offers();
        }
        self.offers
            .get(fp)
            .into_iter()
            .flatten()
            .filter_map(|name| self.names.get(name)?.promise.as_deref().cloned())
            .collect()
    }

    /// Every machine's offers waiting to be fetched: what [`all_pending_in`] finds.
    pub(super) fn pending_all(&mut self, dir: &Path) -> Vec<Pending> {
        if self.unread {
            self.look_live(dir);
            self.sorted = false;
        }
        if !self.sorted {
            self.sort_offers();
        }
        let offers = self.names.values().filter_map(|e| e.promise.as_deref());
        offers.cloned().collect()
    }

    /// The offers put under their machines, from the names as they are.
    fn sort_offers(&mut self) {
        self.offers.clear();
        self.unread = false;
        for (name, e) in &self.names {
            if let Some(p) = e.promise.as_deref() {
                self.offers
                    .entry(p.fp.clone())
                    .or_default()
                    .push(name.clone());
            }
            self.unread |= e.live && offer_name(name);
        }
        self.sorted = true;
    }

    /// What the fetch of offer `p` holds now ([`part_len`]; nothing when the offer's id
    /// isn't one).
    pub(super) fn part_len(&self, dir: &Path, p: &Pending) -> u64 {
        if !lf::valid_id(&p.offer.id) {
            return 0;
        }
        let name = OsString::from(format!("{}.part", p.offer.id));
        match self.names.get(&name) {
            None => 0,
            // (Live: looked at in this ask.)
            Some(e) if e.kind == Kind::File => e.len,
            // (A link or a folder: looked at as the walk does.)
            Some(_) => std::fs::metadata(dir.join(&name)).map_or(0, |m| m.len()),
        }
    }
}

/// The index, once made.
pub(super) enum Kept {
    /// Not made yet: made at the first ask.
    NotYet,
    Made(Box<Index>),
    /// The folder had more than the limit's names then: walked at every ask until
    /// [`IndexSettings::rewalk`] later, then indexed again.
    TooMany(Instant),
}

/// What the folder holds and promises ([`committed_in`]) and the offers waiting in it
/// ([`all_pending_in`]), from an index kept in memory rather than a walk of the folder at
/// every ask. Made at the first ask by a full walk, so after a start (a
/// crash too) it is what the disk holds; nothing of it is saved. Then kept right by:
/// - the operating system's watch on the folder, where there is one (`IDN_FILE_INDEX_WATCH`;
///   inotify on Linux): each name made, removed, renamed, or written and closed, looked at
///   again at the next ask (some lost, or the watch ended: the folder walked whole);
/// - without one, the folder's modified time: a name made, removed or renamed (here, inside
///   `idn_link`'s puts and fetches, or by anything else) changes it, and the folder is
///   listed again (names only: a file listed before under the same name and inode is not
///   looked at again); until the folder has been still [`IndexSettings::still`], it is
///   listed at every ask;
/// - the names that may grow in place (fetches' and uploads' parts, temporary files) and
///   any that isn't a plain file, looked at on every ask;
/// - the file ids changed here ([`FolderIndex::touched`]), their names looked at again (a
///   file put under the name of one removed may get the same inode);
/// - a full walk at most [`IndexSettings::rewalk`] apart, for what none of these shows.
///
/// The same answers as the walks (the room a number; the offers in no set order, as a
/// listing of the folder gives them).
pub(in crate::link::server) struct FolderIndex {
    pub(super) folder: Folder,
    pub(super) s: IndexSettings,
    /// The Site Manager's name in its log lines ([`Config::log_name`]).
    pub(super) log_name: Option<String>,
    pub(super) kept: Mutex<Kept>,
    /// Said already that the folder can't be watched.
    pub(super) said: AtomicBool,
}

impl FolderIndex {
    pub(super) fn new(folder: Folder, s: IndexSettings, log_name: Option<String>) -> FolderIndex {
        FolderIndex {
            folder,
            s,
            log_name,
            kept: Mutex::new(Kept::NotYet),
            said: AtomicBool::new(false),
        }
    }

    /// `f` on the index brought up to date with the disk (made at the first ask, and again
    /// after too many names, by a full walk); `None` when the folder has more names than
    /// the index holds (the caller walks it instead).
    pub(super) fn with<R>(&self, f: impl FnOnce(&mut Index, &Path) -> R) -> Option<R> {
        let dir = self.folder.dir();
        let mut kept = self.kept.lock_ok();
        let many = match &*kept {
            Kept::TooMany(at) => Some(at.elapsed() < self.s.rewalk),
            _ => None,
        };
        if many == Some(true) {
            return None;
        }
        let mut made_now = false;
        if !matches!(*kept, Kept::Made(_)) {
            let mut ix = Index::new(self.s, self.log_name.clone());
            if ix.list(dir, true, &self.said) {
                *kept = Kept::Made(Box::new(ix));
                made_now = true;
            }
        }
        if let Kept::Made(ix) = &mut *kept
            && (made_now || ix.refresh(dir, &self.said))
        {
            return Some(f(ix, dir));
        }
        if many.is_none() {
            log_as(
                self.log_name.as_deref(),
                &format!(
                    "site manager: the file store's folder has over {} names \
                     (IDN_FILE_INDEX_NAMES): walked at every check of its room and offers",
                    self.s.names
                ),
            );
        }
        // (The index dropped, its watch with it.)
        *kept = Kept::TooMany(Instant::now());
        None
    }

    /// Bytes of the folder held and promised: [`committed_in`]'s answer, from the index.
    pub(super) fn committed(&self) -> u64 {
        self.with(|ix, dir| ix.count(dir))
            .unwrap_or_else(|| committed_in(&self.folder))
    }

    /// Machine `fp`'s offers waiting in the folder: those of [`all_pending_in`] from it, from
    /// the index.
    pub(super) fn pending_from(&self, fp: &str) -> Vec<Pending> {
        self.with(|ix, dir| ix.pending_from(dir, fp))
            .unwrap_or_else(|| {
                let mut all = all_pending_in(&self.folder);
                all.retain(|p| p.fp == fp);
                all
            })
    }

    /// Every machine's offers waiting in the folder: [`all_pending_in`]'s, from the index.
    pub(super) fn pending_all(&self) -> Vec<Pending> {
        self.with(|ix, dir| ix.pending_all(dir))
            .unwrap_or_else(|| all_pending_in(&self.folder))
    }

    /// File `id`'s names were changed here (a file kept, replaced or removed; an offer or
    /// its machines' list written or removed): looked at again at the next ask, so a file
    /// put under the name of another (even with the inode the other had) counts as it is.
    pub(super) fn touched(&self, id: &str) {
        if !lf::valid_id(id) {
            return;
        }
        if let Kept::Made(ix) = &mut *self.kept.lock_ok()
            && !ix.full
        {
            if ix.touched.len() >= self.s.changed {
                ix.touched.clear();
                ix.full = true;
            } else {
                ix.touched.insert(id.to_owned());
            }
        }
    }
}
