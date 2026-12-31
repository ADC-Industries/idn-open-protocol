//! The thread that reads the library's files to know them: the ends of those with no
//! SHA-256 first, then each one's SHA-256, then the check of the files when one is asked for
//! ([`check`]), one file at a time at [`HASH_RATE`] at most. On its own: a big file is read
//! for as long as it takes while the folder is looked at again, shares are followed and the
//! trash is emptied by [`super::background`]. (On that one's thread, all of these waited for it.)

use super::*;
use crate::index::EndsOf;

/// The files whose ends couldn't be read, by item: each as it was then, and when.
type NoEnds = BTreeMap<String, (FileThen, Instant)>;

/// Which items wait for their files to be read whole, as it is when it is asked for.
pub(super) struct HashWaits {
    checking: bool,
    failed: BTreeMap<String, FileThen>,
    /// The paths of the recordings still being written: read once they are whole.
    growing: std::collections::BTreeSet<String>,
}

impl HashWaits {
    /// Whether item `e` does: its SHA-256 is to be worked out or checked, and is not left
    /// for later. What is made of its file (its facts, its thumbnail) waits for it: its
    /// bytes may say that it is another item.
    ///
    /// Left for later: a file that couldn't be read a while ago, as long as it is where and
    /// as it was then; and, while the library's files are checked against their items, a
    /// SHA-256 to be checked after a move. (Found wrong one at a time, a file is given a new
    /// id before the item it is has been taken from another.)
    pub(super) fn has(&self, e: &Entry) -> bool {
        let failed = self.failed.get(&e.id).is_some_and(|then| then.is(e));
        self.growing.contains(&e.path)
            || e.to_hash() && !failed && !(self.checking && e.sha256.is_some())
    }
}

/// A file to be read whole.
struct ToHash {
    id: String,
    /// Its path in the library, size and time.
    then: FileThen,
    /// Its file on the disk.
    file: PathBuf,
    font: bool,
}

impl LibraryServer {
    /// Which items wait for their files to be read whole now. (Taken before the facts and
    /// the index are held.)
    pub(super) fn hash_waits(&self) -> HashWaits {
        let growing = self.index.lock_ok().growing.clone();
        let failed = self
            .work
            .hash_failed
            .lock_ok()
            .iter()
            .map(|(id, (then, _))| (id.clone(), then.clone()))
            .collect();
        HashWaits {
            checking: self.checking(),
            failed,
            growing,
        }
    }

    /// The next files whose ends are to be read, by item: a large library is soon known by
    /// them, long before all of it is hashed.
    fn ends_due(&self, no_ends: &mut NoEnds) -> Vec<(String, EndsOf)> {
        no_ends.retain(|_, (_, at)| at.elapsed() < HASH_RETRY);
        let ix = self.index.lock_ok();
        ix.without_ends()
            .filter(|(id, f)| {
                no_ends
                    .get(*id)
                    .is_none_or(|(then, _)| then.path != f.path || then.at != f.at)
            })
            .take(ENDS_AT_ONCE)
            .map(|(id, f)| (id.to_owned(), f))
            .collect()
    }

    /// The next file to be read whole. (One that couldn't be read is left a while, the
    /// others hashed meanwhile: no spinning on it.)
    fn hash_due(&self) -> Option<ToHash> {
        self.work
            .hash_failed
            .lock_ok()
            .retain(|_, (_, at)| at.elapsed() < HASH_RETRY);
        let waits = self.hash_waits();
        let ix = self.index.lock_ok();
        let e = ix.next_unhashed(|e| waits.has(e) && !waits.growing.contains(&e.path))?;
        Some(ToHash {
            id: e.id.clone(),
            then: FileThen::of(e),
            file: ix.full(&e.path).unwrap_or_default(),
            font: e.kind == "font",
        })
    }
}

/// The thread's work, until `stop` is set or the library is gone. The library is not held
/// while a file is read.
pub(super) fn run(lib: Weak<LibraryServer>, stop: Arc<AtomicBool>) {
    let mut no_ends = NoEnds::new();
    let mut pass = Pass::default();
    while !stop.load(Ordering::Relaxed) {
        let Some(s) = lib.upgrade() else { return };
        // (Its disk away: no file is there to read, and none is noted as unreadable.)
        if s.away() {
            drop(s);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let changes = s.work.changes();
        if pass.due(changes) {
            let ends = s.ends_due(&mut no_ends);
            if !ends.is_empty() {
                s.work.hashing.store(true, Ordering::Relaxed);
                drop(s);
                read_ends(&lib, &stop, ends, &mut no_ends);
                continue;
            }
            if let Some(next) = s.hash_due() {
                s.work.hashing.store(true, Ordering::Relaxed);
                drop(s);
                hash(&lib, &stop, next);
                continue;
            }
            pass.done(changes);
        }
        // All read: what that changed written now.
        if s.work.hashing.swap(false, Ordering::Relaxed)
            && s.work.index_dirty.load(Ordering::Relaxed)
        {
            s.saved(&s.index.lock_ok());
        }
        // Then the check of the files, when asked for: one file at a time.
        let Some(s) = check::step(s, &lib, &stop) else {
            continue;
        };
        drop(s);
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The ends of the files `ends` read, and kept with their items.
fn read_ends(
    lib: &Weak<LibraryServer>,
    stop: &AtomicBool,
    ends: Vec<(String, EndsOf)>,
    no_ends: &mut NoEnds,
) {
    let mut read = Vec::new();
    for (id, f) in ends {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let ends = f.read();
        let bytes = f.at.0.min(2 * index::END_BYTES);
        let (path, at) = (f.path, f.at);
        read.push((id, FileThen { path, at }, ends));
        std::thread::sleep(Duration::from_secs_f64(bytes as f64 / HASH_RATE as f64));
    }
    let Some(s) = lib.upgrade() else { return };
    let mut ix = s.index.lock_ok();
    for (id, then, ends) in read {
        match ends {
            Some(ends) => ix.set_ends(&id, then.at, ends),
            None => {
                no_ends.insert(id, (then, Instant::now()));
            }
        }
    }
    s.touched(&ix);
}

/// The file of `next` read whole, and its SHA-256 (a font's names with it) kept with its
/// item.
fn hash(lib: &Weak<LibraryServer>, stop: &AtomicBool, next: ToHash) {
    let ToHash {
        id,
        then,
        file,
        font,
    } = next;
    let at = std::fs::metadata(&file)
        .ok()
        .map(|m| (m.len(), index::mtime_of(&m)));
    let sha = at.and_then(|_| index::sha256_of_until(&file, HASH_RATE, stop).ok());
    // (A font's names read from its file with its hash.)
    let names = if font && sha.is_some() {
        crate::filekinds::font_names(&file)
    } else {
        None
    };
    let Some(s) = lib.upgrade() else { return };
    let (Some(at), Some(sha)) = (at, sha) else {
        // Gone (the next look at the folder removes it, or finds where it is now), out of
        // reach or unreadable: tried again later.
        let failed = (then, Instant::now());
        s.work.hash_failed.lock_ok().insert(id, failed);
        return;
    };
    let mut ix = s.index.lock_ok();
    // (Taken for moved again while it was read: another file is to be read for it now.)
    let moved = ix
        .items
        .get(&id)
        .is_some_and(|e| e.sha256.is_some() && e.path != then.path);
    if moved {
        return;
    }
    ix.set_sha(&id, at, sha);
    if let Some(n) = names
        && let Some(e) = ix.items.get_mut(&id)
        && e.font.as_ref() != Some(&n)
    {
        e.font = Some(n);
        ix.note("changed", &id);
    }
    s.touched(&ix);
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::{TempDir, wait_for};
    use idn_common::worker::join_within;

    const SOON: Duration = Duration::from_secs(20);

    /// While a big file is hashed, another one's facts are read, an item deleted and the
    /// folder looked at; the big one's facts wait for its hash; and the library closes at
    /// once.
    #[test]
    fn a_big_file_being_hashed_holds_up_nothing_else() {
        let base = TempDir::new("lib-hash-big");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("small.mp4"), b"small").unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        s.set_prober(Arc::new(|_: &Path| Some(json!({"duration": 1.0}))));
        let small = s.id_of("small.mp4").unwrap();
        let probed = |id: &str| s.known.facts.lock_ok().contains_key(id);
        wait_for("the small file's facts", SOON, || probed(&small));
        // (Nothing on the disk: it reads as zeros, for over a minute at the set rate.)
        std::fs::File::create(dir.join("big.mp4"))
            .unwrap()
            .set_len(4 << 30)
            .unwrap();
        s.rescan();
        let big = s.id_of("big.mp4").unwrap();
        wait_for("the big file's turn", SOON, || {
            s.work.hashing.load(Ordering::Relaxed)
        });
        s.known.facts.lock_ok().remove(&small);
        wait_for("the small file's facts again", SOON, || probed(&small));
        assert!(!probed(&big), "its hash first");
        std::fs::write(dir.join("later.mp4"), b"later").unwrap();
        s.rescan();
        assert!(s.id_of("later.mp4").is_some());
        let waits = |id: &str| s.index.lock_ok().get(id).unwrap().sha256.is_none();
        assert!(waits(&big), "still being read");
        let at = Instant::now();
        s.close().unwrap();
        assert!(at.elapsed() < OPEN_WAIT);
    }

    /// Which items wait: those with no SHA-256 and those to be checked after a move, not
    /// the latter while the library's files are checked, nor one that couldn't be read a
    /// moment ago, nor a recording.
    #[test]
    fn checks_after_a_move_wait_for_the_check_of_the_files() {
        let item = |id: &str, sha: Option<&str>, unsettled: bool| {
            let mut e = Entry::new(id.into(), format!("{id}.mp4"), 1, 1);
            (e.sha256, e.unsettled) = (sha.map(str::to_owned), unsettled);
            e
        };
        let mut w = HashWaits {
            checking: false,
            failed: Default::default(),
            growing: Default::default(),
        };
        let (new, moved) = (item("a", None, true), item("b", Some("00"), true));
        assert!(w.has(&new) && w.has(&moved));
        assert!(!w.has(&item("c", Some("00"), false)));
        let mut rec = item("d", None, false);
        rec.kind = crate::recording::KIND.into();
        assert!(!w.has(&rec));
        w.checking = true;
        assert!(w.has(&new) && !w.has(&moved));
        w.failed.insert("a".into(), FileThen::of(&new));
        assert!(!w.has(&new));
        // (Renamed or replaced since: another file to read.)
        let (mut renamed, mut replaced) = (item("a", None, true), item("a", None, true));
        renamed.path = "b.mp4".into();
        replaced.size = 2;
        assert!(w.has(&renamed) && w.has(&replaced));
    }

    /// An item to be checked after a move, taken for moved again while its file was read:
    /// what was read says nothing of its file now.
    #[test]
    fn a_hash_of_a_file_no_longer_the_items_is_not_taken() {
        let base = TempDir::new("lib-hash-moved");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        // (By hand from here on.)
        s.work.stop.store(true, Ordering::Relaxed);
        let own = s.work.hasher.lock_ok().take().unwrap();
        assert!(join_within(own, SOON));
        let id = s.id_of("a.mp4").unwrap();
        let sha = index::sha256_of(&dir.join("a.mp4"), 0).unwrap();
        {
            let mut ix = s.index.lock_ok();
            let e = ix.items.get_mut(&id).unwrap();
            (e.sha256, e.unsettled) = (Some(sha), true);
        }
        let read = |path: &str| {
            let next = ToHash {
                id: id.clone(),
                then: FileThen {
                    path: path.into(),
                    at: (4, 0),
                },
                file: dir.join("a.mp4"),
                font: false,
            };
            hash(&Arc::downgrade(&s), &AtomicBool::new(false), next);
            s.index.lock_ok().get(&id).unwrap().unsettled
        };
        assert!(read("before.mp4"), "still to be checked");
        assert!(!read("a.mp4"), "checked");
    }

    /// A file renamed just before it is read for its hash: it is not read again while the
    /// library still has it at its old place, and at its new one as soon as it is found there.
    #[test]
    fn a_file_renamed_before_its_hash_is_read_at_its_new_place_at_once() {
        let base = TempDir::new("lib-hash-renamed");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        // (By hand from here on.)
        s.work.stop.store(true, Ordering::Relaxed);
        let own = s.work.hasher.lock_ok().take().unwrap();
        assert!(join_within(own, SOON));
        // (Its own thread has ended: the looks below are not to be stopped.)
        s.work.stop.store(false, Ordering::Relaxed);
        std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
        s.rescan();
        let id = s.id_of("a.mp4").unwrap();
        let read = |next| hash(&Arc::downgrade(&s), &AtomicBool::new(false), next);
        let next = s.hash_due().expect("a new file");
        std::fs::rename(dir.join("a.mp4"), dir.join("b.mp4")).unwrap();
        read(next);
        assert!(s.hash_due().is_none(), "not there: left for later");
        s.rescan();
        assert_eq!(s.id_of("b.mp4").as_ref(), Some(&id));
        read(s.hash_due().expect("found at its new place"));
        let sha = index::sha256_of(&dir.join("b.mp4"), 0).unwrap();
        assert_eq!(s.index.lock_ok().get(&id).unwrap().sha256, Some(sha));
    }

    /// The library's threads are waited for together, no longer than said: one that hangs
    /// is named and left, and those after it that have ended aren't.
    #[test]
    fn a_thread_that_hangs_is_left() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let slot = |t| Mutex::new(Some(t));
        let hangs = slot(std::thread::spawn(move || {
            let _ = wait.recv();
        }));
        let ended = std::thread::spawn(|| {});
        wait_for("a thread's end", SOON, || ended.is_finished());
        let (ended, none) = (slot(ended), Mutex::new(None));
        let at = Instant::now();
        let left = join_all_within(
            [("one", &hangs), ("two", &ended), ("three", &none)],
            Duration::from_millis(50),
        );
        assert_eq!(left, ["one"]);
        assert!(at.elapsed() >= Duration::from_millis(50) && at.elapsed() < SOON);
        // (Taken out: a second close waits for none of them.)
        assert!(hangs.lock_ok().is_none() && ended.lock_ok().is_none());
        drop(go);
        // Ended in time: none is left.
        let soon = slot(std::thread::spawn(|| {}));
        assert!(join_all_within([("one", &soon)], SOON).is_empty());
    }
}
