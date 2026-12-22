use super::*;
use crate::Remote;
use crate::own::folder::FolderPlace;

fn put(dir: &Path, rel: &str, body: &str, modified: u64) {
    let p = local_path(dir, rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, body).unwrap();
    let f = std::fs::File::options().write(true).open(&p).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(modified))
        .unwrap();
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(local_path(dir, rel)).ok()
}

fn place(dest: &Path) -> FolderPlace {
    FolderPlace::new(Remote::Folder {
        path: dest.to_string_lossy().into_owned(),
        mount: None,
        create: false,
    })
}

fn entry(path: &str, size: u64, modified: u64) -> Entry {
    Entry {
        path: path.into(),
        size,
        modified,
    }
}

/// 2030-01-02 00:00:00, in seconds.
const JAN2: u64 = 21_916 * 86_400;

#[test]
fn the_copy_as_it_is_now_and_as_it_was_at_the_end_of_a_day() {
    let current = || {
        vec![
            entry("a.txt", 3, JAN2 - 10),
            // Changed on the 4th: the one before is in that run's `removed`.
            entry("b.txt", 5, JAN2 + 2 * 86_400 + 60),
            // Came on the 5th.
            entry("new.txt", 1, JAN2 + 3 * 86_400 + 60),
        ]
    };
    let removed = || {
        vec![
            // Moved away on the 1st: before the day asked for.
            entry("2030-01-01/101010/old.txt", 9, JAN2 - 90_000),
            // b.txt replaced on the 4th, then again on the 6th: the first is the 2nd's.
            entry("2030-01-04/030405/b.txt", 2, JAN2 - 20),
            entry("2030-01-06/030405/b.txt", 4, JAN2 + 2 * 86_400),
            // Deleted on the 5th.
            entry("2030-01-05/030405/songs/c.txt", 7, JAN2 - 30),
            // Made on the 3rd, deleted on the 5th: no file of the 2nd.
            entry("2030-01-05/030405/late.txt", 1, JAN2 + 86_400 + 60),
            entry("not-a-day/x/y.txt", 1, 0),
        ]
    };
    let now = state_at(current(), removed(), None, true, 0);
    assert_eq!(
        now.keys().collect::<Vec<_>>(),
        ["a.txt", "b.txt", "new.txt"]
    );
    assert_eq!(now["b.txt"].at, "current/b.txt");
    let then = state_at(current(), removed(), Some("2030-01-02"), true, 0);
    assert_eq!(
        then.keys().collect::<Vec<_>>(),
        ["a.txt", "b.txt", "songs/c.txt"]
    );
    assert_eq!(then["a.txt"].at, "current/a.txt");
    assert_eq!(then["b.txt"].at, "removed/2030-01-04/030405/b.txt");
    assert_eq!(then["b.txt"].size, 2);
    assert_eq!(
        then["songs/c.txt"].at,
        "removed/2030-01-05/030405/songs/c.txt"
    );
    assert!(!then.contains_key("late.txt"));
    // (A store that keeps no file's own time can't tell: it is brought back.)
    let then = state_at(current(), removed(), Some("2030-01-02"), false, 0);
    assert!(then.contains_key("late.txt"));
    let then = state_at(current(), removed(), Some("2030-01-03"), true, 0);
    assert_eq!(then["late.txt"].at, "removed/2030-01-05/030405/late.txt");
    // The end of the 4th: b.txt as the 6th's run found it, c.txt still there.
    let then = state_at(current(), removed(), Some("2030-01-04"), true, 0);
    assert_eq!(then["b.txt"].at, "removed/2030-01-06/030405/b.txt");
    assert!(then.contains_key("songs/c.txt") && !then.contains_key("new.txt"));
    assert!(then.contains_key("late.txt"));
    // The day ends by the machine's clock: five hours behind the world's, a file made
    // at 02:00 world time on the 3rd was made on the evening of the 2nd.
    let evening = vec![entry("2030-01-05/030405/eve.txt", 1, JAN2 + 86_400 + 7200)];
    let then = state_at(Vec::new(), evening.clone(), Some("2030-01-02"), true, 0);
    assert!(!then.contains_key("eve.txt"));
    let then = state_at(Vec::new(), evening, Some("2030-01-02"), true, -5 * 3600);
    assert!(then.contains_key("eve.txt"));
    // The library's index is written again before each run: its time is no reason to
    // leave it out.
    let index = vec![entry(
        &format!("2030-01-03/010203/{READABLE_INDEX}"),
        9,
        JAN2 + 86_400 + 60,
    )];
    let then = state_at(Vec::new(), index, Some("2030-01-02"), true, 0);
    assert!(then.contains_key(READABLE_INDEX));
    // The end of the 6th: as now.
    let then = state_at(current(), removed(), Some("2030-01-06"), true, 0);
    assert_eq!(
        then.keys().collect::<Vec<_>>(),
        ["a.txt", "b.txt", "new.txt"]
    );
}

/// A copy with `a.txt`, `songs/b.txt` and `.library/trash/x` in `current`, and an older
/// `songs/b.txt` in a `removed` run of 2030-01-04.
fn a_copy(d: &Path) -> PathBuf {
    let dest = d.join("dest");
    let base = dest.join("IDN/media/box");
    put(&base, "current/a.txt", "one", JAN2 - 10);
    put(&base, "current/songs/b.txt", "two!!", JAN2 + 2 * 86_400);
    put(&base, "current/.library/trash/x", "t", 5);
    put(
        &base,
        "removed/2030-01-04/030405/songs/b.txt",
        "2",
        JAN2 - 20,
    );
    dest
}

/// A host that puts aside into `.library/trash/`, as a library would, and says what.
struct Trash<'a> {
    target: &'a Path,
    aside: std::sync::Mutex<Vec<String>>,
}

impl Host for Trash<'_> {
    fn aside(&self, p: &str, _coming: bool) -> io::Result<()> {
        self.aside.lock().unwrap().push(p.to_owned());
        let to = local_path(&self.target.join(".library/trash"), p);
        std::fs::create_dir_all(to.parent().unwrap())?;
        std::fs::rename(local_path(self.target, p), to)
    }

    fn free(&self, p: &str) -> String {
        beside(self.target, p)
    }
}

fn go(dest: &Path, target: &Path, mode: Mode, as_of: Option<&str>) -> (Done, Vec<String>) {
    let host = Trash {
        target,
        aside: Default::default(),
    };
    let done = restore(
        &place(dest),
        "IDN/media/box",
        target,
        &Filter::new(&["/.library/trash/**"]),
        mode,
        as_of,
        &host,
        &mut |_, _| Ok(()),
        &|| false,
        None,
    )
    .unwrap();
    (done, host.aside.into_inner().unwrap())
}

#[test]
fn a_merge_fetches_what_is_missing_and_keeps_both_of_what_differs() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-merge");
    let dest = a_copy(&d);
    let target = d.join("media");
    put(&target, "songs/b.txt", "mine!", JAN2 + 9 * 86_400);
    put(&target, "songs/b (2).txt", "taken", 1);
    put(&target, "only-here.txt", "x", 1);
    let filter = Filter::new(&["/.library/trash/**"]);
    let p = look_through(
        &place(&dest),
        "IDN/media/box",
        &target,
        &filter,
        None,
        &|| false,
    )
    .unwrap();
    assert_eq!(
        (
            p.copy_files,
            p.here_files,
            p.same,
            p.missing,
            p.differing,
            p.only_here
        ),
        (2, 3, 0, 1, 1, 2)
    );
    // (A look changes nothing.)
    assert_eq!(read(&target, "a.txt"), None);
    let (done, aside) = go(&dest, &target, Mode::Merge, None);
    assert!(aside.is_empty() && done.failed.is_empty() && !done.stopped);
    assert_eq!((done.fetched, done.bytes), (2, 8));
    assert_eq!(read(&target, "a.txt").as_deref(), Some("one"));
    assert_eq!(read(&target, "songs/b.txt").as_deref(), Some("mine!"));
    assert_eq!(read(&target, "songs/b (3).txt").as_deref(), Some("two!!"));
    assert_eq!(
        done.beside,
        [("songs/b.txt".to_owned(), "songs/b (3).txt".to_owned())]
    );
    assert_eq!(read(&target, "only-here.txt").as_deref(), Some("x"));
    assert!(!target.join(".library").exists(), "what the job leaves out");
    // Merged again: the copy's file that came in beside is not fetched once more.
    let (again, _) = go(&dest, &target, Mode::Merge, None);
    assert_eq!((again.fetched, again.owed), (0, 0));
    assert!(again.beside.is_empty() && again.failed.is_empty());
    assert_eq!(read(&target, "songs/b (4).txt"), None);
    // Its time kept.
    let m = std::fs::metadata(target.join("a.txt")).unwrap();
    assert_eq!(
        m.modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        JAN2 - 10
    );
}

#[test]
fn a_replace_puts_aside_what_the_copy_has_otherwise_or_not_at_all() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-replace");
    let dest = a_copy(&d);
    let target = d.join("media");
    put(&target, "a.txt", "one", JAN2 - 10);
    put(&target, "songs/b.txt", "mine!", JAN2 + 9 * 86_400);
    put(&target, "only-here.txt", "x", 1);
    put(&target, ".library/trash/kept", "k", 1);
    let (done, mut aside) = go(&dest, &target, Mode::Replace, None);
    aside.sort();
    assert_eq!(aside, ["only-here.txt", "songs/b.txt"]);
    assert_eq!((done.preview.same, done.aside, done.fetched), (1, 2, 1));
    assert!(done.failed.is_empty() && done.beside.is_empty());
    assert_eq!(read(&target, "songs/b.txt").as_deref(), Some("two!!"));
    assert_eq!(read(&target, "only-here.txt"), None);
    assert_eq!(
        read(&target, ".library/trash/songs/b.txt").as_deref(),
        Some("mine!")
    );
    assert_eq!(read(&target, ".library/trash/kept").as_deref(), Some("k"));
    // Again: nothing left to do.
    let (done, aside) = go(&dest, &target, Mode::Replace, None);
    assert!(aside.is_empty());
    assert_eq!((done.preview.same, done.fetched), (2, 0));
    // As of a day the copy holds nothing of: refused, nothing put aside.
    let none = restore(
        &place(&dest),
        "IDN/media/box",
        &target,
        &Filter::new(&["/.library/trash/**"]),
        Mode::Replace,
        Some("2029-12-01"),
        &Plain::new(&target),
        &mut |_, _| Ok(()),
        &|| false,
        None,
    );
    assert_eq!(none.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(read(&target, "songs/b.txt").as_deref(), Some("two!!"));
    // As of the end of the 2nd: the b.txt of then, from `removed`.
    let (done, aside) = go(&dest, &target, Mode::Replace, Some("2030-01-02"));
    assert_eq!(aside, ["songs/b.txt"]);
    assert_eq!(done.fetched, 1);
    assert_eq!(read(&target, "songs/b.txt").as_deref(), Some("2"));
}

#[test]
fn a_restore_says_what_it_cant_do_and_ends_at_a_stop() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-stop");
    let dest = a_copy(&d);
    let target = d.join("media");
    let p = place(&dest);
    let filter = Filter::default();
    // No copy there; a day that isn't one.
    let e = look_through(&p, "IDN/media/other", &target, &filter, None, &|| false).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    let e = look_through(
        &p,
        "IDN/media/box",
        &target,
        &filter,
        Some("last week"),
        &|| false,
    );
    assert!(e.is_err());
    // Stopped mid-file: no half file, nothing counted.
    let done = restore(
        &p,
        "IDN/media/box",
        &target,
        &filter,
        Mode::Merge,
        None,
        &Plain::new(&target),
        &mut |_, _| Err(io::Error::new(io::ErrorKind::Interrupted, "stopped")),
        &|| false,
        Some(&d.join("owed.json")),
    )
    .unwrap();
    assert!(done.stopped);
    assert_eq!(done.fetched, 0);
    assert!(std::fs::read_dir(&target).map_or(true, |mut d| d.all(|e| {
        let e = e.unwrap();
        e.file_type().unwrap().is_dir() || !e.file_name().to_string_lossy().ends_with(FETCHING)
    })));
    assert_eq!(read(&target, "a.txt"), None);
    // What it still owes is kept for the copy to the cloud, which leaves those as they
    // are in the copy: not taken for deleted here before a restore ends whole.
    assert_eq!(done.owed, 3);
    assert_eq!(
        owed_rules(&d.join("owed.json")),
        ["/.library/trash/x", "/a.txt", "/songs/b.txt"]
    );
    assert!(owed_rules(&d.join("none.json")).is_empty());
    // (Many: their top folders instead.)
    let many: Vec<String> = (0..=OWED_EACH)
        .map(|i| format!("songs [a]/{i}.txt"))
        .chain(["top.txt".to_owned()])
        .collect();
    std::fs::write(d.join("many.json"), json!(many).to_string()).unwrap();
    assert_eq!(
        owed_rules(&d.join("many.json")),
        [r"/songs \[a\]/**", "/top.txt"]
    );
    // (Of a library's own folder, the folders in it: never the index with them.)
    let many: Vec<String> = (0..=OWED_EACH)
        .map(|i| format!(".library/thumbs/{i}.jpg"))
        .chain([".library/facts.json".to_owned()])
        .collect();
    std::fs::write(d.join("side.json"), json!(many).to_string()).unwrap();
    assert_eq!(
        owed_rules(&d.join("side.json")),
        ["/.library/facts.json", "/.library/thumbs/**"]
    );
    // The days a copy can be restored as of.
    // (The run of the 4th moved files away: the copy as it was at the end of the 3rd.)
    assert_eq!(days(&p, "IDN/media/box").unwrap(), ["2030-01-03"]);
    assert_eq!(beside(&target, ".notes"), ".notes (2)");
    assert_eq!(beside(&target, "x/a.tar.gz"), "x/a.tar (2).gz");
}

#[test]
fn a_whole_restore_of_a_plain_folder_puts_what_it_replaces_in_its_own_folder() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-run");
    let dest = a_copy(&d);
    let target = d.join("rec");
    put(&target, "songs/b.txt", "mine!", JAN2 + 9 * 86_400);
    let ask = Ask {
        remote: Remote::Folder {
            path: dest.to_string_lossy().into_owned(),
            mount: None,
            create: false,
        },
        base: "IDN/media/box".into(),
        target: target.clone(),
        exclude: vec!["/.library/trash/**".into()],
        mode: Mode::Replace,
        as_of: None,
        limit: String::new(),
        owed: Some(owed_file(&d, "media")),
    };
    // (What an earlier one owed ends with a restore that ends whole.)
    std::fs::write(owed_file(&d, "media"), r#"["a.txt"]"#).unwrap();
    let stop = AtomicBool::new(false);
    let (p, days) = look(&d.join("work"), &ask, &stop).unwrap();
    assert_eq!((p.missing, p.differing, p.only_here), (1, 1, 0));
    assert_eq!(days, ["2030-01-03"]);
    let mut seen = Progress::default();
    let done = super::run(
        &d.join("work"),
        &ask,
        &Plain::new(&target),
        &stop,
        &mut |p: &Progress| {
            seen = p.clone();
        },
    )
    .unwrap();
    assert_eq!((done.fetched, done.aside, done.bytes), (2, 1, 8));
    assert_eq!(done.owed, 0);
    assert!(!owed_file(&d, "media").exists());
    assert_eq!(seen.bytes, 8);
    assert_eq!(read(&target, "songs/b.txt").as_deref(), Some("two!!"));
    // What it replaced: in `.replaced/STAMP/`, which the next look doesn't count.
    let kept = std::fs::read_dir(target.join(REPLACED_DIR))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(read(&kept, "songs/b.txt").as_deref(), Some("mine!"));
    let (p, _) = look(&d.join("work"), &ask, &stop).unwrap();
    assert_eq!((p.same, p.missing, p.differing, p.only_here), (2, 0, 0, 0));
    assert_eq!(done.to_json()["fetched"], 2);
}
