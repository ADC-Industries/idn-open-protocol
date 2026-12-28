use super::copies::Copier;
use super::*;
use idn_rclone::testing::Stand;
use idn_rclone::{FolderPlace, RclonePlace, Remote};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "idn-own-{name}-{}-{}",
        std::process::id(),
        idn_common::epoch::millis()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, rel: &str, body: &str, modified: u64) {
    idn_common::testing::put_file(dir, rel, body, Some(modified));
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(under(dir, rel)).ok()
}

fn folder(dest: &Path) -> FolderPlace {
    FolderPlace::new(&Remote::Folder {
        path: dest.to_string_lossy().into_owned(),
        mount: None,
        create: false,
    })
    .unwrap()
}

/// A copy of `src` into `base` of `place`, never cut: what it sent.
fn run(place: &dyn Place, src: &Path, rules: &[&str], stamp: &str, sent: &mut Sent) -> Progress {
    let mut last = Progress::default();
    sync(
        place,
        None,
        &Limiter::new(""),
        src,
        &Filter::new(rules),
        "site/job/box",
        stamp,
        50,
        sent,
        &mut |p| {
            last = p.clone();
            false
        },
    )
    .unwrap();
    last
}

#[test]
fn a_folder_is_copied_then_only_what_changed() {
    let (src, dest) = (temp("src"), temp("dest"));
    write(&src, "a.txt", "one", 1_000);
    write(&src, "songs/b.txt", "two", 2_000);
    let place = folder(&dest);
    let mut sent = Sent::load(&dest.join("unused.json"));
    let p = run(&place, &src, &[], "2030-01-02/030405", &mut sent);
    assert_eq!((p.files, p.bytes), (2, 6));
    let cur = dest.join("site/job/box/current");
    assert_eq!(read(&cur, "a.txt").as_deref(), Some("one"));
    assert_eq!(read(&cur, "songs/b.txt").as_deref(), Some("two"));
    // Each keeps its time.
    let m = std::fs::metadata(under(&cur, "songs/b.txt")).unwrap();
    assert_eq!(
        m.modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        2_000
    );
    // Nothing changed: nothing sent, no `removed`.
    let p = run(&place, &src, &[], "2030-01-03/030405", &mut sent);
    assert_eq!((p.files, p.bytes), (0, 0));
    assert!(!dest.join("site/job/box/removed").exists());
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn what_is_replaced_or_deleted_goes_to_the_runs_removed_folder() {
    let (src, dest) = (temp("src2"), temp("dest2"));
    write(&src, "a.txt", "one", 1_000);
    write(&src, "songs/b.txt", "two", 2_000);
    write(&src, "songs/c.txt", "three", 3_000);
    write(&src, "kept.txt", "kept", 3_000);
    let place = folder(&dest);
    let mut sent = Sent::default();
    run(&place, &src, &[], "2030-01-02/030405", &mut sent);
    // One changed (same size, another time), two deleted, one new.
    write(&src, "a.txt", "ONE", 5_000);
    std::fs::remove_file(under(&src, "songs/b.txt")).unwrap();
    std::fs::remove_file(under(&src, "songs/c.txt")).unwrap();
    write(&src, "d.txt", "four", 6_000);
    let p = run(&place, &src, &[], "2030-01-03/010203", &mut sent);
    assert_eq!(p.files, 2);
    let base = dest.join("site/job/box");
    assert_eq!(read(&base.join("current"), "a.txt").as_deref(), Some("ONE"));
    assert_eq!(
        read(&base.join("current"), "d.txt").as_deref(),
        Some("four")
    );
    assert!(!base.join("current/songs").exists(), "the emptied folder");
    let gone = base.join("removed/2030-01-03/010203");
    assert_eq!(read(&gone, "a.txt").as_deref(), Some("one"));
    assert_eq!(read(&gone, "songs/b.txt").as_deref(), Some("two"));
    assert_eq!(read(&gone, "songs/c.txt").as_deref(), Some("three"));
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn what_the_job_leaves_out_is_neither_sent_nor_removed() {
    let (src, dest) = (temp("src3"), temp("dest3"));
    write(&src, "a.txt", "one", 1_000);
    write(&src, "a.part", "half", 1_000);
    write(&src, ".library/trash/old.jpg", "old", 1_000);
    let place = folder(&dest);
    // The destination already holds one the rules leave out, and a half-written file.
    let cur = dest.join("site/job/box/current");
    write(&cur, ".library/trash/kept.jpg", "kept", 500);
    write(&cur, "b.txt.0123abcd.partial", "ha", 500);
    let rules = ["/.library/trash/**", "*.part"];
    let mut sent = Sent::default();
    let p = run(&place, &src, &rules, "2030-01-02/030405", &mut sent);
    assert_eq!(p.files, 1);
    assert_eq!(read(&cur, "a.txt").as_deref(), Some("one"));
    assert_eq!(read(&cur, "a.part"), None);
    assert_eq!(read(&cur, ".library/trash/old.jpg"), None);
    assert_eq!(
        read(&cur, ".library/trash/kept.jpg").as_deref(),
        Some("kept")
    );
    assert_eq!(
        read(&cur, "b.txt.0123abcd.partial"),
        None,
        "the leftover is removed"
    );
    assert!(!dest.join("site/job/box/removed").exists());
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn a_file_whose_own_name_ends_in_partial_is_copied_as_any() {
    let d = idn_common::testing::TempDir::new("idn-own-partial-names");
    let (src, dest) = (d.join("src"), d.join("dest"));
    std::fs::create_dir_all(&dest).unwrap();
    write(&src, "a.txt", "one", 1_000);
    write(&src, "mix.partial", "mine", 1_000);
    let place = folder(&dest);
    let mut sent = Sent::default();
    let p = run(&place, &src, &[], "2030-01-02/030405", &mut sent);
    assert_eq!(p.files, 2);
    // Not sent again; once deleted here, kept in `removed` as any.
    let p = run(&place, &src, &[], "2030-01-03/030405", &mut sent);
    assert_eq!(p.files, 0);
    std::fs::remove_file(src.join("mix.partial")).unwrap();
    run(&place, &src, &[], "2030-01-04/030405", &mut sent);
    let base = dest.join("site/job/box");
    assert_eq!(read(&base.join("current"), "mix.partial"), None);
    let gone = base.join("removed/2030-01-04/030405");
    assert_eq!(read(&gone, "mix.partial").as_deref(), Some("mine"));
}

#[cfg(unix)]
#[test]
fn links_are_not_copied() {
    let (src, dest) = (temp("src4"), temp("dest4"));
    write(&src, "a.txt", "one", 1_000);
    std::os::unix::fs::symlink(under(&src, "a.txt"), under(&src, "link.txt")).unwrap();
    let place = folder(&dest);
    let p = run(&place, &src, &[], "2030-01-02/030405", &mut Sent::default());
    assert_eq!(p.files, 1);
    assert!(!dest.join("site/job/box/current/link.txt").exists());
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn a_copy_cut_at_a_look_ends_there_and_goes_on_next_time() {
    let (src, dest) = (temp("src5"), temp("dest5"));
    for n in 0..5 {
        write(&src, &format!("f{n}.txt"), "body", 1_000);
    }
    let place = folder(&dest);
    let mut sent = Sent::default();
    let end = sync(
        &place,
        None,
        &Limiter::new(""),
        &src,
        &Filter::default(),
        "site/job/box",
        "2030-01-02/030405",
        50,
        &mut sent,
        &mut |p| p.files >= 2,
    );
    assert!(matches!(end, Err(End::Cut)), "{end:?}");
    let cur = dest.join("site/job/box/current");
    assert_eq!(std::fs::read_dir(&cur).unwrap().count(), 2);
    let p = run(&place, &src, &[], "2030-01-02/040506", &mut sent);
    assert_eq!(p.files, 3);
    assert_eq!(std::fs::read_dir(&cur).unwrap().count(), 5);
    assert!(!dest.join("site/job/box/removed").exists());
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn old_removed_days_are_deleted_newer_ones_kept() {
    let dest = temp("dest6");
    let place = folder(&dest);
    let removed = dest.join("site/job/box/removed");
    write(&removed, "2001-02-03/010203/a.txt", "old", 1);
    write(&removed, "2999-01-01/010203/a.txt", "new", 1);
    write(&removed, "not-a-day/a.txt", "other", 1);
    // Found for the first time: new, whatever its date says.
    let mut ages = Ages::default();
    ages.run_ended(idn_common::epoch::secs());
    prune(&place, "site/job/box", &mut ages, 1, &|| false);
    assert!(removed.join("2001-02-03/010203/a.txt").exists());
    let mut ages = Ages::of(&["2001-02-03"], 30);
    prune(&place, "site/job/box", &mut ages, 30, &|| false);
    assert!(!removed.join("2001-02-03").exists());
    assert!(removed.join("2999-01-01/010203/a.txt").exists());
    assert!(removed.join("not-a-day/a.txt").exists());
    // No `removed` at all: nothing to do, nothing made.
    prune(&place, "site/other/box", &mut ages, 30, &|| false);
    assert!(!dest.join("site/other").exists());
    let _ = std::fs::remove_dir_all(&dest);
}

/// A stop is asked for within an old day too, which the next time goes on with.
#[test]
fn an_old_days_removal_stops_when_told() {
    let store = Store::default();
    for n in 1..=3 {
        store.files.lock().unwrap().insert(
            format!("site/job/box/removed/2001-02-03/010203/{n}.txt"),
            (b"x".to_vec(), 1),
        );
    }
    let left = || store.files.lock().unwrap().len();
    let mut ages = Ages::of(&["2001-02-03"], 30);
    prune(&store, "site/job/box", &mut ages, 30, &|| left() < 3);
    assert_eq!(left(), 2);
    prune(&store, "site/job/box", &mut ages, 30, &|| false);
    assert_eq!(left(), 0);
}

/// What cut-short runs of any machine left goes once old enough, in the copies alone.
#[test]
fn old_leftovers_of_every_copy_are_cleared_and_nothing_else() {
    let d = idn_common::testing::TempDir::new("idn-own-leftovers");
    let left = "x.mov.0123abcd.partial";
    let ours = [
        format!("IDN/media/box/current/a/{left}"),
        format!("IDN/media/other/removed/2030-01-02/030405/{left}"),
    ];
    let others = [
        format!("IDN/{left}"),
        format!("IDN/media/box/{left}"),
        format!("IDN/media/box/notes/{left}"),
        format!("elsewhere/media/box/current/{left}"),
        "IDN/media/box/current/x.mov".to_owned(),
    ];
    for f in ours.iter().chain(&others) {
        write(&d, f, "ha", 1_000);
    }
    let place = folder(&d);
    let own = ["IDN/new/box".to_owned()];
    let clear =
        |before, stop: bool| clear_leftovers(&place, "IDN", &own, false, before, &|| stop).unwrap();
    assert_eq!(clear(1_000, false), 0, "too young");
    // (Given an old time just now, as one is that is about to get its name.)
    assert_eq!(clear(2_000, false), 0, "being finished");
    let later = idn_common::epoch::secs() + 3_600;
    assert_eq!(clear(later, true), 0, "stopped");
    assert!(ours.iter().all(|f| d.join(f).exists()));
    assert_eq!(clear(later, false), 2);
    assert!(ours.iter().all(|f| !d.join(f).exists()));
    assert!(others.iter().all(|f| d.join(f).exists()));
    assert!(!d.join("IDN/new").exists());
}

/// Only the copies of others looked at, each in its `current`: its own next run clears a
/// machine's own.
#[test]
fn old_leftovers_of_the_others_alone_are_cleared_when_asked_so() {
    let d = idn_common::testing::TempDir::new("idn-own-leftovers-others");
    let left = "x.mov.0123abcd.partial";
    let gone = format!("IDN/media/gone/current/a/{left}");
    let kept = [
        format!("IDN/site/office/current/{left}"),
        format!("IDN/media/gone/removed/2030-01-02/030405/{left}"),
    ];
    for f in kept.iter().chain([&gone]) {
        write(&d, f, "ha", 1_000);
    }
    let own = ["IDN/site/office".to_owned()];
    let later = idn_common::epoch::secs() + 3_600;
    let cleared = clear_leftovers(&folder(&d), "IDN", &own, true, later, &|| false);
    assert_eq!(cleared.unwrap(), 1);
    assert!(!d.join(gone).exists());
    assert!(kept.iter().all(|f| d.join(f).exists()));
}

/// A whole file on its way to a name nothing has, and that isn't wanted here now: kept with
/// what the run removed, as it may be the only copy.
#[test]
fn a_whole_file_left_between_two_names_is_never_thrown_away() {
    let d = idn_common::testing::TempDir::new("idn-own-between");
    let (src, dest) = (d.join("src"), d.join("dest"));
    write(&src, "a.txt", "one", 1_000);
    write(&src, "b.txt", "changed", 5_000);
    let base = dest.join("site/job/box");
    let cur = base.join("current");
    write(&cur, "a.txt", "one", 1_000);
    // (Beside its file: half sent. The others: of a file deleted, and of one changed.)
    write(&cur, "a.txt.0123abcd.new.partial", "o", 1_000);
    write(&cur, "gone.txt.0123abcd.new.partial", "gone", 1_000);
    write(&cur, "b.txt.0123abcd.new.partial", "two", 1_000);
    let stamp = "2030-01-02/030405";
    run(&folder(&dest), &src, &[], stamp, &mut Sent::default());
    assert_eq!(std::fs::read_dir(&cur).unwrap().count(), 2);
    assert_eq!(read(&cur, "b.txt").as_deref(), Some("changed"));
    let removed = base.join("removed").join(stamp);
    assert_eq!(read(&removed, "gone.txt").as_deref(), Some("gone"));
    assert_eq!(read(&removed, "b.txt").as_deref(), Some("two"));
    assert_eq!(std::fs::read_dir(&removed).unwrap().count(), 2);
}

#[test]
fn a_folder_destination_refuses_paths_that_leave_it() {
    let dest = temp("dest7");
    let place = folder(&dest);
    for bad in ["../x", "a/../../x", "a//b", "a\\b"] {
        assert!(place.remove(bad).is_err(), "{bad}");
        assert!(place.rename("a", bad).is_err(), "{bad}");
    }
    assert!(place.remove_all("").is_err());
    let _ = std::fs::remove_dir_all(&dest);
}

/// A store that keeps no file times, in memory: each file's body and when it was put.
#[derive(Default)]
struct Store {
    files: Mutex<BTreeMap<String, (Vec<u8>, u64)>>,
    /// The time the next file is put at.
    clock: Mutex<u64>,
    puts: Mutex<Vec<String>>,
    /// How many files it takes at once (0: one), those on their way, and the most there were.
    takes: usize,
    busy: AtomicUsize,
    most: AtomicUsize,
    /// It refuses a file whose path ends so.
    refuses: Option<&'static str>,
    /// What it answers a copy of its own with instead of making it, and those it made.
    no_copies: Option<u16>,
    copied: Mutex<Vec<(String, String)>>,
    /// How many copies it was asked for.
    asked: AtomicUsize,
    /// Its copies come out empty, as from a store that takes one for a file put there.
    empties: bool,
}

impl Copier for Arc<Store> {
    fn copy(&self, from: &str, to: &str, _stop: &mut dyn FnMut() -> bool) -> io::Result<()> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if let Some(status) = self.no_copies {
            return Err(io::Error::other(idn_s3::Refusal {
                status,
                code: None,
                key_refused: false,
            }));
        }
        let at = *self.clock.lock().unwrap();
        let mut files = self.files.lock().unwrap();
        let mut body = files[from].0.clone();
        if self.empties {
            body.clear();
        }
        files.insert(to.to_owned(), (body, at));
        let made = (from.to_owned(), to.to_owned());
        self.copied.lock().unwrap().push(made);
        Ok(())
    }
}

impl Place for Store {
    fn reach(&self, _folder: &str) -> io::Result<()> {
        Ok(())
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let under = format!("{dir}/");
        let all: Vec<Entry> = self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(k, (b, t))| {
                Some(Entry {
                    path: k.strip_prefix(&under)?.to_owned(),
                    size: b.len() as u64,
                    modified: *t,
                })
            })
            .collect();
        all.into_iter().try_for_each(each)
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let under = format!("{dir}/");
        let files = self.files.lock().unwrap();
        let names: BTreeSet<String> = files
            .keys()
            .filter_map(|k| k.strip_prefix(&under)?.split_once('/'))
            .map(|(name, _)| name.to_owned())
            .collect();
        Ok(names.into_iter().collect())
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        let files = self.files.lock().unwrap();
        Ok(files.get(path).map(|(b, _)| b.len() as u64))
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        _with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let body = std::fs::read(from)?;
        let busy = self.busy.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(busy, Ordering::SeqCst);
        if self.takes > 1 {
            std::thread::sleep(Duration::from_millis(20));
        }
        let goes_on = moved(body.len() as u64, body.len() as u64);
        self.busy.fetch_sub(1, Ordering::SeqCst);
        if !goes_on {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        if self.refuses.is_some_and(|end| path.ends_with(end)) {
            return Err(io::Error::other("refused"));
        }
        let at = *self.clock.lock().unwrap();
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), (body, at));
        self.puts.lock().unwrap().push(path.to_owned());
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut f = self.files.lock().unwrap();
        let v = f
            .remove(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, from.to_owned()))?;
        f.insert(to.to_owned(), v);
        Ok(())
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.files.lock().unwrap().remove(path);
        Ok(())
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        let under = format!("{dir}/");
        self.files
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&under));
        Ok(())
    }

    /// (As a store does: one after the other.)
    fn remove_all_unless(&self, dir: &str, stop: &dyn Fn() -> bool) -> io::Result<()> {
        let under = format!("{dir}/");
        let mut all: Vec<String> = self.files.lock().unwrap().keys().cloned().collect();
        all.retain(|k| k.starts_with(&under));
        for path in all {
            if stop() {
                return Err(idn_rclone::place::stopped());
            }
            self.remove(&path)?;
        }
        Ok(())
    }

    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        match self.files.lock().unwrap().get(path) {
            Some((b, _)) => sink(b).map(|()| Some(b.len() as u64)),
            None => Ok(None),
        }
    }

    fn keeps_times(&self) -> bool {
        false
    }

    fn kept_sha256(&self, path: &str) -> io::Result<Option<String>> {
        let files = self.files.lock().unwrap();
        let sum = |b: &Vec<u8>| idn_open_protocol::hash::sha256_hex(b);
        Ok(files.get(path).map(|(b, _)| sum(b)))
    }

    fn at_once(&self) -> usize {
        self.takes.max(1)
    }
}

/// Files sent several at once to a store: one that fails takes nothing from the others, which
/// are remembered as sent, and the next copy sends that one alone. The speed limit is for all
/// of them together.
#[test]
fn several_files_sent_at_once_to_a_store_are_each_kept_track_of() {
    let src = temp("src-several");
    for n in 0..12 {
        write(&src, &format!("{n:02}.txt"), &"x".repeat(100), 1_000);
    }
    let mut store = Store {
        takes: 4,
        refuses: Some("current/05.txt"),
        ..Default::default()
    };
    *store.clock.lock().unwrap() = 9_000;
    let mut sent = Sent::default();
    let mut copy = |store: &Store, limit: &str, stamp: &str| {
        sync(
            store,
            None,
            &Limiter::new(limit),
            &src,
            &Filter::default(),
            "site/job/box",
            stamp,
            50,
            &mut sent,
            &mut |_| false,
        )
    };
    let began = Instant::now();
    // (1200 bytes at 2000 a second.)
    let Err(End::Failed(e)) = copy(&store, "2000B", "2030-01-02/030405") else {
        panic!("one was refused");
    };
    let took = began.elapsed();
    assert!(e.to_string().starts_with("05.txt: refused"), "{e}");
    assert!(took >= Duration::from_millis(550), "{took:?}");
    let most = store.most.load(Ordering::SeqCst);
    assert!((2..=4).contains(&most), "{most}");
    assert_eq!(store.puts.lock().unwrap().len(), 11);
    store.puts.lock().unwrap().clear();
    store.refuses = None;
    copy(&store, "", "2030-01-03/030405").unwrap();
    assert_eq!(*store.puts.lock().unwrap(), ["site/job/box/current/05.txt"]);
    assert_eq!(sent.files.len(), 12);
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn a_store_without_file_times_goes_by_what_was_sent() {
    let (src, work) = (temp("src8"), temp("work8"));
    write(&src, "a.txt", "one", 1_000);
    write(&src, "b.txt", "two", 2_000);
    let store = Store::default();
    *store.clock.lock().unwrap() = 9_000;
    let file = work.join("sent.json");
    let mut sent = Sent::load(&file);
    let p = run(&store, &src, &[], "2030-01-02/030405", &mut sent);
    assert_eq!(p.files, 2);
    // Remembered across runs: nothing is sent again.
    let mut sent = Sent::load(&file);
    assert_eq!(sent.files.len(), 2);
    let p = run(&store, &src, &[], "2030-01-03/030405", &mut sent);
    assert_eq!(p.files, 0);
    // A file put back as it was earlier (the same size, an older time): the store's
    // copy is newer than it, yet it differs from what was sent, so it goes again.
    write(&src, "a.txt", "ONE", 500);
    let p = run(&store, &src, &[], "2030-01-04/030405", &mut sent);
    assert_eq!(p.files, 1);
    let f = store.files.lock().unwrap();
    assert_eq!(f["site/job/box/current/a.txt"].0, b"ONE");
    assert_eq!(f["site/job/box/removed/2030-01-04/030405/a.txt"].0, b"one");
    drop(f);
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn what_was_sent_forgotten_the_stores_own_times_decide() {
    let src = temp("src9");
    write(&src, "a.txt", "one", 1_000);
    write(&src, "b.txt", "two", 20_000);
    let store = Store::default();
    // The store already holds both, put there at 9000: the first is newer than its
    // file (the same), the second older than its file (changed since).
    for name in ["a.txt", "b.txt"] {
        store.files.lock().unwrap().insert(
            format!("site/job/box/current/{name}"),
            (b"old".to_vec(), 9_000),
        );
    }
    let mut sent = Sent::default();
    let p = run(&store, &src, &[], "2030-01-02/030405", &mut sent);
    assert_eq!(p.files, 1);
    // (Put under a name of its own, then moved.)
    let puts = store.puts.lock().unwrap().clone();
    assert_eq!(puts.len(), 1);
    assert_eq!(replaced_by(&puts[0]), Some("site/job/box/current/b.txt"));
    // (And now both are remembered.)
    assert_eq!(sent.files.len(), 2);
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn a_file_that_cant_be_sent_fails_the_copy_after_the_others_went() {
    struct Refusing(Store);
    impl Place for Refusing {
        fn reach(&self, f: &str) -> io::Result<()> {
            self.0.reach(f)
        }
        fn files(&self, d: &str, e: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
            self.0.files(d, e)
        }
        fn folders(&self, d: &str) -> io::Result<Vec<String>> {
            self.0.folders(d)
        }
        fn size(&self, p: &str) -> io::Result<Option<u64>> {
            self.0.size(p)
        }
        fn put(
            &self,
            path: &str,
            from: &Path,
            with: PutAs<'_>,
            moved: &mut dyn FnMut(u64, u64) -> bool,
        ) -> io::Result<()> {
            if path.ends_with("bad.txt") {
                return Err(io::Error::other("refused"));
            }
            self.0.put(path, from, with, moved)
        }
        fn rename(&self, a: &str, b: &str) -> io::Result<()> {
            self.0.rename(a, b)
        }
        fn remove(&self, p: &str) -> io::Result<()> {
            self.0.remove(p)
        }
        fn remove_all(&self, d: &str) -> io::Result<()> {
            self.0.remove_all(d)
        }
        fn read(
            &self,
            p: &str,
            s: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        ) -> io::Result<Option<u64>> {
            self.0.read(p, s)
        }
        fn keeps_times(&self) -> bool {
            false
        }
    }
    let src = temp("src10");
    write(&src, "a.txt", "one", 1_000);
    write(&src, "bad.txt", "two", 1_000);
    write(&src, "c.txt", "three", 1_000);
    let store = Refusing(Store::default());
    // The store already holds one that is here and one that no longer is.
    for name in ["a.txt", "gone.txt"] {
        store
            .0
            .files
            .lock()
            .unwrap()
            .insert(format!("site/job/box/current/{name}"), (b"x".to_vec(), 1));
    }
    let end = sync(
        &store,
        None,
        &Limiter::new(""),
        &src,
        &Filter::default(),
        "site/job/box",
        "2030-01-02/030405",
        50,
        &mut Sent::default(),
        &mut |_| false,
    );
    let Err(End::Failed(e)) = end else {
        panic!("{end:?}");
    };
    assert!(e.to_string().contains("bad.txt: refused"), "{e}");
    let f = store.0.files.lock().unwrap();
    assert!(f.contains_key("site/job/box/current/a.txt"));
    assert!(f.contains_key("site/job/box/current/c.txt"));
    // Nothing is moved away by a run that couldn't send everything.
    assert!(f.contains_key("site/job/box/current/gone.txt"));
    drop(f);
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn the_speed_limit_slows_a_copy_and_a_look_still_comes() {
    let (src, dest) = (temp("src11"), temp("dest11"));
    write(&src, "a.bin", &"x".repeat(3_000), 1_000);
    let place = folder(&dest);
    let began = SystemTime::now();
    let mut looks = 0;
    sync(
        &place,
        None,
        // 2 KiB a second: 3000 bytes take about a second and a half.
        &Limiter::new("2"),
        &src,
        &Filter::default(),
        "site/job/box",
        "2030-01-02/030405",
        50,
        &mut Sent::default(),
        &mut |_| {
            looks += 1;
            false
        },
    )
    .unwrap();
    let took = began.elapsed().unwrap();
    assert!(took >= Duration::from_millis(1_000), "{took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert!(looks >= 4, "{looks}");
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dest);
}

/// A time (Unix seconds) after noon of the day `n` of January 2030 in every time zone, and before
/// the day after the next.
fn january(n: u64) -> u64 {
    (crate::backup::days_since_1970("2030-01-01").unwrap() + n) * 86_400 + 7_200
}

/// A copy of `src` into `store` by a run on the day `n` of January 2030, renamed files copied
/// by the store itself.
fn run_copying(store: &Arc<Store>, src: &Path, n: u64, sent: &mut Sent) -> Progress {
    *store.clock.lock().unwrap() = january(n);
    let mut last = Progress::default();
    let copies = Copies::by(Box::new(store.clone()));
    sync(
        store.as_ref(),
        Some(&copies),
        &Limiter::new(""),
        src,
        &Filter::default(),
        "site/job/box",
        &format!("2030-01-{n:02}/120000"),
        50,
        sent,
        &mut |p| {
            last = p.clone();
            false
        },
    )
    .unwrap();
    last
}

/// A renamed file is copied by the store from the one under its old path, which goes to
/// `removed`; one of the same size and time that holds something else is sent.
#[test]
fn a_renamed_file_is_copied_by_the_store_itself() {
    let src = temp("src-renamed");
    write(&src, "old.wav", "the song", 1_000);
    write(&src, "other.wav", "whatever", 1_000);
    write(&src, "stays.txt", "here", 1_000);
    let store = Arc::new(Store::default());
    let mut sent = Sent::default();
    let p = run_copying(&store, &src, 2, &mut sent);
    assert_eq!((p.files, p.copied), (3, 0));
    store.puts.lock().unwrap().clear();
    std::fs::create_dir(src.join("songs")).unwrap();
    std::fs::rename(src.join("old.wav"), src.join("songs/new.wav")).unwrap();
    std::fs::remove_file(src.join("other.wav")).unwrap();
    write(&src, "another.wav", "not that", 1_000);
    let p = run_copying(&store, &src, 5, &mut sent);
    assert_eq!((p.files, p.bytes, p.copied, p.copied_bytes), (1, 8, 1, 8));
    let at = |path: &str| format!("site/job/box/{path}");
    assert_eq!(*store.puts.lock().unwrap(), [at("current/another.wav")]);
    assert_eq!(
        *store.copied.lock().unwrap(),
        [(at("current/old.wav"), at("current/songs/new.wav"))]
    );
    let held: Vec<String> = store.files.lock().unwrap().keys().cloned().collect();
    assert_eq!(
        held,
        [
            at("current/another.wav"),
            at("current/songs/new.wav"),
            at("current/stays.txt"),
            at("removed/2030-01-05/120000/old.wav"),
            at("removed/2030-01-05/120000/other.wav"),
        ]
    );
    // As of the day before, it has its old name.
    let day = Some("2030-01-04");
    let was = crate::restore::copy_as_of(store.as_ref(), "site/job/box", day, &|| false).unwrap();
    let names: Vec<&str> = was.keys().map(String::as_str).collect();
    assert_eq!(names, ["old.wav", "other.wav", "stays.txt"]);
    // And nothing is left to do.
    let p = run_copying(&store, &src, 6, &mut sent);
    assert_eq!((p.files, p.copied), (0, 0));
    let _ = std::fs::remove_dir_all(&src);
}

/// A file renamed over another: that one's copy is kept in `removed`.
#[test]
fn a_file_renamed_over_another_keeps_that_ones_copy() {
    for no_copies in [None, Some(501)] {
        let src = temp("src-renamed-over");
        write(&src, "a.wav", "take one", 1_000);
        write(&src, "b.wav", "take two!", 2_000);
        let store = Arc::new(Store {
            no_copies,
            ..Default::default()
        });
        let mut sent = Sent::default();
        run_copying(&store, &src, 2, &mut sent);
        std::fs::rename(src.join("b.wav"), src.join("a.wav")).unwrap();
        let p = run_copying(&store, &src, 5, &mut sent);
        let copied = u64::from(no_copies.is_none());
        assert_eq!((p.files, p.copied), (1 - copied, copied));
        let files = store.files.lock().unwrap();
        let body = |path: &str| files[&format!("site/job/box/{path}")].0.clone();
        assert_eq!(body("current/a.wav"), b"take two!");
        assert_eq!(body("removed/2030-01-05/120000/a.wav"), b"take one");
        assert_eq!(body("removed/2030-01-05/120000/b.wav"), b"take two!");
        assert_eq!(files.len(), 3);
        drop(files);
        let _ = std::fs::remove_dir_all(&src);
    }
}

/// A store that makes no such copy is asked once in a round, and sent the files; so is one
/// whose copy isn't the file.
#[test]
fn a_store_that_makes_no_copies_is_sent_renamed_files() {
    let odd = [(Some(501), false), (Some(405), false), (None, true)];
    for (no_copies, empties) in odd {
        let src = temp("src-renamed-sent");
        write(&src, "a.wav", "one", 1_000);
        write(&src, "b.wav", "three", 1_000);
        let store = Arc::new(Store {
            no_copies,
            empties,
            ..Default::default()
        });
        let mut sent = Sent::default();
        run_copying(&store, &src, 2, &mut sent);
        std::fs::create_dir(src.join("songs")).unwrap();
        for name in ["a.wav", "b.wav"] {
            std::fs::rename(src.join(name), src.join("songs").join(name)).unwrap();
        }
        let p = run_copying(&store, &src, 5, &mut sent);
        assert_eq!((p.files, p.bytes, p.copied), (2, 8, 0), "{no_copies:?}");
        assert_eq!(store.asked.load(Ordering::SeqCst), 1, "{no_copies:?}");
        let files = store.files.lock().unwrap();
        let body = |path: &str| files[&format!("site/job/box/{path}")].0.clone();
        assert_eq!(body("current/songs/a.wav"), b"one");
        assert_eq!(body("current/songs/b.wav"), b"three");
        assert_eq!(body("removed/2030-01-05/120000/a.wav"), b"one");
        drop(files);
        let _ = std::fs::remove_dir_all(&src);
    }
}

/// A copy into a real S3 store and back, when `IDN_TEST_S3` names one
/// (`endpoint,region,bucket,access key,secret key`): everything under a folder of its
/// own there, removed at the end.
#[test]
fn a_real_store_takes_a_copy_keeps_what_was_removed_and_reads_back() {
    let Some(v) = idn_common::testing::need_value("s3", "IDN_TEST_S3") else {
        return;
    };
    let p: Vec<&str> = v.split(',').map(str::trim).collect();
    assert_eq!(p.len(), 5, "IDN_TEST_S3");
    let top = format!("idn-own-test-{}", idn_common::epoch::millis());
    let remote = Remote::S3 {
        provider: String::new(),
        endpoint: p[0].into(),
        region: p[1].into(),
        access_key: p[3].into(),
        secret_key: p[4].into(),
        bucket: p[2].into(),
        path: top.clone(),
        path_style: None,
        ca: None,
    };
    let place = idn_rclone::place::open(&remote).unwrap().unwrap();
    assert!(!place.keeps_times());
    place.reach("").unwrap();
    let src = temp("src-live");
    write(&src, "a.txt", "one", 1_000);
    write(&src, "songs/b é+#.txt", "two", 2_000);
    write(&src, "songs/c.txt", "three", 3_000);
    let mut sent = Sent::default();
    let p = run(place.as_ref(), &src, &[], "2001-02-03/030405", &mut sent);
    assert_eq!((p.files, p.bytes), (3, 11));
    // Unchanged: nothing sent, with and without what was remembered.
    let p = run(place.as_ref(), &src, &[], "2001-02-03/030406", &mut sent);
    assert_eq!(p.files, 0);
    let p = run(
        place.as_ref(),
        &src,
        &[],
        "2001-02-03/030407",
        &mut Sent::default(),
    );
    assert_eq!(p.files, 0);
    // One renamed, copied by the store itself; and back.
    let copies = Copies::of(&remote).unwrap();
    let there = [("songs/c.txt", "c2.txt"), ("c2.txt", "songs/c.txt")];
    for (n, (from, to)) in there.into_iter().enumerate() {
        std::fs::rename(under(&src, from), under(&src, to)).unwrap();
        let mut p = Progress::default();
        sync(
            place.as_ref(),
            Some(&copies),
            &Limiter::new(""),
            &src,
            &Filter::default(),
            "site/job/box",
            &format!("2001-02-03/03050{n}"),
            50,
            &mut sent,
            &mut |now| {
                p = now.clone();
                false
            },
        )
        .unwrap();
        assert_eq!((p.files, p.copied, p.copied_bytes), (0, 1, 5), "{to}");
    }
    place.remove_all("site/job/box/removed/2001-02-03").unwrap();
    // One changed, one deleted.
    write(&src, "a.txt", "ONE", 5_000);
    std::fs::remove_file(under(&src, "songs/b é+#.txt")).unwrap();
    let p = run(place.as_ref(), &src, &[], "2001-02-03/040506", &mut sent);
    assert_eq!(p.files, 1);
    let mut names = Vec::new();
    place
        .files("site/job/box", &mut |e| {
            names.push(e.path);
            Ok(())
        })
        .unwrap();
    names.sort();
    assert_eq!(
        names,
        [
            "current/a.txt",
            "current/songs/c.txt",
            "removed/2001-02-03/040506/a.txt",
            "removed/2001-02-03/040506/songs/b é+#.txt",
        ]
    );
    let body = |path: &str| {
        let mut b = Vec::new();
        let n = place
            .read(path, &mut |x| {
                b.extend_from_slice(x);
                Ok(())
            })
            .unwrap();
        n.map(|_| String::from_utf8(b).unwrap())
    };
    assert_eq!(body("site/job/box/current/a.txt").as_deref(), Some("ONE"));
    assert_eq!(
        body("site/job/box/removed/2001-02-03/040506/a.txt").as_deref(),
        Some("one")
    );
    assert_eq!(body("site/job/box/current/none.txt"), None);
    assert_eq!(place.folders("site/job").unwrap(), ["box"]);
    assert_eq!(
        place.folders("site/job/box").unwrap(),
        ["current", "removed"]
    );
    assert!(place.folders("site/nothing").unwrap().is_empty());
    // The old day goes; then the whole test folder.
    let mut ages = Ages::of(&["2001-02-03"], 30);
    prune(place.as_ref(), "site/job/box", &mut ages, 30, &|| false);
    assert!(place.folders("site/job/box/removed").unwrap().is_empty());
    place.remove_all("site").unwrap();
    assert!(place.folders("").unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&src);
}

#[test]
fn an_empty_folder_never_moves_its_whole_copy_away() {
    let (src, dest) = (temp("src12"), temp("dest12"));
    write(&src, "a.txt", "one", 1_000);
    write(&src, "songs/b.txt", "two", 2_000);
    let place = folder(&dest);
    let mut sent = Sent::default();
    run(&place, &src, &[], "2030-01-02/030405", &mut sent);
    // The wrong folder, or a disk that isn't there: nothing in it.
    let empty = temp("src12-empty");
    let end = sync(
        &place,
        None,
        &Limiter::new(""),
        &empty,
        &Filter::default(),
        "site/job/box",
        "2030-01-03/030405",
        50,
        &mut sent,
        &mut |_| false,
    );
    let Err(End::Failed(e)) = end else {
        panic!("{end:?}");
    };
    assert!(e.to_string().contains("has no files"), "{e}");
    let base = dest.join("site/job/box");
    assert_eq!(read(&base.join("current"), "a.txt").as_deref(), Some("one"));
    assert!(!base.join("removed").exists());
    // A program that wrote its own notes into the empty folder since (a library's index,
    // in a hidden folder at the top) doesn't make it one that holds files.
    write(&empty, ".library/index.cbor", "new", 9_000);
    let end = sync(
        &place,
        None,
        &Limiter::new(""),
        &empty,
        &Filter::default(),
        "site/job/box",
        "2030-01-03/030406",
        50,
        &mut sent,
        &mut |_| false,
    );
    assert!(matches!(end, Err(End::Failed(_))), "{end:?}");
    assert!(!base.join("removed").exists());
    assert!(!base.join("current/.library").exists());
    std::fs::remove_dir_all(under(&empty, ".library")).unwrap();
    // An empty folder whose copy is empty too (or holds only what the job leaves
    // out) is no error.
    let fresh = temp("dest12-fresh");
    run(&folder(&fresh), &empty, &[], "2030-01-03/030405", &mut sent);
    // One file left: the others go as ever.
    std::fs::remove_file(under(&src, "songs/b.txt")).unwrap();
    run(&place, &src, &[], "2030-01-04/030405", &mut sent);
    assert!(base.join("removed/2030-01-04/030405/songs/b.txt").exists());
    for d in [src, dest, empty, fresh] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn a_folder_set_to_be_made_is_made_by_a_copy_never_by_a_read() {
    let (src, base) = (temp("src13"), temp("dest13"));
    write(&src, "a.txt", "one", 1_000);
    let at = |path: &Path, mount: Option<&Path>, create: bool| {
        FolderPlace::new(&Remote::Folder {
            path: path.to_string_lossy().into_owned(),
            mount: mount.map(|m| m.to_string_lossy().into_owned()),
            create,
        })
        .unwrap()
    };
    let dest = base.join("new/copies");
    let place = at(&dest, None, true);
    // A listing, a read, a removal: nothing there, nothing made.
    let mut n = 0;
    place
        .files("site", &mut |_| {
            n += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(n, 0);
    assert!(place.folders("").unwrap().is_empty());
    assert_eq!(place.read("site/a.txt", &mut |_| Ok(())).unwrap(), None);
    place.remove("site/a.txt").unwrap();
    place.remove_all("site").unwrap();
    assert!(place.rename("site/a.txt", "site/b.txt").is_err());
    assert!(!base.join("new").exists(), "nothing made by a read");
    // Reached before a copy: made.
    place.reach("").unwrap();
    assert!(dest.is_dir());
    // A copy alone makes it too.
    std::fs::remove_dir_all(base.join("new")).unwrap();
    run(&place, &src, &[], "2030-01-02/030405", &mut Sent::default());
    assert_eq!(
        read(&dest.join("site/job/box/current"), "a.txt").as_deref(),
        Some("one")
    );
    // Not set: refused, nothing made.
    let plain = at(&base.join("plain"), None, false);
    assert_eq!(plain.reach("").unwrap_err().kind(), io::ErrorKind::NotFound);
    let from = under(&src, "a.txt");
    assert!(
        plain
            .put("a.txt", &from, PutAs::default(), &mut |_, _| true)
            .is_err()
    );
    assert!(plain.files("", &mut |_| Ok(())).is_err());
    assert!(!base.join("plain").exists());
    // Its share not mounted (a plain folder named as the mount): never made under it.
    let share = base.join("share");
    std::fs::create_dir_all(&share).unwrap();
    let unmounted = at(&share.join("idn"), Some(share.as_path()), true);
    assert!(unmounted.reach("").is_err());
    assert!(
        unmounted
            .put("a.txt", &from, PutAs::default(), &mut |_, _| true)
            .is_err()
    );
    assert!(!share.join("idn").exists(), "nothing made under the mount");
    for d in [src, base] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// [`sync`] of `src` with `percent` to hold back by: what it was refused with, if so.
fn refused(
    place: &dyn Place,
    src: &Path,
    rules: &[&str],
    percent: u32,
    sent: &mut Sent,
) -> Option<String> {
    refused_by(place, src, &Filter::new(rules), percent, sent)
}

/// [`refused`], with what is left out and gone on purpose as `filter` says.
fn refused_by(
    place: &dyn Place,
    src: &Path,
    filter: &Filter,
    percent: u32,
    sent: &mut Sent,
) -> Option<String> {
    match sync(
        place,
        None,
        &Limiter::new(""),
        src,
        filter,
        "site/job/box",
        "2030-01-03/030405",
        percent,
        sent,
        &mut |_| false,
    ) {
        Ok(()) => None,
        Err(End::Failed(e)) => Some(e.to_string()),
        Err(End::Cut) => panic!("cut"),
    }
}

#[test]
fn a_folder_without_most_of_its_files_leaves_the_copy_as_it_is() {
    let d = idn_common::testing::TempDir::new("idn-own-hold-back");
    let (src, dest) = (d.join("src"), d.join("dest"));
    std::fs::create_dir_all(&dest).unwrap();
    for n in 0..16 {
        write(&src, &format!("songs/{n}.txt"), &format!("song {n}"), 1_000);
    }
    write(&src, ".library/index.cbor", "index", 1_000);
    let place = folder(&dest);
    let mut sent = Sent::default();
    run(&place, &src, &[], "2030-01-02/030405", &mut sent);
    let base = dest.join("site/job/box");
    let left = |n: usize| {
        (0..16)
            .filter(|i| read(&base.join("current"), &format!("songs/{i}.txt")).is_some())
            .count()
            == n
    };
    // Its disk not there, a program having begun afresh in the empty mount point: a file
    // of another name is there, none of those the copy has.
    let other = d.join("other");
    write(&other, "readme.txt", "new", 9_000);
    let why = refused(&place, &other, &[], 50, &mut sent).unwrap();
    assert!(
        why.contains("16 of the 16 files") && why.contains("hold_back_percent"),
        "{why}"
    );
    // (A share of 100: held back all the same when all are gone.)
    assert!(refused(&place, &other, &[], 100, &mut sent).is_some());
    assert!(left(16) && !base.join("removed").exists());
    assert_eq!(read(&base.join("current"), "readme.txt"), None);
    // More than half gone at once: held back, what is new not sent either.
    for n in 0..10 {
        std::fs::remove_file(under(&src, &format!("songs/{n}.txt"))).unwrap();
    }
    write(&src, "new.txt", "new", 9_000);
    let why = refused(&place, &src, &[], 50, &mut sent).unwrap();
    assert!(why.contains("10 of the 16 files"), "{why}");
    assert!(left(16) && !base.join("removed").exists());
    assert_eq!(read(&base.join("current"), "new.txt"), None);
    // What the job leaves out isn't counted: of the 10 others none is here.
    let rules: Vec<String> = (10..16).map(|n| format!("/songs/{n}.*")).collect();
    let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
    let why = refused(&place, &src, &rules, 100, &mut sent).unwrap();
    assert!(why.contains("10 of the 10 files"), "{why}");
    assert!(left(16));
    // Told a greater share: they go, kept in the run's folder.
    assert_eq!(refused(&place, &src, &[], 63, &mut sent), None);
    assert!(left(6));
    assert_eq!(
        read(&base.join("removed/2030-01-03/030405"), "songs/0.txt").as_deref(),
        Some("song 0")
    );
    let empty = d.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    assert!(refused(&place, &empty, &[], 0, &mut sent).is_some());
}

/// Files a library keeps in its bucket alone leave the copy as deleted ones do, and are not
/// taken for lost; the others still are.
#[test]
fn files_in_the_bucket_alone_are_not_taken_for_lost() {
    let d = idn_common::testing::TempDir::new("idn-own-hold-back-bucket");
    // `had` files copied, the first `gone` then deleted, `bucket` of them being in the bucket
    // alone (under the folder's old name `was` there): what the next run was refused with,
    // and how many files its copy and its `removed` have then.
    let look = |had: u64, gone: u64, bucket: u64, was: &str| {
        let at = d.join(format!("{had}-{gone}-{bucket}-{was}"));
        let (src, dest) = (at.join("src"), at.join("dest"));
        std::fs::create_dir_all(&dest).unwrap();
        let body = |n: u64| format!("song {n}");
        for n in 0..had {
            write(&src, &format!("songs/{n}.txt"), &body(n), 1_000 + 10 * n);
        }
        write(&src, ".library/index.cbor", "index", 1_000);
        let (place, mut sent) = (folder(&dest), Sent::default());
        run(&place, &src, &[], "2030-01-02/030405", &mut sent);
        for n in 0..gone {
            std::fs::remove_file(under(&src, &format!("songs/{n}.txt"))).unwrap();
        }
        let files = (0..bucket).map(|n| Entry {
            path: format!("{was}/{n}.txt"),
            size: body(n).len() as u64,
            modified: 1_000 + 10 * n,
        });
        let filter = Filter::default().with_in_bucket(files.collect());
        let why = refused_by(&place, &src, &filter, 50, &mut sent);
        let count = |dir: &str| {
            let mut n = 0;
            let _ = place.files(&format!("site/job/box/{dir}"), &mut |e| {
                n += u64::from(e.path.ends_with(".txt"));
                Ok(())
            });
            n
        };
        (why, count("current"), count("removed"))
    };
    // All that are gone: the run goes on, and they are kept in its folder.
    assert_eq!(look(10, 8, 8, "songs"), (None, 2, 8));
    // Moved to another folder since the copy, and then sent there.
    assert_eq!(look(10, 8, 8, "moved"), (None, 2, 8));
    // Two of them: the six others are too many.
    let (why, copied, removed) = look(10, 8, 2, "songs");
    let why = why.unwrap();
    assert!(
        why.contains("6 of the 10 files") && why.contains("(2 more are in the library's bucket"),
        "{why}"
    );
    assert_eq!((copied, removed), (10, 0));
    // The share is of those that should be here.
    let (why, copied, _) = look(40, 30, 20, "songs");
    assert!(why.is_none(), "10 of 20 is no more than half: {why:?}");
    assert_eq!(copied, 10);
    let (why, copied, _) = look(40, 31, 20, "songs");
    assert!(why.unwrap().contains("11 of the 20 files"));
    assert_eq!(copied, 40);
    // Few are left here: one of them gone holds nothing back.
    assert_eq!(look(20, 19, 18, "songs"), (None, 1, 19));
    // None left here: every one in the bucket, or one that isn't.
    assert_eq!(look(12, 12, 12, "songs"), (None, 0, 12));
    let (why, copied, removed) = look(12, 12, 11, "songs");
    assert!(
        why.unwrap()
            .contains("no files while its copy has 1 (11 more")
    );
    assert_eq!((copied, removed), (12, 0));
}

/// A copy of a few files may lose all of them at once, each replaced under a new name: the
/// run goes on. From a set number of files on it is held back; an empty folder always is.
#[test]
fn a_folder_of_few_files_may_have_all_of_them_replaced() {
    let d = idn_common::testing::TempDir::new("idn-own-hold-back-few");
    let empty = d.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    // `had` files copied, `gone` of them deleted and `new` others made: what the next run
    // was refused with, and the files its copy has then.
    let look = |had: usize, gone: usize, new: usize, percent: u32| {
        let at = d.join(format!("{had}-{gone}-{new}-{percent}"));
        let (src, dest) = (at.join("src"), at.join("dest"));
        std::fs::create_dir_all(&dest).unwrap();
        for n in 0..had {
            write(&src, &format!("old-{n}.txt"), &format!("old {n}"), 1_000);
        }
        let (place, mut sent) = (folder(&dest), Sent::default());
        run(&place, &src, &[], "2030-01-02/030405", &mut sent);
        // Its disk not there: held back at any size and with any share.
        let why = refused(&place, &empty, &[], percent, &mut sent).unwrap();
        assert!(why.contains(&format!("its copy has {had}")), "{why}");
        assert_eq!(
            why.contains("hold_back_percent"),
            had >= HOLD_BACK_MIN_FILES,
            "{why}"
        );
        for n in 0..gone {
            std::fs::remove_file(under(&src, &format!("old-{n}.txt"))).unwrap();
        }
        for n in 0..new {
            write(&src, &format!("new-{n}.txt"), &format!("newer {n}"), 9_000);
        }
        let why = refused(&place, &src, &[], percent, &mut sent);
        let mut copied = 0;
        place
            .files("site/job/box/current", &mut |_| {
                copied += 1;
                Ok(())
            })
            .unwrap();
        (why, copied)
    };
    assert_eq!(look(2, 2, 2, 50), (None, 2));
    assert_eq!(look(9, 9, 1, 50), (None, 1));
    // As many as the least, all gone.
    let (why, copied) = look(10, 10, 1, 50);
    assert!(why.unwrap().contains("10 of the 10 files"));
    assert_eq!(copied, 10);
    let (why, copied) = look(12, 7, 0, 50);
    assert!(why.unwrap().contains("7 of the 12 files"));
    assert_eq!(copied, 12);
    // No more than the share; and a share of 0, which leaves only the empty folder.
    assert_eq!(look(12, 6, 0, 50), (None, 6));
    assert_eq!(look(12, 12, 1, 0), (None, 1));
}

#[test]
fn files_moved_to_other_folders_are_not_taken_for_lost() {
    let d = idn_common::testing::TempDir::new("idn-own-hold-back-moved");
    let src = d.join("src");
    for n in 0..12 {
        write(&src, &format!("a/{n}.txt"), &format!("song {n}"), 1_000 + n);
    }
    let dest = d.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    let store = Store::default();
    *store.clock.lock().unwrap() = 50_000;
    let kept = folder(&dest);
    let places: [(&dyn Place, Sent); 2] = [
        (&kept, Sent::default()),
        (&store, Sent::load(&d.join("sent.json"))),
    ];
    let mut at = "a";
    for (k, (place, mut sent)) in places.into_iter().enumerate() {
        run(place, &src, &[], "2030-01-02/030405", &mut sent);
        // All of them, in a folder of another name.
        let to = ["b", "c"][k];
        std::fs::rename(src.join(at), src.join(to)).unwrap();
        at = to;
        assert_eq!(refused(place, &src, &[], 50, &mut sent), None);
        let mut names = Vec::new();
        place
            .files("site/job/box/current", &mut |e| {
                names.push(e.path);
                Ok(())
            })
            .unwrap();
        names.sort();
        let mut want: Vec<String> = (0..12).map(|n| format!("{to}/{n}.txt")).collect();
        want.sort();
        assert_eq!(names, want);
    }
}

/// Through rclone: a folder whose disk isn't there, or that lost most of its files, is
/// refused; one put in another order isn't.
#[test]
fn a_folder_without_its_files_is_held_back_through_rclone_too() {
    let d = idn_common::testing::TempDir::new("idn-own-hold-back-rclone");
    let (root, src) = (d.join("remote"), d.join("media"));
    std::fs::create_dir_all(&root).unwrap();
    for n in 0..12u64 {
        write(
            &src,
            &format!("songs/{n}.wav"),
            &format!("song {n}"),
            1_000 + n,
        );
    }
    let r = Stand::default();
    let stop = AtomicBool::new(false);
    let remote = folder(&root).remote().clone();
    let p = RclonePlace::new(&r, &remote, &d.join("tmp"), &stop);
    let mut sent = Sent::default();
    let mut ask = |src: &Path| refused(&p, src, &[], 50, &mut sent);
    let empty = d.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    // No copy yet: nothing to lose.
    assert_eq!(ask(&empty), None);
    assert_eq!(ask(&src), None);
    std::fs::rename(src.join("songs"), src.join("sunday")).unwrap();
    assert_eq!(ask(&src), None);
    let cur = root.join("site/job/box/current");
    assert!(cur.join("sunday/3.wav").exists());
    assert!(!cur.join("songs").exists(), "the emptied folder");
    for n in 0..7 {
        std::fs::remove_file(src.join(format!("sunday/{n}.wav"))).unwrap();
    }
    assert!(ask(&src).unwrap().contains("7 of the 12 files"));
    assert!(ask(&empty).unwrap().contains("has no files"));
    assert_eq!(std::fs::read_dir(cur.join("sunday")).unwrap().count(), 12);
}

/// What a run of [`through_rclone`] is ended by, at a call to rclone.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ends {
    /// The copy told to stop: calls are still answered.
    Stop,
    /// The connection lost: no call is answered from then on.
    Lost,
}

/// What rclone says of a remote that takes two names that differ only in their letters' case
/// for one, as a share.
fn a_share() -> Option<Value> {
    Some(json!({"Precision": 100, "Features": {"CaseInsensitive": true}}))
}

/// A copy of `src` to the folder `root` through rclone, a share to it, ended at its call number `at` (0
/// the first): whether it got that far.
fn through_rclone(src: &Path, root: &Path, stamp: &str, ends: Ends, at: usize) -> bool {
    through_rclone_as(a_share(), src, root, stamp, ends, at)
}

/// [`through_rclone`], the remote being what `info` says.
fn through_rclone_as(
    info: Option<Value>,
    src: &Path,
    root: &Path,
    stamp: &str,
    ends: Ends,
    at: usize,
) -> bool {
    let stop = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let (told, seen) = (stop.clone(), calls.clone());
    let r = Stand {
        info,
        fails: Some(Box::new(move |_, _| {
            let n = seen.fetch_add(1, Ordering::Relaxed);
            if n >= at && ends == Ends::Stop {
                told.store(true, Ordering::Relaxed);
            }
            (n >= at && ends == Ends::Lost).then(|| "connection reset".into())
        })),
        ..Default::default()
    };
    let remote = folder(root).remote().clone();
    let place = RclonePlace::new(&r, &remote, &root.join("../tmp"), &stop);
    let done = sync(
        &place,
        None,
        &Limiter::default(),
        src,
        &Filter::default(),
        "site/job/box",
        stamp,
        50,
        &mut Sent::default(),
        &mut |_| stop.load(Ordering::Relaxed),
    );
    let reached = calls.load(Ordering::Relaxed) > at;
    assert!(reached || done.is_ok(), "{done:?}");
    reached
}

/// A changed file, its copy ended at every call to rclone in turn: its old or its new
/// version is there after each, under its name unless the connection was lost between two
/// moves, and then the next run gives it its name first.
#[test]
fn a_changed_files_copy_ended_anywhere_leaves_the_old_or_the_new() {
    let d = idn_common::testing::TempDir::new("idn-own-steps");
    let src = d.join("src");
    let mut between = 0;
    for ends in [Ends::Stop, Ends::Lost] {
        for at in 0.. {
            assert!(at < 500, "the copy never ends");
            let root = d.join(format!("{ends:?}-{at}/dest"));
            std::fs::create_dir_all(&root).unwrap();
            write(&src, "a.txt", "old", 1_000);
            let first = "2030-01-02/030405";
            run(&folder(&root), &src, &[], first, &mut Sent::default());
            write(&src, "a.txt", "newer", 5_000);
            let reached = through_rclone(&src, &root, "2030-01-03/030405", ends, at);
            let cur = root.join("site/job/box/current");
            let named = read(&cur, "a.txt");
            if let Some(named) = &named {
                assert!(named == "old" || named == "newer", "call {at}: {named}");
            } else {
                assert_eq!(ends, Ends::Lost, "call {at}");
                between += 1;
                let left: Vec<PathBuf> = std::fs::read_dir(&cur)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .collect();
                assert_eq!(left.len(), 1, "call {at}");
                assert_eq!(std::fs::read_to_string(&left[0]).unwrap(), "newer");
                // The next run, cut before it sends anything.
                let mut looks = 0;
                let end = sync(
                    &folder(&root),
                    None,
                    &Limiter::default(),
                    &src,
                    &Filter::default(),
                    "site/job/box",
                    "2030-01-04/030405",
                    50,
                    &mut Sent::default(),
                    &mut |_| {
                        looks += 1;
                        looks == 2
                    },
                );
                assert!(matches!(end, Err(End::Cut)), "{end:?}");
                assert_eq!(read(&cur, "a.txt").as_deref(), Some("newer"));
            }
            // The next run leaves the new one and nothing beside it.
            let next = "2030-01-05/030405";
            run(&folder(&root), &src, &[], next, &mut Sent::default());
            assert_eq!(read(&cur, "a.txt").as_deref(), Some("newer"));
            assert_eq!(std::fs::read_dir(&cur).unwrap().count(), 1);
            if !reached {
                break;
            }
        }
    }
    assert!(between > 0, "no run ended between the two moves");
}

/// Files sent and files moved away, the run ended at every call to rclone in turn: every
/// file that was copied before and is still here is in the copy after each.
#[test]
fn a_run_ended_anywhere_misses_no_file_that_is_still_here() {
    let d = idn_common::testing::TempDir::new("idn-own-removal-steps");
    let src = d.join("src");
    for ends in [Ends::Stop, Ends::Lost] {
        for at in 0.. {
            assert!(at < 500, "the copy never ends");
            let root = d.join(format!("{ends:?}-{at}/dest"));
            std::fs::create_dir_all(&root).unwrap();
            for name in ["kept/1", "gone/1", "gone/2"] {
                write(&src, name, name, 1_000);
            }
            let first = "2030-01-02/030405";
            run(&folder(&root), &src, &[], first, &mut Sent::default());
            std::fs::remove_dir_all(src.join("gone")).unwrap();
            write(&src, "new", "new", 1_000);
            let reached = through_rclone(&src, &root, "2030-01-03/030405", ends, at);
            let base = root.join("site/job/box");
            let cur = base.join("current");
            let kept = read(&cur, "kept/1");
            assert_eq!(kept.as_deref(), Some("kept/1"), "call {at}");
            // What was deleted here is in one place or the other, and goes only after what
            // is new came.
            for name in ["gone/1", "gone/2"] {
                let old = read(&base.join("removed/2030-01-03/030405"), name);
                assert!(old.is_some() != read(&cur, name).is_some(), "call {at}");
                assert!(old.is_none() || read(&cur, "new").is_some(), "call {at}");
            }
            std::fs::remove_file(src.join("new")).unwrap();
            if !reached {
                assert!(!cur.join("gone").exists());
                break;
            }
        }
    }
}

/// Several files on their way at once: each arrives, and no more than the place takes.
#[test]
fn several_files_go_at_once_where_the_place_takes_them() {
    let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let mut progress = Progress::default();
    let mut ended = Vec::new();
    let cut = at_once(
        3,
        10,
        &mut progress,
        &mut |_| false,
        &|n, _| {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30));
            now.fetch_sub(1, Ordering::SeqCst);
            assert!(n != 4, "one that breaks off");
            Ok(())
        },
        &mut |n, done, _| {
            ended.push((n, done.is_ok()));
            true
        },
    );
    ended.sort_unstable();
    let want: Vec<(usize, bool)> = (0..10).map(|n| (n, n != 4)).collect();
    assert_eq!((cut, ended), (false, want));
    let most = most.into_inner();
    assert!((2..=3).contains(&most), "{most}");
}

/// A name changed only in its letters' case, on a place that takes both for one file: the
/// copy is given the new name, not sent again nor moved away; a file changed too is replaced
/// under it. A folder there gets its new name too, file by file as this share moves none.
#[test]
fn a_name_in_other_letters_is_the_same_file_where_the_place_says_so() {
    let d = idn_common::testing::TempDir::new("idn-own-case");
    let (src, root) = (d.join("src"), d.join("dest"));
    std::fs::create_dir_all(&root).unwrap();
    write(&src, "Song.txt", "one", 1_000);
    write(&src, "Sunday/a.txt", "two", 1_000);
    write(&src, "Sunday/B.txt", "three", 1_000);
    let r = Stand {
        info: a_share(),
        ..Default::default()
    };
    let stop = AtomicBool::new(false);
    let remote = folder(&root).remote().clone();
    let p = RclonePlace::new(&r, &remote, &d.join("tmp"), &stop);
    let mut sent = Sent::default();
    run(&p, &src, &[], "2030-01-02/030405", &mut sent);
    std::fs::rename(src.join("Song.txt"), src.join("song.txt")).unwrap();
    std::fs::rename(src.join("Sunday"), src.join("sunday")).unwrap();
    std::fs::rename(src.join("sunday/B.txt"), src.join("sunday/b.txt")).unwrap();
    let done = run(&p, &src, &[], "2030-01-03/030405", &mut sent);
    assert_eq!(done.files, 0);
    let base = root.join("site/job/box");
    let there = || {
        let mut all = Vec::new();
        p.files("site/job/box/current", &mut |e| {
            all.push(e.path);
            Ok(())
        })
        .unwrap();
        all.sort();
        all
    };
    assert_eq!(there(), ["song.txt", "sunday/a.txt", "sunday/b.txt"]);
    assert!(done.old_folders.is_empty());
    assert_eq!(
        read(&base.join("current"), "song.txt").as_deref(),
        Some("one")
    );
    assert!(!base.join("removed").exists());
    // Named as they are to be: nothing more is moved.
    let moves = || {
        let calls = r.methods();
        calls.iter().filter(|m| *m == "operations/movefile").count()
    };
    let before = moves();
    run(&p, &src, &[], "2030-01-04/030405", &mut sent);
    assert_eq!(moves(), before);
    // Renamed and changed.
    std::fs::remove_file(src.join("song.txt")).unwrap();
    write(&src, "SONG.txt", "newer", 5_000);
    let done = run(&p, &src, &[], "2030-01-05/030405", &mut sent);
    assert_eq!(done.files, 1);
    assert_eq!(there(), ["SONG.txt", "sunday/a.txt", "sunday/b.txt"]);
    assert_eq!(
        read(&base.join("current"), "SONG.txt").as_deref(),
        Some("newer")
    );
    let kept = base.join("removed/2030-01-05/030405");
    assert_eq!(read(&kept, "SONG.txt").as_deref(), Some("one"));
}

/// The new name given ended at every call to rclone in turn: the file is whole there after
/// each, under one name, and the next run gives it the new one.
#[test]
fn a_name_in_other_letters_given_anywhere_ended_loses_no_file() {
    let d = idn_common::testing::TempDir::new("idn-own-case-steps");
    let src = d.join("src");
    let mut between = 0;
    for ends in [Ends::Stop, Ends::Lost] {
        for at in 0.. {
            assert!(at < 500, "the copy never ends");
            let root = d.join(format!("{ends:?}-{at}/dest"));
            std::fs::create_dir_all(&root).unwrap();
            let _ = std::fs::remove_dir_all(&src);
            write(&src, "Solo.bin", "one", 1_000);
            let first = "2030-01-02/030405";
            run(&folder(&root), &src, &[], first, &mut Sent::default());
            std::fs::rename(src.join("Solo.bin"), src.join("sOLO.bin")).unwrap();
            let reached = through_rclone(&src, &root, "2030-01-03/030405", ends, at);
            let base = root.join("site/job/box");
            let cur = base.join("current");
            let named = || {
                let all = std::fs::read_dir(&cur).unwrap();
                let all = all.map(|e| e.unwrap().file_name().into_string().unwrap());
                all.collect::<Vec<_>>()
            };
            let now = named();
            assert_eq!(now.len(), 1, "call {at}: {now:?}");
            assert_eq!(read(&cur, &now[0]).as_deref(), Some("one"), "call {at}");
            between += usize::from(now[0].ends_with(".partial"));
            through_rclone(&src, &root, "2030-01-04/030405", ends, usize::MAX);
            assert_eq!(named(), ["sOLO.bin"], "call {at}");
            assert!(!base.join("removed").exists(), "call {at}");
            if !reached {
                break;
            }
        }
    }
    assert!(between > 0, "no run ended between the two moves");
}

/// [`a_share`] that moves a whole folder in one step.
fn a_share_moving_folders() -> Option<Value> {
    let can = json!({"CaseInsensitive": true, "DirMove": true});
    Some(json!({"Precision": 100, "Features": can}))
}

/// Folders whose names changed only in their letters' case, one in the other, get them there
/// each in two steps, whatever is in them; nothing is sent again.
#[test]
fn folders_named_in_other_letters_are_named_anew_whole() {
    let d = idn_common::testing::TempDir::new("idn-own-case-folders");
    let (src, root) = (d.join("src"), d.join("dest"));
    std::fs::create_dir_all(&root).unwrap();
    for name in ["Songs/Live/1", "Songs/Live/2", "Songs/3", "Songs/gone"] {
        write(&src, name, name, 1_000);
    }
    let r = Stand {
        info: a_share_moving_folders(),
        ..Default::default()
    };
    let stop = AtomicBool::new(false);
    let remote = folder(&root).remote().clone();
    let p = RclonePlace::new(&r, &remote, &d.join("tmp"), &stop);
    let mut sent = Sent::default();
    run(&p, &src, &[], "2030-01-02/030405", &mut sent);
    std::fs::rename(src.join("Songs"), src.join("songs")).unwrap();
    std::fs::rename(src.join("songs/Live"), src.join("songs/live")).unwrap();
    std::fs::remove_file(src.join("songs/gone")).unwrap();
    write(&src, "songs/live/new", "new", 2_000);
    let done = run(&p, &src, &[], "2030-01-03/030405", &mut sent);
    assert_eq!((done.files, done.old_folders.len()), (1, 0));
    let folder_moves = || {
        let calls = r.methods();
        calls.iter().filter(|m| *m == "sync/move").count()
    };
    assert_eq!(folder_moves(), 4);
    let base = root.join("site/job/box");
    let cur = base.join("current");
    assert_eq!(std::fs::read_dir(&cur).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(cur.join("songs")).unwrap().count(), 2);
    assert_eq!(
        read(&cur, "songs/live/1").as_deref(),
        Some("Songs/Live/1"),
        "whole"
    );
    assert_eq!(read(&cur, "songs/live/new").as_deref(), Some("new"));
    assert!(base.join("removed/2030-01-03/030405/Songs/gone").exists());
    // Named as they are to be: nothing more is moved or sent.
    let done = run(&p, &src, &[], "2030-01-04/030405", &mut sent);
    assert_eq!((done.files, folder_moves()), (0, 4));
}

/// The new name of a folder given ended at every call to rclone in turn: its files are all
/// there after each, and the next run leaves the folder under its new name.
#[test]
fn a_folder_named_anew_through_rclone_ended_anywhere_loses_no_file() {
    let d = idn_common::testing::TempDir::new("idn-own-case-folder-steps");
    let mut between = 0;
    for ends in [Ends::Stop, Ends::Lost] {
        for at in 0.. {
            assert!(at < 500, "the copy never ends");
            let dir = d.join(format!("{ends:?}-{at}"));
            let (src, root) = (dir.join("src"), dir.join("dest"));
            std::fs::create_dir_all(&root).unwrap();
            write(&src, "Songs/1", "one", 1_000);
            write(&src, "Songs/2", "two", 1_000);
            let first = "2030-01-02/030405";
            run(&folder(&root), &src, &[], first, &mut Sent::default());
            std::fs::rename(src.join("Songs"), src.join("songs")).unwrap();
            let copy = |stamp, at| {
                through_rclone_as(a_share_moving_folders(), &src, &root, stamp, ends, at)
            };
            let reached = copy("2030-01-03/030405", at);
            let cur = root.join("site/job/box/current");
            let named = || {
                let all = std::fs::read_dir(&cur).unwrap();
                let all = all.map(|e| e.unwrap().file_name().into_string().unwrap());
                all.collect::<Vec<_>>()
            };
            let now = named();
            assert_eq!(now.len(), 1, "call {at}: {now:?}");
            for (file, body) in [("1", "one"), ("2", "two")] {
                let there = read(&cur, &format!("{}/{file}", now[0]));
                assert_eq!(there.as_deref(), Some(body), "call {at}");
            }
            between += usize::from(now[0].ends_with(".partial"));
            copy("2030-01-04/030405", usize::MAX);
            assert_eq!(named(), ["songs"], "call {at}");
            assert!(!root.join("site/job/box/removed").exists(), "call {at}");
            if !reached {
                break;
            }
        }
    }
    assert!(between > 0, "no run ended between the two moves");
}

/// How a [`Share`]'s call that is to go wrong does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Wrong {
    /// It fails, and the next ones work.
    Once,
    /// No call is answered from it on.
    Lost,
    /// It is made, its answer lost, and no call is answered after it.
    Unanswered,
    /// The copy is cut there: calls still work.
    Cut,
}

/// A share in memory that takes names in another case for one, as a real one does: a file put
/// where one is keeps that one's name, one put into a folder lies in it however it is named
/// there, and a move between two such names does nothing. Its call number `at` goes wrong.
struct Share {
    files: Mutex<BTreeMap<String, (String, u64)>>,
    /// It moves whole folders in one step; else file by file.
    folders: bool,
    /// It gives folders other names at all.
    renames: bool,
    calls: AtomicUsize,
    at: usize,
    wrong: Wrong,
}

impl Share {
    fn new(folders: bool) -> Share {
        Share {
            files: Mutex::default(),
            folders,
            renames: true,
            calls: AtomicUsize::new(0),
            at: usize::MAX,
            wrong: Wrong::Once,
        }
    }

    /// It with its calls counted anew, and the one numbered `at` going wrong.
    fn going_wrong(mut self, wrong: Wrong, at: usize) -> Share {
        (self.wrong, self.at, self.calls) = (wrong, at, AtomicUsize::new(0));
        self
    }

    /// Whether a copy to it is cut now.
    fn cut(&self) -> bool {
        self.wrong == Wrong::Cut && self.calls.load(Ordering::SeqCst) > self.at
    }

    /// `make` made on its files, unless the call goes wrong.
    fn call<T>(
        &self,
        make: impl FnOnce(&mut BTreeMap<String, (String, u64)>) -> io::Result<T>,
    ) -> io::Result<T> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let lost = || io::Error::new(io::ErrorKind::ConnectionReset, "connection reset");
        match self.wrong {
            Wrong::Once if n == self.at => return Err(lost()),
            Wrong::Lost if n >= self.at => return Err(lost()),
            Wrong::Unanswered if n > self.at => return Err(lost()),
            _ => {}
        }
        let made = make(&mut self.files.lock().unwrap());
        if self.wrong == Wrong::Unanswered && n == self.at {
            return Err(lost());
        }
        made
    }

    /// The name of the file there that is `path` to it, if one is.
    fn named(files: &BTreeMap<String, (String, u64)>, path: &str) -> Option<String> {
        let lower = path.to_lowercase();
        files.keys().find(|p| p.to_lowercase() == lower).cloned()
    }

    /// The file `body` put at `path`.
    fn lay(files: &mut BTreeMap<String, (String, u64)>, path: &str, body: (String, u64)) {
        let at = Share::named(files, path)
            .unwrap_or_else(|| case::Folders::of(files.keys()).placed(path));
        files.insert(at, body);
    }

    /// Every file there, by its path from the copy's `current`, with what is in it.
    fn current(&self) -> Vec<(String, String)> {
        let files = self.files.lock().unwrap();
        let each = files.iter().filter_map(|(p, (body, _))| {
            let path = p.strip_prefix("site/job/box/current/")?;
            Some((path.to_owned(), body.clone()))
        });
        each.collect()
    }
}

impl Place for Share {
    fn reach(&self, _: &str) -> io::Result<()> {
        self.call(|_| Ok(()))
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let under = format!("{dir}/").to_lowercase();
        let all = self.call(|files| {
            let all = files
                .iter()
                .filter(|(p, _)| p.to_lowercase().starts_with(&under));
            let all = all.map(|(p, (body, modified))| Entry {
                path: p[under.len()..].to_owned(),
                size: body.len() as u64,
                modified: *modified,
            });
            Ok(all.collect::<Vec<_>>())
        })?;
        all.into_iter().try_for_each(each)
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let under = format!("{dir}/");
        self.call(|files| {
            let all = files.keys().filter_map(|p| p.strip_prefix(&under));
            let all = all.filter_map(|p| Some(p.split_once('/')?.0.to_owned()));
            Ok(all.collect::<BTreeSet<_>>().into_iter().collect())
        })
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.call(|files| {
            let named = Share::named(files, path);
            Ok(named.map(|p| files[&p].0.len() as u64))
        })
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let body = std::fs::read_to_string(from)?;
        moved(body.len() as u64, body.len() as u64);
        self.call(|files| {
            Share::lay(files, path, (body, with.modified.unwrap_or(0)));
            Ok(())
        })
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.call(|files| {
            let named = Share::named(files, from);
            let named = named.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            if from.to_lowercase() != to.to_lowercase() {
                let body = files.remove(&named).unwrap();
                Share::lay(files, to, body);
            }
            Ok(())
        })
    }

    fn rename_folder(
        &self,
        from: &str,
        to: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        let within = |p: &str, dir: &str| is_in(&p.to_lowercase(), &dir.to_lowercase());
        let taken = self.files.lock().unwrap().keys().any(|p| within(p, to));
        if !self.folders || taken {
            return idn_rclone::place::folder_by_files(self, from, to, stop);
        }
        self.call(|files| {
            let all = std::mem::take(files).into_iter();
            files.extend(all.map(|(p, body)| {
                if within(&p, from) {
                    (format!("{to}{}", &p[from.len()..]), body)
                } else {
                    (p, body)
                }
            }));
            Ok(())
        })
    }

    fn renames_folders(&self) -> bool {
        self.renames
    }

    fn ignores_case(&self) -> bool {
        true
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.call(|files| {
            if let Some(p) = Share::named(files, path) {
                files.remove(&p);
            }
            Ok(())
        })
    }

    fn remove_all(&self, _: &str) -> io::Result<()> {
        panic!("a copy removes no folder with files")
    }

    fn read(&self, _: &str, _: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<Option<u64>> {
        panic!("a copy reads nothing back")
    }

    fn keeps_times(&self) -> bool {
        true
    }
}

/// On a share that takes both names for one, a folder's new name given in one step or file by
/// file, each call in turn going wrong in each way: every file is there after it exactly once,
/// and the next run leaves all under their new names, nothing sent again or moved away.
#[test]
fn a_folder_named_anew_going_wrong_anywhere_loses_no_file() {
    let d = idn_common::testing::TempDir::new("idn-own-case-share");
    let (old, new) = (d.join("old"), d.join("new"));
    for name in ["Songs/Live/1", "Songs/Live/2", "Songs/3", "4"] {
        write(&old, name, name, 1_000);
        // (`songs/live/1`: with what it had in it before.)
        write(&new, &name.to_lowercase(), name, 1_000);
    }
    let want: Vec<String> = ["4", "songs/3", "songs/live/1", "songs/live/2"]
        .map(str::to_owned)
        .into();
    let bodies = |all: &[(String, String)]| {
        let mut all: Vec<String> = all.iter().map(|(_, body)| body.clone()).collect();
        all.sort();
        all
    };
    let mut between = 0;
    for folders in [true, false] {
        for wrong in [Wrong::Once, Wrong::Lost, Wrong::Unanswered, Wrong::Cut] {
            for at in 0.. {
                assert!(at < 500, "the copy never ends");
                let share = Share::new(folders);
                let first = "2030-01-02/030405";
                run(&share, &old, &[], first, &mut Sent::default());
                let before = bodies(&share.current());
                let share = share.going_wrong(wrong, at);
                let done = sync(
                    &share,
                    None,
                    &Limiter::default(),
                    &new,
                    &Filter::default(),
                    "site/job/box",
                    "2030-01-03/030405",
                    50,
                    &mut Sent::default(),
                    &mut |_| share.cut(),
                );
                let about = format!("folders {folders}, {wrong:?} at {at}: {done:?}");
                let reached = share.calls.load(Ordering::SeqCst) > at;
                assert!(reached || done.is_ok(), "{about}");
                let now = share.current();
                assert_eq!(bodies(&now), before, "{about}");
                between += usize::from(now.iter().any(|(p, _)| p.contains(".partial/")));
                let share = share.going_wrong(Wrong::Once, usize::MAX);
                let done = run(&share, &new, &[], "2030-01-04/030405", &mut Sent::default());
                assert_eq!((done.files, done.old_folders.len()), (0, 0), "{about}");
                let now = share.current();
                let names: Vec<String> = now.iter().map(|(p, _)| p.clone()).collect();
                assert_eq!((names, bodies(&now)), (want.clone(), before), "{about}");
                assert_eq!(share.files.lock().unwrap().len(), 4, "{about}");
                if !reached {
                    break;
                }
            }
        }
    }
    assert!(between > 0, "no run ended between the two names");
}

/// A share that can't give a folder another name keeps the old one, and the run says so; a
/// new file goes into the folder as it is named there.
#[test]
fn a_folder_that_cant_be_named_anew_keeps_its_name_and_is_told() {
    let d = idn_common::testing::TempDir::new("idn-own-case-kept");
    let src = d.join("src");
    write(&src, "Songs/1", "one", 1_000);
    let mut share = Share::new(false);
    share.renames = false;
    let mut sent = Sent::default();
    run(&share, &src, &[], "2030-01-02/030405", &mut sent);
    std::fs::rename(src.join("Songs"), src.join("songs")).unwrap();
    write(&src, "songs/2", "two", 1_000);
    for (stamp, files) in [("2030-01-03/030405", 1), ("2030-01-04/030405", 0)] {
        let done = run(&share, &src, &[], stamp, &mut sent);
        assert_eq!(done.files, files);
        assert_eq!(done.old_folders, ["Songs/"]);
    }
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(
        share.current(),
        [pair("Songs/1", "one"), pair("Songs/2", "two")]
    );
}

/// What a run cut short left of a folder between two names: it gets its name, and a file
/// that one has already goes to `removed`. A folder here named so is one like any other.
#[test]
fn a_folder_left_between_two_names_gets_its_name() {
    let d = idn_common::testing::TempDir::new("idn-own-between-folder");
    let (src, dest) = (d.join("src"), d.join("dest"));
    for name in ["songs/1", "songs/2", "own.0123abcd.new.partial/3"] {
        write(&src, name, name, 1_000);
    }
    let base = dest.join("site/job/box");
    let cur = base.join("current");
    write(&cur, "songs/1", "songs/1", 1_000);
    write(&cur, "songs.0123abcd.new.partial/1", "other", 1_000);
    write(&cur, "songs.0123abcd.new.partial/2", "songs/2", 1_000);
    let place = folder(&dest);
    let done = run(&place, &src, &[], "2030-01-02/030405", &mut Sent::default());
    assert_eq!(done.files, 1, "its own alone");
    assert_eq!(std::fs::read_dir(&cur).unwrap().count(), 2);
    assert_eq!(read(&cur, "songs/1").as_deref(), Some("songs/1"));
    assert_eq!(read(&cur, "songs/2").as_deref(), Some("songs/2"));
    let kept = base.join("removed/2030-01-02/030405");
    assert_eq!(read(&kept, "songs/1").as_deref(), Some("other"));
    let done = run(&place, &src, &[], "2030-01-03/030405", &mut Sent::default());
    assert_eq!(done.files, 0);
}

/// Two names here that differ only in their letters' case, on a share that takes them for
/// one: the first is copied, the other named, and nothing is sent again.
#[cfg(target_os = "linux")]
#[test]
fn of_two_names_that_differ_in_case_one_is_copied_and_the_other_told() {
    let d = idn_common::testing::TempDir::new("idn-own-case-clash");
    let src = d.join("src");
    for name in ["A.txt", "a.txt", "Songs/x", "songs/y", "songs/z"] {
        write(&src, name, name, 1_000);
    }
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    let share = Share::new(true);
    let mut sent = Sent::default();
    for (stamp, files) in [("2030-01-02/030405", 2), ("2030-01-03/030405", 0)] {
        let done = run(&share, &src, &[], stamp, &mut sent);
        assert_eq!(done.files, files);
        assert_eq!(
            done.clashes,
            [pair("a.txt", "A.txt"), pair("songs/", "Songs/")]
        );
        assert!(done.old_folders.is_empty());
        assert_eq!(
            share.current(),
            [pair("A.txt", "A.txt"), pair("Songs/x", "Songs/x")]
        );
    }
    // The first gone: the other takes its place, under its own name.
    std::fs::remove_file(src.join("A.txt")).unwrap();
    write(&src, "a.txt", "newer", 5_000);
    let done = run(&share, &src, &[], "2030-01-04/030405", &mut sent);
    assert_eq!((done.files, done.clashes.len()), (1, 1));
    assert!(share.current().contains(&pair("a.txt", "newer")));
    // Where both can be, both are copied.
    let dest = d.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    write(&src, "A.txt", "again", 6_000);
    let done = run(&folder(&dest), &src, &[], "2030-01-05/030405", &mut sent);
    assert_eq!((done.files, done.clashes.len()), (5, 0));
}

/// Old `removed` days are tidied away through rclone as in a folder.
#[test]
fn old_removed_days_are_deleted_through_rclone_too() {
    let d = idn_common::testing::TempDir::new("idn-own-prune-rclone");
    let root = d.join("remote");
    let base = "IDN/media/box";
    for day in ["2001-02-03", "2999-01-01", "not-a-day"] {
        write(
            &root,
            &format!("{base}/removed/{day}/010203/a.txt"),
            "a",
            1_000,
        );
    }
    let r = Stand::default();
    let stop = AtomicBool::new(false);
    let remote = folder(&root).remote().clone();
    let p = RclonePlace::new(&r, &remote, &d.join("tmp"), &stop);
    let mut ages = Ages::of(&["2001-02-03", "not-a-day"], 30);
    prune(&p, base, &mut ages, 30, &|| false);
    let left = p.folders(&format!("{base}/removed")).unwrap();
    assert_eq!(left, ["2999-01-01", "not-a-day"]);
    // One with none: looked for, not listed.
    let before = r.methods().len();
    prune(&p, "IDN/media/other", &mut ages, 30, &|| false);
    let lists = |m: &&String| *m == "operations/list";
    assert_eq!(r.methods()[before..].iter().filter(lists).count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn a_file_whose_name_a_copy_cant_keep_is_passed_over_and_named() {
    use std::os::unix::ffi::OsStrExt as _;
    let d = idn_common::testing::TempDir::new("idn-own-names");
    let (src, dest) = (d.join("src"), d.join("dest"));
    std::fs::create_dir_all(&dest).unwrap();
    write(&src, "a.txt", "one", 1_000);
    write(&src, "songs/b.txt", "two", 1_000);
    write(&src, "songs/gone.txt", "gone", 1_000);
    let place = folder(&dest);
    let mut sent = Sent::default();
    let p = run(&place, &src, &[], "2030-01-02/030405", &mut sent);
    assert!(p.skipped.is_empty());
    // (Names written by a system with another encoding; a folder of such a name whole.)
    let odd = |b: &[u8]| std::ffi::OsStr::from_bytes(b).to_owned();
    std::fs::write(src.join("songs").join(odd(b"caf\xe9.wav")), "x").unwrap();
    std::fs::write(src.join(odd(b"left out \xe9.part")), "x").unwrap();
    std::fs::write(src.join("a\\b.txt"), "x").unwrap();
    std::fs::create_dir_all(src.join(odd(b"\xff"))).unwrap();
    std::fs::write(src.join(odd(b"\xff")).join("in.txt"), "x").unwrap();
    write(&src, "songs/z.txt", "last", 2_000);
    std::fs::remove_file(src.join("songs/gone.txt")).unwrap();
    let p = run(&place, &src, &["*.part"], "2030-01-03/030405", &mut sent);
    assert_eq!(
        p.skipped,
        ["a\\b.txt", "songs/caf\u{fffd}.wav", "\u{fffd}/"]
    );
    // The others went, and what is gone was tidied away.
    assert_eq!(p.files, 1);
    let base = dest.join("site/job/box");
    assert_eq!(
        read(&base.join("current"), "songs/z.txt").as_deref(),
        Some("last")
    );
    assert!(
        base.join("removed/2030-01-03/030405/songs/gone.txt")
            .exists()
    );
}

/// A file that is here and can't be looked at isn't deleted: the copy keeps it, the others are
/// sent, and the run fails naming it.
#[cfg(target_os = "linux")]
#[test]
fn a_file_that_cant_be_looked_at_stays_in_the_copy() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = idn_common::testing::TempDir::new("idn-own-unread");
    let (src, dest) = (d.join("src"), d.join("dest"));
    std::fs::create_dir_all(&dest).unwrap();
    write(&src, "a.txt", "one", 1_000);
    write(&src, "shut/b.txt", "two", 1_000);
    write(&src, "gone.txt", "three", 1_000);
    let (place, mut sent) = (folder(&dest), Sent::default());
    run(&place, &src, &[], "2030-01-02/030405", &mut sent);
    write(&src, "new.txt", "four", 2_000);
    std::fs::remove_file(src.join("gone.txt")).unwrap();
    let mode = |m: u32| {
        std::fs::set_permissions(src.join("shut"), std::fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o400);
    if std::fs::metadata(src.join("shut/b.txt")).is_ok() {
        mode(0o700);
        return idn_common::testing::skip("host", "this user may read everything");
    }
    let why = refused(&place, &src, &[], 50, &mut sent);
    mode(0o700);
    let why = why.expect("said");
    assert!(why.contains("shut/b.txt: can't be read"), "{why}");
    let cur = dest.join("site/job/box/current");
    assert_eq!(read(&cur, "shut/b.txt").as_deref(), Some("two"));
    assert_eq!(read(&cur, "new.txt").as_deref(), Some("four"));
    // (Nothing is moved away in such a run.)
    assert!(cur.join("gone.txt").exists());
    run(&place, &src, &[], "2030-01-04/030405", &mut sent);
    assert!(cur.join("shut/b.txt").exists() && !cur.join("gone.txt").exists());
}

/// The folder gone after it was listed: its files weren't deleted, the run fails.
#[test]
fn a_folder_that_goes_away_during_its_copy_fails_it() {
    let d = idn_common::testing::TempDir::new("idn-own-gone");
    let (src, dest) = (d.join("src"), d.join("dest"));
    std::fs::create_dir_all(&dest).unwrap();
    write(&src, "a.txt", "one", 1_000);
    write(&src, "b.txt", "two", 1_000);
    let mut looks = 0;
    let end = sync(
        &folder(&dest),
        None,
        &Limiter::new(""),
        &src,
        &Filter::new::<&str>(&[]),
        "site/job/box",
        "2030-01-02/030405",
        50,
        &mut Sent::default(),
        &mut |_| {
            looks += 1;
            // (The first look comes before the folder is listed.)
            if looks == 2 {
                std::fs::rename(&src, d.join("away")).unwrap();
            }
            false
        },
    );
    match end {
        Err(End::Failed(e)) => assert!(e.to_string().contains("went away"), "{e}"),
        other => panic!("{other:?}"),
    }
}
