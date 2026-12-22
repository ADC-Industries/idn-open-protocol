use super::folder::FolderPlace;
use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::SystemTime;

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
    let p = source_path(dir, rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, body).unwrap();
    let f = std::fs::File::options().write(true).open(&p).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(modified))
        .unwrap();
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(source_path(dir, rel)).ok()
}

fn folder(dest: &Path) -> FolderPlace {
    FolderPlace::new(Remote::Folder {
        path: dest.to_string_lossy().into_owned(),
        mount: None,
        create: false,
    })
}

/// A copy of `src` into `base` of `place`, never cut: what it sent.
fn run(place: &dyn Place, src: &Path, rules: &[&str], stamp: &str, sent: &mut Sent) -> Progress {
    let mut last = Progress::default();
    sync(
        place,
        &Limiter::new(""),
        src,
        &Filter::new(rules),
        "site/job/box",
        stamp,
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
    let m = std::fs::metadata(source_path(&cur, "songs/b.txt")).unwrap();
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
    let place = folder(&dest);
    let mut sent = Sent::default();
    run(&place, &src, &[], "2030-01-02/030405", &mut sent);
    // One changed (same size, another time), one deleted, one new.
    write(&src, "a.txt", "ONE", 5_000);
    std::fs::remove_file(source_path(&src, "songs/b.txt")).unwrap();
    std::fs::remove_file(source_path(&src, "songs/c.txt")).unwrap();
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
    write(&cur, "b.txt.partial", "ha", 500);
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
    assert_eq!(read(&cur, "b.txt.partial"), None, "the leftover is removed");
    assert!(!dest.join("site/job/box/removed").exists());
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&dest);
}

#[cfg(unix)]
#[test]
fn links_are_not_copied() {
    let (src, dest) = (temp("src4"), temp("dest4"));
    write(&src, "a.txt", "one", 1_000);
    std::os::unix::fs::symlink(source_path(&src, "a.txt"), source_path(&src, "link.txt")).unwrap();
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
        &Limiter::new(""),
        &src,
        &Filter::default(),
        "site/job/box",
        "2030-01-02/030405",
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
    prune(&place, "site/job/box", 30, &|| false);
    assert!(!removed.join("2001-02-03").exists());
    assert!(removed.join("2999-01-01/010203/a.txt").exists());
    assert!(removed.join("not-a-day/a.txt").exists());
    // No `removed` at all: nothing to do, nothing made.
    prune(&place, "site/other/box", 30, &|| false);
    assert!(!dest.join("site/other").exists());
    let _ = std::fs::remove_dir_all(&dest);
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

    fn folders(&self, _dir: &str) -> io::Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        _modified: u64,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let body = std::fs::read(from)?;
        if !moved(body.len() as u64, body.len() as u64) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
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
    assert_eq!(*store.puts.lock().unwrap(), ["site/job/box/current/b.txt"]);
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
        fn put(
            &self,
            path: &str,
            from: &Path,
            modified: u64,
            moved: &mut dyn FnMut(u64, u64) -> bool,
        ) -> io::Result<()> {
            if path.ends_with("bad.txt") {
                return Err(io::Error::other("refused"));
            }
            self.0.put(path, from, modified, moved)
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
    // The store already holds one that is no longer here.
    store
        .0
        .files
        .lock()
        .unwrap()
        .insert("site/job/box/current/gone.txt".into(), (b"x".to_vec(), 1));
    let end = sync(
        &store,
        &Limiter::new(""),
        &src,
        &Filter::default(),
        "site/job/box",
        "2030-01-02/030405",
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
        // 2 KiB a second: 3000 bytes take about a second and a half.
        &Limiter::new("2"),
        &src,
        &Filter::default(),
        "site/job/box",
        "2030-01-02/030405",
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

/// A copy into a real S3 store and back, when `IDN_TEST_S3` names one
/// (`endpoint,region,bucket,access key,secret key`): everything under a folder of its
/// own there, removed at the end.
#[test]
fn a_real_store_takes_a_copy_keeps_what_was_removed_and_reads_back() {
    let Some(v) = idn_common::switches::value("IDN_TEST_S3") else {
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
    };
    let place = place(&remote).unwrap().unwrap();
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
    // One changed, one deleted.
    write(&src, "a.txt", "ONE", 5_000);
    std::fs::remove_file(source_path(&src, "songs/b é+#.txt")).unwrap();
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
    prune(place.as_ref(), "site/job/box", 30, &|| false);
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
        &Limiter::new(""),
        &empty,
        &Filter::default(),
        "site/job/box",
        "2030-01-03/030405",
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
        &Limiter::new(""),
        &empty,
        &Filter::default(),
        "site/job/box",
        "2030-01-03/030406",
        &mut sent,
        &mut |_| false,
    );
    assert!(matches!(end, Err(End::Failed(_))), "{end:?}");
    assert!(!base.join("removed").exists());
    assert!(!base.join("current/.library").exists());
    std::fs::remove_dir_all(source_path(&empty, ".library")).unwrap();
    // An empty folder whose copy is empty too (or holds only what the job leaves
    // out) is no error.
    let fresh = temp("dest12-fresh");
    run(&folder(&fresh), &empty, &[], "2030-01-03/030405", &mut sent);
    // One file left: the others go as ever.
    std::fs::remove_file(source_path(&src, "songs/b.txt")).unwrap();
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
        FolderPlace::new(Remote::Folder {
            path: path.to_string_lossy().into_owned(),
            mount: mount.map(|m| m.to_string_lossy().into_owned()),
            create,
        })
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
    let from = source_path(&src, "a.txt");
    assert!(plain.put("a.txt", &from, 1_000, &mut |_, _| true).is_err());
    assert!(plain.files("", &mut |_| Ok(())).is_err());
    assert!(!base.join("plain").exists());
    // Its share not mounted (a plain folder named as the mount): never made under it.
    let share = base.join("share");
    std::fs::create_dir_all(&share).unwrap();
    let unmounted = at(&share.join("idn"), Some(share.as_path()), true);
    assert!(unmounted.reach("").is_err());
    assert!(
        unmounted
            .put("a.txt", &from, 1_000, &mut |_, _| true)
            .is_err()
    );
    assert!(!share.join("idn").exists(), "nothing made under the mount");
    for d in [src, base] {
        let _ = std::fs::remove_dir_all(d);
    }
}
