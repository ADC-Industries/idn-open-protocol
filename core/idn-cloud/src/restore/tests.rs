use super::owed::{OWED_EACH, keep_owed, owed_before, owed_file_now};
use super::plan::{Alike, Here, Version, plan, several, sha256_here, state_at, todo};
use super::work::{Disk, Miss, OUTAGE, Patience, fetch_patiently, free_among, restore_with};
use super::*;
use crate::Remote;
use crate::backup::READABLE_INDEX;
use crate::sources::unlisted;
use idn_rclone::FolderPlace;
use idn_rclone::place::Entry;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant, UNIX_EPOCH};

fn put(dir: &Path, rel: &str, body: &str, modified: u64) {
    idn_common::testing::put_file(dir, rel, body, Some(modified));
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(under(dir, rel)).ok()
}

fn place(dest: &Path) -> FolderPlace {
    FolderPlace::new(&Remote::Folder {
        path: dest.to_string_lossy().into_owned(),
        mount: None,
        create: false,
    })
    .unwrap()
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

/// A copy in a store, made on the 3rd at 10:00 and changed by a run at 15:00 the same day.
/// As of the 2nd (the day offered for that run) it is the copy as the first run made it,
/// not only the files the second moved away.
#[test]
fn a_stores_copy_made_and_changed_within_a_day_is_whole_as_of_the_day_before() {
    let (ten, three) = (JAN2 + 86_400 + 10 * 3600, JAN2 + 86_400 + 15 * 3600);
    let current = vec![
        entry("same.txt", 3, ten + 5),
        // Sent again by the second run, and one that came with it.
        entry("changed.txt", 6, three + 20),
        entry("new.txt", 1, three + 21),
    ];
    let removed = vec![
        entry("2030-01-03/150000/changed.txt", 5, three + 1),
        entry("2030-01-03/150000/gone.txt", 2, three + 2),
    ];
    let then = state_at(
        current.clone(),
        removed.clone(),
        Some("2030-01-02"),
        false,
        0,
    );
    assert_eq!(
        then.keys().collect::<Vec<_>>(),
        ["changed.txt", "gone.txt", "same.txt"]
    );
    assert_eq!(
        then["changed.txt"].at,
        "removed/2030-01-03/150000/changed.txt"
    );
    assert_eq!(then["same.txt"].at, "current/same.txt");
    // A clock five hours behind the world's: the stamp is 10:00 there, 15:00 in the world.
    let behind = vec![
        entry("2030-01-03/100000/changed.txt", 5, three + 1),
        entry("2030-01-03/100000/gone.txt", 2, three + 2),
    ];
    let then = state_at(
        current.clone(),
        behind,
        Some("2030-01-02"),
        false,
        -5 * 3600,
    );
    assert!(then.contains_key("same.txt") && !then.contains_key("new.txt"));
    // As of a day with no run on the next: the end of the day, as before.
    let then = state_at(
        current.clone(),
        removed.clone(),
        Some("2030-01-01"),
        false,
        0,
    );
    assert_eq!(then.keys().collect::<Vec<_>>(), ["changed.txt", "gone.txt"]);
    // A folder keeps each file's own time: nothing changes there.
    let then = state_at(current, removed, Some("2030-01-02"), true, 0);
    assert!(!then.contains_key("same.txt"));
}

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
        let to = under(&self.target.join(".library/trash"), p);
        std::fs::create_dir_all(to.parent().unwrap())?;
        std::fs::rename(under(self.target, p), to)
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
        &mut |_| Ok(()),
        &|| false,
        None,
    )
    .unwrap();
    (done, host.aside.into_inner().unwrap())
}

/// Items whose files are in the library's archive are counted, not listed among those the
/// copy brings; those of another indexed folder are in neither count.
#[test]
fn a_copys_archived_items_are_counted() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-archived");
    let dest = a_copy(&d);
    let target = d.join("media");
    let look = || {
        look_through(
            &place(&dest),
            "IDN/media/box",
            &target,
            &Filter::new(&["/.library/**"]),
            None,
            &Known::default(),
            &|| false,
        )
        .unwrap()
    };
    // (No index: no library's.)
    assert_eq!((look().items, look().archived), (None, 0));
    let index = |archived: Value| {
        json!({"items": [
            {"id": "1", "path": "a.txt", "archived": null},
            {"id": "2", "path": "songs/b.txt"},
            {"id": "3", "path": "old.mp4", "archived": archived},
            {"id": "4", "path": "Recordings/Easter", "kind": "recording", "archived": archived},
            {"id": "5", "path": "@Other/x.mp4", "archived": archived},
        ]})
        .to_string()
    };
    let at = "IDN/media/box/current/.library/index-readable.json";
    put(&dest, at, &index(json!({"at": 5, "key": "k"})), JAN2);
    let p = look();
    assert_eq!((p.items, p.archived), (Some(2), 2));
    assert_eq!(p.to_json()["archived"], 2);
    let done = restore(
        &place(&dest),
        "IDN/media/box",
        &target,
        &Filter::new(&["/.library/**"]),
        Mode::Merge,
        None,
        &Plain::new(&target),
        &mut |_| Ok(()),
        &|| false,
        None,
    )
    .unwrap();
    assert_eq!((done.fetched, done.failed.len()), (2, 0));
    assert_eq!(done.to_json()["archived"], 2);
    // None archived: said as 0.
    put(&dest, at, &index(Value::Null), JAN2);
    let p = look();
    assert_eq!((p.items, p.archived), (Some(4), 0));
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
        &Known::default(),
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
        &mut |_| Ok(()),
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
    let e = look_through(
        &p,
        "IDN/media/other",
        &target,
        &filter,
        None,
        &Known::default(),
        &|| false,
    )
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    let e = look_through(
        &p,
        "IDN/media/box",
        &target,
        &filter,
        Some("last week"),
        &Known::default(),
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
        &mut |_| Err(io::Error::new(io::ErrorKind::Interrupted, "stopped")),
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
        owed_rules(&d.join("owed.json")).unwrap(),
        ["/.library/trash/x", "/a.txt", "/songs/b.txt"]
    );
    assert!(owed_rules(&d.join("none.json")).unwrap().is_empty());
    // (Many: their top folders instead.)
    let many: Vec<String> = (0..=OWED_EACH)
        .map(|i| format!("songs [a]/{i}.txt"))
        .chain(["top.txt".to_owned()])
        .collect();
    std::fs::write(d.join("many.json"), json!(many).to_string()).unwrap();
    assert_eq!(
        owed_rules(&d.join("many.json")).unwrap(),
        [r"/songs \[a\]/**", "/top.txt"]
    );
    // (Of a library's own folder, the folders in it: never the index with them.)
    let many: Vec<String> = (0..=OWED_EACH)
        .map(|i| format!(".library/thumbs/{i}.jpg"))
        .chain([".library/facts.json".to_owned()])
        .collect();
    std::fs::write(d.join("side.json"), json!(many).to_string()).unwrap();
    assert_eq!(
        owed_rules(&d.join("side.json")).unwrap(),
        ["/.library/facts.json", "/.library/thumbs/**"]
    );
    // The days a copy can be restored as of.
    // (The run of the 4th moved files away: the copy as it was at the end of the 3rd.)
    assert_eq!(days(&p, "IDN/media/box").unwrap(), ["2030-01-03"]);
    assert_eq!(beside(&target, "x/a.tar.gz"), "x/a.tar.gz");
    put(&target, ".notes", "n", 1);
    put(&target, "x/a.tar.gz", "n", 1);
    assert_eq!(beside(&target, ".notes"), ".notes (2)");
    assert_eq!(beside(&target, "x/a.tar.gz"), "x/a.tar (2).gz");
}

/// A recording begun once the files here are listed isn't put aside, whether it is a folder or
/// one file; nor is a file changed since the restore was asked for, or just before.
#[test]
fn what_is_being_written_is_not_put_aside() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-in-use");
    let dest = a_copy(&d);
    let target = d.join("rec");
    for file in ["Live/tracks/01.wav", "cam.mp4", "cam-2.mp4", "old.txt"] {
        put(&target, file, "x", 1);
    }
    put(&target, "songs/b.txt", "mine!", 1);
    std::fs::write(target.join("new.txt"), "new").unwrap();
    /// Its recordings begin as the first file is about to be put aside.
    struct Begins(Plain);
    impl Host for Begins {
        fn aside(&self, path: &str, coming: bool) -> io::Result<()> {
            self.0.aside(path, coming)
        }
        fn putting_aside(&self) {
            let at = &self.0.target;
            idn_library::recording::mark_growing(&at.join("Live")).unwrap();
            idn_library::recording::mark_file_growing(&at.join("cam.mp4")).unwrap();
        }
        fn in_use(&self, path: &str) -> Option<String> {
            self.0.in_use(path)
        }
        fn free(&self, path: &str) -> String {
            self.0.free(path)
        }
    }
    let done = restore(
        &place(&dest),
        "IDN/media/box",
        &target,
        &Filter::new(&["/.library/**", "/.replaced/**"]),
        Mode::Replace,
        None,
        &Begins(Plain::new(&target).asked_at(idn_common::epoch::secs())),
        &mut |_| Ok(()),
        &|| false,
        None,
    )
    .unwrap();
    for file in ["Live/tracks/01.wav", "cam.mp4", "cam-2.mp4", "new.txt"] {
        assert!(target.join(file).is_file(), "{file}");
        let named = |f: &String| f.starts_with(&format!("{file}: "));
        assert!(done.failed.iter().any(named), "{file}: {:?}", done.failed);
    }
    assert_eq!((done.failed.len(), done.aside, done.fetched), (4, 2, 2));
    assert!(!target.join("old.txt").exists());
    assert_eq!(read(&target, "songs/b.txt").as_deref(), Some("two!!"));
    // One whose time is far ahead of the clock was not written now.
    put(
        &target,
        "ahead.txt",
        "x",
        idn_common::epoch::secs() + 86_400,
    );
    let host = Plain::new(&target).asked_at(idn_common::epoch::secs());
    assert_eq!(host.in_use("ahead.txt"), None);
}

/// A list of what is owed that can't be read is an error each time it is asked for, and is
/// left where it is: never nothing owed.
#[test]
fn what_is_owed_and_cant_be_read_is_an_error() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-owed-unread");
    let (blocked, damaged) = (d.join("blocked.json"), d.join("damaged.json"));
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(&damaged, r#"["a.txt", "#).unwrap();
    for file in [&blocked, &damaged] {
        for _ in 0..2 {
            let e = owed_rules(file).unwrap_err().to_string();
            assert!(e.contains(&file.display().to_string()), "{e}");
            assert!(file.exists());
        }
    }
    // A restore begins all the same where the list is only damaged.
    assert!(owed_before(&blocked).is_err());
    assert!(owed_before(&damaged).unwrap().is_none(), "not known");
    assert!(damaged.exists(), "until the new one is there");
}

/// Each site has its own list; one made in no site becomes that of the site the machine is in
/// next, a damaged one too.
#[test]
fn what_is_owed_is_kept_for_each_site() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-owed-sites");
    let keep = |site: &str, path: &str| {
        let owed = BTreeSet::from([path.to_owned()]);
        keep_owed(&owed_file(&d, site, "media"), &owed).unwrap();
    };
    keep("one", "a.txt");
    keep("", "b.txt");
    let of = |site: &str| owed_rules(&owed_file_now(&d, site, "media").unwrap()).unwrap();
    assert_eq!(of(""), ["/b.txt"]);
    for _ in 0..2 {
        assert_eq!(of("one"), ["/a.txt", "/b.txt"]);
        assert!(of("").is_empty() && of("two").is_empty());
    }
    let before = owed_file(&d, "", "media");
    std::fs::write(&before, r#"["c.txt", "#).unwrap();
    assert!(owed_rules(&owed_file_now(&d, "two", "media").unwrap()).is_err());
    assert!(!before.exists());
    assert_eq!(of("one"), ["/a.txt", "/b.txt"]);
}

/// A damaged list is set aside once a restore puts its own in its place, or owes nothing.
#[test]
fn a_damaged_list_of_what_is_owed_is_set_aside_by_the_next() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-owed-damaged");
    for owed in [BTreeSet::from(["b.txt".to_owned()]), BTreeSet::new()] {
        let file = d.join(format!("owed-{}.json", owed.len()));
        std::fs::write(&file, r#"["a.txt", "#).unwrap();
        // (Its own list written over by the next one isn't a damaged one.)
        for _ in 0..2 {
            keep_owed(&file, &owed).unwrap();
            assert_eq!(owed_rules(&file).unwrap().len(), owed.len());
            assert_eq!(file.exists(), !owed.is_empty());
            let copies = idn_common::fsutil::set_aside_copies(&file);
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert_eq!(std::fs::read(&copies[0]).unwrap(), br#"["a.txt", "#);
        }
    }
}

/// A file coming in beside one of its name passes over a place another file of the copy
/// comes in at, though nothing is there yet.
#[test]
fn a_place_another_file_of_the_copy_takes_is_passed_over() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-among");
    put(&d, "songs/b.txt", "mine", 1);
    let taken = HashSet::from(["songs/b (2).txt".to_owned()]);
    let host = Attached(&d);
    assert_eq!(free_among(&host, "songs/b.txt", &taken), "songs/b (3).txt");
    assert_eq!(
        free_among(&host, "songs/b.txt", &HashSet::new()),
        "songs/b (2).txt"
    );
}

#[test]
fn a_whole_restore_of_a_plain_folder_puts_what_it_replaces_in_its_own_folder() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-run");
    let dest = a_copy(&d);
    let target = d.join("rec");
    put(&target, "songs/b.txt", "mine!", JAN2 + 9 * 86_400);
    let ask = Ask {
        location: unlisted(place(&dest).remote().clone(), ""),
        base: "IDN/media/box".into(),
        own: Some("IDN/media/box".into()),
        target: target.clone(),
        exclude: vec!["/.library/trash/**".into()],
        mode: Mode::Replace,
        as_of: None,
        owed: Some(owed_file(&d, "", "media")),
        known: Known::default(),
    };
    // (What an earlier one owed ends with a restore that ends whole.)
    std::fs::write(owed_file(&d, "", "media"), r#"["a.txt"]"#).unwrap();
    let (stop, storage) = (Arc::default(), Storage::at(&d.join("state")));
    let (p, days) = look(&storage, &ask, &stop).unwrap();
    assert_eq!((p.missing, p.differing, p.only_here), (1, 1, 0));
    assert_eq!(days, ["2030-01-03"]);
    let mut seen = Progress::default();
    let done = super::run(
        &storage,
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
    assert!(!owed_file(&d, "", "media").exists());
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
    let (p, _) = look(&storage, &ask, &stop).unwrap();
    assert_eq!((p.same, p.missing, p.differing, p.only_here), (2, 0, 0, 0));
    assert_eq!(done.to_json()["fetched"], 2);
}

/// A copy brought back through rclone, for the destinations it reaches.
#[test]
fn a_copy_restored_through_rclone() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-rclone");
    let root = d.join("remote");
    let box_ = "IDN/media/box";
    put(
        &root,
        &format!("{box_}/current/intro.mp4"),
        "video bytes",
        JAN2,
    );
    put(
        &root,
        &format!("{box_}/current/songs/a.wav"),
        "sound",
        JAN2 + 60,
    );
    let gone = format!("{box_}/removed/2030-01-03/030405/songs/a.wav");
    put(&root, &gone, "old", JAN2 - 60);
    let target = d.join("here");
    // Here already: the same intro, another a.wav, a file of its own.
    put(&target, "intro.mp4", "video bytes", JAN2);
    put(&target, "songs/a.wav", "mine!", JAN2 + 600);
    put(&target, "notes.txt", "n", JAN2);
    let r = idn_rclone::testing::Stand::default();
    let stop = AtomicBool::new(false);
    let temp = d.join("tmp");
    let p = idn_rclone::RclonePlace::new(&r, place(&root).remote(), &temp, &stop);
    let filter = Filter::new(&["/.library/trash/**"]);
    let pv = look_through(&p, box_, &target, &filter, None, &Known::default(), &|| {
        false
    })
    .unwrap();
    assert_eq!(
        (
            pv.copy_files,
            pv.here_files,
            pv.same,
            pv.missing,
            pv.differing,
            pv.only_here
        ),
        (2, 3, 1, 0, 1, 1)
    );
    // Merged: the copy's a.wav comes in beside the one here, with its time, and its bytes
    // are told.
    let mut came = 0;
    let done = restore(
        &p,
        box_,
        &target,
        &filter,
        Mode::Merge,
        None,
        &Plain::new(&target),
        &mut |s| {
            came += s.came;
            Ok(())
        },
        &|| false,
        None,
    )
    .unwrap();
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    assert_eq!((done.fetched, came), (1, 5));
    assert_eq!(
        done.beside,
        [("songs/a.wav".to_owned(), "songs/a (2).wav".to_owned())]
    );
    assert_eq!(read(&target, "songs/a (2).wav").as_deref(), Some("sound"));
    let m = std::fs::metadata(target.join("songs/a (2).wav")).unwrap();
    assert_eq!(modified_of(&m), JAN2 + 60);
    assert_eq!(read(&target, "songs/a.wav").as_deref(), Some("mine!"));
    // As of the 2nd: a.wav as the 3rd's run moved it away.
    let other = d.join("then");
    let done = restore(
        &p,
        box_,
        &other,
        &filter,
        Mode::Merge,
        Some("2030-01-02"),
        &Plain::new(&other),
        &mut |_| Ok(()),
        &|| false,
        None,
    )
    .unwrap();
    assert_eq!(done.fetched, 2, "{:?}", done.failed);
    assert_eq!(read(&other, "songs/a.wav").as_deref(), Some("old"));
    // Each written where it goes: nothing by way of the temporary folder.
    assert!(!temp.exists());
}

/// A copy with a file under the name it had before only its letters' case changed here, in
/// a place that takes both names for one: the file isn't brought back beside itself. Another
/// file is.
#[test]
fn a_file_whose_name_changed_in_case_only_is_not_brought_back_beside_itself() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-case");
    let (root, target) = (d.join("remote"), d.join("here"));
    let at = |path: &str| format!("IDN/media/box/current/{path}");
    put(&root, &at("Solo.bin"), "one", JAN2);
    put(&root, &at("Songs/a.wav"), "sound", JAN2);
    put(&target, "sOLO.bin", "one", JAN2);
    put(&target, "songs/a.wav", "sound", JAN2);
    let stop = AtomicBool::new(false);
    let look = |share: bool| {
        let r = idn_rclone::testing::Stand {
            info: Some(json!({"Precision": 100, "Features": {"CaseInsensitive": share}})),
            ..Default::default()
        };
        let p = idn_rclone::RclonePlace::new(&r, place(&root).remote(), &d.join("tmp"), &stop);
        let filter = Filter::new(&[] as &[&str]);
        let pv = look_through(
            &p,
            "IDN/media/box",
            &target,
            &filter,
            None,
            &Known::default(),
            &|| false,
        )
        .unwrap();
        (pv.same, pv.missing, pv.only_here)
    };
    assert_eq!(look(true), (2, 0, 0));
    assert_eq!(look(false), (0, 2, 2));
    // Changed here since: the copy's is another file.
    put(&target, "sOLO.bin", "newer", JAN2 + 60);
    assert_eq!(look(true), (1, 1, 1));
}

/// A place that keeps no file's own time, as a store: each file's time is when it got it.
/// With the SHA-256 noted with some of its files, by their paths.
struct Store(FolderPlace, BTreeMap<String, String>);

impl Place for Store {
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.0.reach(folder)
    }
    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        self.0.files(dir, each)
    }
    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        self.0.folders(dir)
    }
    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.0.size(path)
    }
    fn put(
        &self,
        _: &str,
        _: &Path,
        _: idn_rclone::place::PutAs<'_>,
        _: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        panic!("a restore writes nothing there")
    }
    fn rename(&self, _: &str, _: &str) -> io::Result<()> {
        panic!("a restore moves nothing there")
    }
    fn remove(&self, _: &str) -> io::Result<()> {
        panic!("a restore removes nothing there")
    }
    fn remove_all(&self, _: &str) -> io::Result<()> {
        panic!("a restore removes nothing there")
    }
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        self.0.read(path, sink)
    }
    fn keeps_times(&self) -> bool {
        false
    }
    fn kept_sha256(&self, path: &str) -> io::Result<Option<String>> {
        Ok(self.1.get(path).cloned())
    }
}

/// From a store that has each file's SHA-256: a file here of the copy's size but with other
/// content is another file, whatever the times say, and one with the copy's content is the
/// copy's, however new. One without a SHA-256 there goes by size and time, as before.
#[test]
fn from_a_store_a_file_of_the_same_size_is_told_apart_by_its_content() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-store-sum");
    let dest = d.join("dest");
    let base = dest.join("IDN/media/box");
    let target = d.join("media");
    let mut sums = BTreeMap::new();
    for (name, there, here, noted) in [
        ("other.txt", "copy", "mine", true),
        ("touched.txt", "same", "same", true),
        ("unsaid.txt", "copy", "mine", false),
    ] {
        put(&base, &format!("current/{name}"), there, JAN2);
        // (Older than the store's copy, which looked the same; the second one newer.)
        let at = if name == "touched.txt" {
            JAN2 + 500
        } else {
            JAN2 - 500
        };
        put(&target, name, here, at);
        if noted {
            sums.insert(
                format!("IDN/media/box/current/{name}"),
                idn_open_protocol::hash::sha256_hex(there.as_bytes()),
            );
        }
    }
    let store = Store(place(&dest), sums);
    let merge = |stopped: &dyn Fn() -> bool| {
        restore(
            &store,
            "IDN/media/box",
            &target,
            &Filter::default(),
            Mode::Merge,
            None,
            &Plain::new(&target),
            &mut |_| Ok(()),
            stopped,
            None,
        )
    };
    let done = merge(&|| false).unwrap();
    assert_eq!((done.preview.same, done.preview.differing), (2, 1));
    assert_eq!(
        done.beside,
        [("other.txt".to_owned(), "other (2).txt".to_owned())]
    );
    assert_eq!(read(&target, "other.txt").as_deref(), Some("mine"));
    assert_eq!(read(&target, "other (2).txt").as_deref(), Some("copy"));
    // Again: known by its content, though its time here is another.
    put(&target, "other (2).txt", "copy", JAN2 + 900);
    let again = merge(&|| false).unwrap();
    assert_eq!((again.fetched, again.owed), (0, 0));
    // Told to stop: no file is read to its end for it.
    let asked = std::cell::Cell::new(0);
    let e = sha256_here(&target.join("other.txt"), &|| {
        asked.set(asked.get() + 1);
        asked.get() > 1
    })
    .unwrap_err();
    assert_eq!(trouble(&e), Trouble::Stopped);
}

/// From a store, as of a past day: a file changed since without a change of size is the
/// copy's of that day again, not left at its newer content. (The store's times are when it
/// got each file: the version moved away has the time of the move, later than the file
/// here, which looked the same.)
#[test]
fn from_a_store_a_file_changed_since_at_the_same_size_is_restored_as_of_the_day() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-store-day");
    let dest = d.join("dest");
    let base = dest.join("IDN/media/box");
    let (first, second) = (JAN2 + 86_400 + 3600, JAN2 + 86_400 + 7200);
    // Sent by the first run of the 3rd; `song` changed at 01:30 and sent again at 02:00,
    // its version before moved away by that run.
    put(&base, "current/kept.txt", "kept", first);
    put(&base, "current/song.txt", "new!", second + 5);
    put(
        &base,
        "removed/2030-01-03/020000/song.txt",
        "old!",
        second + 1,
    );
    // Changed in that run too, but the one here is still the day's (its time says so).
    put(&base, "current/other.txt", "NEW?", second + 6);
    put(
        &base,
        "removed/2030-01-03/020000/other.txt",
        "old?",
        second + 2,
    );
    let target = d.join("media");
    put(&target, "kept.txt", "kept", first - 100);
    // (Changed on the 3rd, wherever this machine's clock puts the end of the 2nd.)
    put(&target, "song.txt", "new!", second + 14 * 3600);
    put(&target, "other.txt", "old?", JAN2 - 86_400);
    let store = Store(place(&dest), BTreeMap::new());
    let look = |as_of| {
        let p = look_through(
            &store,
            "IDN/media/box",
            &target,
            &Filter::default(),
            as_of,
            &Known::default(),
            &|| false,
        )
        .unwrap();
        (p.copy_files, p.same, p.missing, p.differing)
    };
    assert_eq!(look(None).0, 3);
    assert_eq!(look(Some("2030-01-02")), (3, 2, 0, 1));
    let done = restore(
        &store,
        "IDN/media/box",
        &target,
        &Filter::default(),
        Mode::Replace,
        Some("2030-01-02"),
        &Plain::new(&target),
        &mut |_| Ok(()),
        &|| false,
        None,
    )
    .unwrap();
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    assert_eq!(read(&target, "song.txt").as_deref(), Some("old!"));
    assert_eq!(read(&target, "kept.txt").as_deref(), Some("kept"));
    // What that restore fetched is known again: nothing to do a second time.
    assert_eq!(read(&target, "other.txt").as_deref(), Some("old?"));
    assert_eq!(look(Some("2030-01-02")), (3, 3, 0, 0));
}

/// A folder that goes away: after `reads` files read (the one then under way cut), until
/// it was asked for `asks` times more.
struct Leaves {
    place: FolderPlace,
    state: std::sync::Mutex<Left>,
}

struct Left {
    reads: u32,
    asks: u32,
    away: bool,
}

impl Leaves {
    fn after(dest: &Path, reads: u32, asks: u32) -> Leaves {
        Leaves {
            place: place(dest),
            state: std::sync::Mutex::new(Left {
                reads,
                asks,
                away: false,
            }),
        }
    }

    fn gone() -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionReset, "it went away")
    }
}

impl Place for Leaves {
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.place.reach(folder)
    }
    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        self.place.files(dir, each)
    }
    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut s = self.state.lock().unwrap();
        if s.away {
            if s.asks > 0 {
                s.asks -= 1;
                return Err(Leaves::gone());
            }
            s.away = false;
            s.reads = u32::MAX;
        }
        drop(s);
        self.place.folders(dir)
    }
    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.place.size(path)
    }
    fn put(
        &self,
        _: &str,
        _: &Path,
        _: idn_rclone::place::PutAs<'_>,
        _: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        panic!("a restore writes nothing there")
    }
    fn rename(&self, _: &str, _: &str) -> io::Result<()> {
        panic!("a restore moves nothing there")
    }
    fn remove(&self, _: &str) -> io::Result<()> {
        panic!("a restore removes nothing there")
    }
    fn remove_all(&self, _: &str) -> io::Result<()> {
        panic!("a restore removes nothing there")
    }
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        {
            let mut s = self.state.lock().unwrap();
            if s.reads == 0 {
                s.away = true;
                drop(s);
                sink(b"x")?;
                return Err(Leaves::gone());
            }
            s.reads -= 1;
        }
        self.place.read(path, sink)
    }
    fn keeps_times(&self) -> bool {
        self.place.keeps_times()
    }
}

/// A destination that goes away under a restore is waited for, and the file that was cut
/// fetched again; one that stays away ends the restore, said once, the rest still owed.
#[test]
fn a_destination_that_goes_away_is_waited_for_and_then_given_up_once() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-away");
    let dest = d.join("dest");
    let base = dest.join("IDN/media/box/current");
    for n in ["a", "b", "c", "d"] {
        put(&base, &format!("{n}.txt"), n, JAN2);
    }
    let owed = d.join("owed.json");
    let run = |place: &dyn Place, target: &Path, total: Duration| {
        restore_with(
            place,
            "IDN/media/box",
            target,
            &Filter::default(),
            Mode::Replace,
            None,
            &Plain::new(target),
            &mut |_| Ok(()),
            &|| false,
            Some(&owed),
            Patience {
                first: Duration::from_millis(1),
                most: Duration::from_millis(5),
                total,
            },
            Some("IDN/media/box"),
            &Known::default(),
        )
        .unwrap()
    };
    // Back after a few tries: nothing is missing, and nothing said to have failed.
    let target = d.join("back");
    let done = run(
        &Leaves::after(&dest, 1, 3),
        &target,
        Duration::from_secs(60),
    );
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    assert_eq!((done.fetched, done.owed, done.stopped), (4, 0, false));
    assert!(done.gone.is_none());
    assert_eq!(read(&target, "b.txt").as_deref(), Some("b"));
    // Not back in time.
    let target = d.join("gone");
    let done = run(
        &Leaves::after(&dest, 1, u32::MAX),
        &target,
        Duration::from_millis(20),
    );
    assert_eq!(done.failed.len(), 1, "{:?}", done.failed);
    assert!(done.failed[0].contains("run the restore again"));
    assert_eq!((done.fetched, done.owed, done.stopped), (1, 3, false));
    assert!(done.gone.is_some(), "its location is told");
    assert_eq!(owed_rules(&owed).unwrap(), ["/b.txt", "/c.txt", "/d.txt"]);
    // Run again: the rest.
    let done = run(&place(&dest), &target, Duration::ZERO);
    assert_eq!((done.fetched, done.owed), (3, 0), "{:?}", done.failed);
}

/// A store that stops answering once it was asked for some files' SHA-256, until its folders
/// were asked for a few times more.
struct Quiet {
    store: Store,
    /// How many SHA-256 it still answers, then how often its folders are asked for in vain.
    left: std::sync::Mutex<(u32, u32)>,
}

impl Quiet {
    /// Whether it answers now: `sum` when asked for one, else for its folders.
    fn answers(&self, sum: bool) -> io::Result<()> {
        let mut left = self.left.lock().unwrap();
        match (*left, sum) {
            ((0, 0), _) => {
                left.0 = u32::MAX;
                Ok(())
            }
            ((0, _), true) => Err(Leaves::gone()),
            ((0, _), false) => {
                left.1 -= 1;
                Err(Leaves::gone())
            }
            (_, true) => {
                left.0 -= 1;
                Ok(())
            }
            (_, false) => Ok(()),
        }
    }
}

impl Place for Quiet {
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.store.reach(folder)
    }
    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        self.store.files(dir, each)
    }
    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        self.answers(false)?;
        self.store.folders(dir)
    }
    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.store.size(path)
    }
    fn put(
        &self,
        path: &str,
        from: &Path,
        with: idn_rclone::place::PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.store.put(path, from, with, moved)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.store.rename(from, to)
    }
    fn remove(&self, path: &str) -> io::Result<()> {
        self.store.remove(path)
    }
    fn remove_all(&self, dir: &str) -> io::Result<()> {
        self.store.remove_all(dir)
    }
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        self.store.read(path, sink)
    }
    fn keeps_times(&self) -> bool {
        false
    }
    fn kept_sha256(&self, path: &str) -> io::Result<Option<String>> {
        self.answers(true)?;
        self.store.kept_sha256(path)
    }
}

/// A merge run again asks a store about each file that came in beside one here: a store that
/// goes away then is waited for too, and one that stays away is said once, not for each file.
#[test]
fn a_store_that_goes_away_as_a_merge_run_again_compares_is_waited_for() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-away-beside");
    let (dest, target) = (d.join("dest"), d.join("media"));
    let mut sums = BTreeMap::new();
    for n in ["a", "b", "c"] {
        let at = format!("IDN/media/box/current/{n}.txt");
        put(&dest, &at, "copy", JAN2);
        sums.insert(at, idn_open_protocol::hash::sha256_hex(b"copy"));
        put(&target, &format!("{n}.txt"), "mine", JAN2);
        put(&target, &format!("{n} (2).txt"), "copy", JAN2);
    }
    let run = |asks: u32, total: Duration| {
        let place = Quiet {
            store: Store(place(&dest), sums.clone()),
            // (The three looked at as it begins are answered.)
            left: std::sync::Mutex::new((3, asks)),
        };
        restore_with(
            &place,
            "IDN/media/box",
            &target,
            &Filter::default(),
            Mode::Merge,
            None,
            &Plain::new(&target),
            &mut |_| Ok(()),
            &|| false,
            None,
            Patience {
                first: Duration::from_millis(1),
                most: Duration::from_millis(5),
                total,
            },
            Some("IDN/media/box"),
            &Known::default(),
        )
        .unwrap()
    };
    let done = run(2, Duration::from_secs(60));
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    assert_eq!((done.preview.differing, done.fetched, done.owed), (3, 0, 0));
    let done = run(u32::MAX, Duration::from_millis(20));
    assert_eq!(done.failed.len(), 1, "{:?}", done.failed);
    assert!(done.failed[0].contains("run the restore again"));
    assert_eq!((done.fetched, done.owed, done.stopped), (0, 3, false));
}

/// A file that was cut is told of as begun again: nothing that came before the cut stays
/// counted, and one that ends is on its way no more.
#[test]
fn a_file_that_was_cut_is_told_of_from_its_beginning() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-cut");
    let (dest, target) = (d.join("dest"), d.join("back"));
    put(&dest, "IDN/media/box/current/a.txt", "abc", JAN2);
    let mut told = Vec::new();
    let done = restore_with(
        &Leaves::after(&dest, 0, 1),
        "IDN/media/box",
        &target,
        &Filter::default(),
        Mode::Merge,
        None,
        &Plain::new(&target),
        &mut |s| {
            told.push(s.now);
            Ok(())
        },
        &|| false,
        None,
        Patience {
            first: Duration::from_millis(1),
            most: Duration::from_millis(5),
            total: Duration::from_secs(60),
        },
        Some("IDN/media/box"),
        &Known::default(),
    )
    .unwrap();
    assert_eq!(done.fetched, 1, "{:?}", done.failed);
    assert_eq!(
        told,
        [Some((0, 3)), Some((1, 3)), Some((0, 3)), Some((3, 3)), None]
    );
}

/// A host whose `film.mp4` takes `film.srt` with it, as a library's item does those
/// attached to it.
struct Attached<'a>(&'a Path);

impl Host for Attached<'_> {
    fn aside(&self, p: &str, _coming: bool) -> io::Result<()> {
        std::fs::remove_file(under(self.0, p))?;
        if p == "film.mp4" {
            std::fs::remove_file(under(self.0, "film.srt"))?;
        }
        Ok(())
    }

    fn free(&self, p: &str) -> String {
        beside(self.0, p)
    }
}

/// A file that was here as in the copy and went with one put aside is brought back.
#[test]
fn a_file_that_went_with_one_put_aside_comes_back() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-attached");
    let (dest, target) = (d.join("dest"), d.join("media"));
    put(
        &dest,
        "IDN/media/box/current/film.srt",
        "what is said",
        JAN2,
    );
    put(&target, "film.srt", "what is said", JAN2);
    put(&target, "film.mp4", "only here", JAN2);
    let done = restore(
        &place(&dest),
        "IDN/media/box",
        &target,
        &Filter::default(),
        Mode::Replace,
        None,
        &Attached(&target),
        &mut |_| Ok(()),
        &|| false,
        None,
    )
    .unwrap();
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    assert_eq!((done.preview.same, done.aside, done.fetched), (1, 1, 1));
    assert_eq!(done.owed, 0);
    assert_eq!(read(&target, "film.srt").as_deref(), Some("what is said"));
}

/// Of a limit for each way, a restore goes by the download's.
#[test]
fn a_restore_is_held_to_the_download_limit() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-limit");
    let (dest, target) = (d.join("dest"), d.join("media"));
    // (A minute and more at the upload's byte a second.)
    let body = "x".repeat(100);
    put(&dest, "IDN/media/box/current/a.txt", &body, JAN2);
    let ask = Ask {
        location: unlisted(place(&dest).remote().clone(), "1B:off"),
        base: "IDN/media/box".into(),
        own: Some("IDN/media/box".into()),
        target: target.clone(),
        exclude: Vec::new(),
        mode: Mode::Merge,
        as_of: None,
        owed: None,
        known: Known::default(),
    };
    let began = Instant::now();
    let done = super::run(
        &Storage::at(&d.join("state")),
        &ask,
        &Plain::new(&target),
        &Arc::default(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(done.fetched, 1, "{:?}", done.failed);
    assert!(began.elapsed() < Duration::from_secs(50));
}

/// Many files of the copy's size in a store: each is told by its own SHA-256, whichever is
/// answered first, and a look says what a restore then finds.
#[test]
fn from_a_store_many_files_are_compared_each_with_its_own() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-store-many");
    let dest = d.join("dest");
    let target = d.join("media");
    let mut sums = BTreeMap::new();
    for n in 0..60 {
        let at = format!("IDN/media/box/current/{n:02}.txt");
        let there = format!("copy {n:02}");
        put(&dest, &at, &there, JAN2);
        sums.insert(at, idn_open_protocol::hash::sha256_hex(there.as_bytes()));
        // (Every third has other content here, of the same size.)
        let here = if n % 3 == 0 {
            format!("mine {n:02}")
        } else {
            there
        };
        put(&target, &format!("{n:02}.txt"), &here, JAN2 - 500);
    }
    let store = Store(place(&dest), sums);
    let filter = Filter::default();
    let t = todo(
        &store,
        "IDN/media/box",
        &target,
        &filter,
        None,
        &Known::default(),
        &|| false,
    )
    .unwrap();
    assert_eq!((t.preview.same, t.preview.differing), (40, 20));
    for (n, (path, _)) in t.differing.iter().enumerate() {
        assert_eq!(*path, format!("{:02}.txt", n * 3));
    }
    let p = look_through(
        &store,
        "IDN/media/box",
        &target,
        &filter,
        None,
        &Known::default(),
        &|| false,
    )
    .unwrap();
    assert_eq!(p, t.preview);
    let e = look_through(
        &store,
        "IDN/media/box",
        &target,
        &filter,
        None,
        &Known::default(),
        &|| true,
    )
    .unwrap_err();
    assert_eq!(trouble(&e), Trouble::Stopped);
}

/// What a look read here isn't read again for the restore after it: only a file that changed
/// since is, and every file where that is asked for, which finds one damaged on the disk.
#[test]
fn from_a_store_a_restore_goes_by_what_the_look_read() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-store-known");
    let dest = d.join("dest");
    let target = d.join("media");
    let mut sums = BTreeMap::new();
    for name in ["kept.txt", "damaged.txt", "changed.txt"] {
        let at = format!("IDN/media/box/current/{name}");
        put(&dest, &at, "copy", JAN2);
        sums.insert(at, idn_open_protocol::hash::sha256_hex(b"copy"));
        put(&target, name, "copy", JAN2 - 500);
    }
    let store = Store(place(&dest), sums);
    let filter = Filter::default();
    let known = Known::default();
    let differing = |known: &Known| {
        let base = "IDN/media/box";
        let t = todo(&store, base, &target, &filter, None, known, &|| false).unwrap();
        let names = t.differing.into_iter().map(|(p, _)| p);
        names.collect::<Vec<String>>()
    };
    assert!(differing(&known).is_empty());
    put(&target, "changed.txt", "mine", JAN2 - 400);
    // (Its size and time as they were: nothing but its bytes tells.)
    put(&target, "damaged.txt", "c0py", JAN2 - 500);
    assert_eq!(differing(&known), ["changed.txt"]);
    let check = Known {
        check_files: true,
        ..known.clone()
    };
    assert_eq!(differing(&check), ["changed.txt", "damaged.txt"]);
}

/// Things done several at once: each once, no more at a time than said; an error or a stop
/// ends them all.
#[test]
fn several_at_once_are_each_done_once_and_end_together() {
    let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let one = |n: usize, _: &dyn Fn() -> bool| -> io::Result<usize> {
        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(1));
        now.fetch_sub(1, Ordering::SeqCst);
        Ok(n * 2)
    };
    let mut got = BTreeMap::new();
    several(4, 50, &|| false, &one, &mut |n, v| {
        assert!(got.insert(n, v).is_none());
        Ok(())
    })
    .unwrap();
    assert!(got.len() == 50 && got.iter().all(|(n, v)| *v == n * 2));
    assert!(most.load(Ordering::SeqCst) <= 4);
    several(4, 0, &|| false, &one, &mut |_, _| panic!("none to do")).unwrap();
    // The first error is the one told; those waiting are given up.
    let e = several(
        2,
        1000,
        &|| false,
        &|n, halted| {
            if n == 0 {
                return Err(io::Error::other("no"));
            }
            while !halted() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err::<(), _>(cut())
        },
        &mut |_, _| Ok(()),
    )
    .unwrap_err();
    assert_eq!(e.to_string(), "no");
    let e = several(2, 1000, &|| true, &one, &mut |_, _| Ok(())).unwrap_err();
    assert_eq!(trouble(&e), Trouble::Stopped);
}

/// The plan is told from the two lists alone: what is the same, missing, different and only
/// here, a name in another case where the place takes the two for one, and files of one
/// size by what was told of their content.
#[test]
fn what_there_is_to_do_is_told_from_two_lists() {
    let copy = || -> BTreeMap<String, Version> {
        [
            ("Case.txt", 3, JAN2),
            ("differs.txt", 5, JAN2),
            ("missing.txt", 7, JAN2),
            ("same.txt", 2, JAN2),
        ]
        .into_iter()
        .map(|(path, size, modified)| {
            let at = format!("current/{path}");
            (path.to_owned(), Version { at, size, modified })
        })
        .collect()
    };
    let here = || -> BTreeMap<String, Here> {
        [
            ("cASE.txt", 3, JAN2),
            ("differs.txt", 5, JAN2 + 60),
            ("only.txt", 1, JAN2),
            ("same.txt", 2, JAN2 + 1),
        ]
        .into_iter()
        .map(|(path, size, modified)| (path.to_owned(), Here { size, modified }))
        .collect()
    };
    let names = |l: &[(String, Version)]| l.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
    let t = plan(copy(), here(), &Alike::default());
    assert_eq!(names(&t.fetch), ["Case.txt", "missing.txt"]);
    assert_eq!(names(&t.differing), ["differs.txt"]);
    assert_eq!(names(&t.same), ["same.txt"]);
    assert_eq!(t.only_here, ["cASE.txt", "only.txt"]);
    assert_eq!(
        t.preview,
        Preview {
            copy_files: 4,
            copy_bytes: 17,
            here_files: 4,
            same: 1,
            missing: 2,
            missing_bytes: 10,
            differing: 1,
            differing_bytes: 5,
            only_here: 2,
            ..Default::default()
        }
    );
    // One name in two cases is one file there; content says what times don't.
    let alike = Alike {
        ignores_case: true,
        by_content: Some(
            [
                ("Case.txt", true),
                ("differs.txt", true),
                ("same.txt", false),
            ]
            .into_iter()
            .map(|(path, same)| (format!("current/{path}"), same))
            .collect(),
        ),
    };
    let t = plan(copy(), here(), &alike);
    assert_eq!(names(&t.fetch), ["missing.txt"]);
    // (By its name here.)
    assert_eq!(names(&t.same), ["cASE.txt", "differs.txt"]);
    assert_eq!(names(&t.differing), ["same.txt"]);
    assert_eq!(t.only_here, ["only.txt"]);
    // Nothing in the copy: everything is only here.
    let t = plan(BTreeMap::new(), here(), &Alike::default());
    assert_eq!((t.preview.copy_files, t.only_here.len()), (0, 4));
}

/// As of a day the copy holds nothing of, from a folder and from a store: a look says so, a
/// merge changes nothing, and a replace is refused with everything here left as it is.
#[test]
fn as_of_a_day_with_nothing_in_the_copy_nothing_is_changed() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-empty-day");
    let (dest, target) = (d.join("dest"), d.join("media"));
    put(&dest, "IDN/media/box/current/a.txt", "one", JAN2);
    put(&dest, "IDN/media/box/current/songs/b.txt", "two", JAN2);
    put(&target, "a.txt", "mine", 1);
    put(&target, "only.txt", "here", 1);
    let store = Store(place(&dest), BTreeMap::new());
    let folder = place(&dest);
    let owed = d.join("owed.json");
    for from in [&folder as &dyn Place, &store] {
        let day = Some("2029-12-01");
        let filter = Filter::default();
        let p = look_through(
            from,
            "IDN/media/box",
            &target,
            &filter,
            day,
            &Known::default(),
            &|| false,
        )
        .unwrap();
        assert_eq!((p.copy_files, p.missing, p.only_here), (0, 0, 2));
        assert_eq!(p.need(), 0);
        let go = |mode| {
            restore(
                from,
                "IDN/media/box",
                &target,
                &filter,
                mode,
                day,
                &Plain::new(&target),
                &mut |_| Ok(()),
                &|| false,
                Some(&owed),
            )
        };
        let done = go(Mode::Merge).unwrap();
        assert_eq!((done.fetched, done.aside, done.owed), (0, 0, 0));
        assert!(done.failed.is_empty() && done.beside.is_empty());
        let e = go(Mode::Replace).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(e.to_string().contains("2029-12-01"), "{e}");
        assert_eq!(read(&target, "a.txt").as_deref(), Some("mine"));
        assert_eq!(read(&target, "only.txt").as_deref(), Some("here"));
        assert!(!target.join(REPLACED_DIR).exists() && !owed.exists());
    }
}

/// A place that hands out only the first half of `a.txt`, as often as said, and says it sent
/// all of it.
struct Short(FolderPlace, std::sync::Mutex<u32>);

impl Place for Short {
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.0.reach(folder)
    }
    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        self.0.files(dir, each)
    }
    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        self.0.folders(dir)
    }
    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.0.size(path)
    }
    fn put(
        &self,
        _: &str,
        _: &Path,
        _: idn_rclone::place::PutAs<'_>,
        _: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        panic!("a restore writes nothing there")
    }
    fn rename(&self, _: &str, _: &str) -> io::Result<()> {
        panic!("a restore moves nothing there")
    }
    fn remove(&self, _: &str) -> io::Result<()> {
        panic!("a restore removes nothing there")
    }
    fn remove_all(&self, _: &str) -> io::Result<()> {
        panic!("a restore removes nothing there")
    }
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let mut left = self.1.lock().unwrap();
        if !path.ends_with("/a.txt") || *left == 0 {
            return self.0.read(path, sink);
        }
        *left -= 1;
        let mut all = Vec::new();
        let n = self.0.read(path, &mut |b| {
            all.extend_from_slice(b);
            Ok(())
        })?;
        sink(&all[..all.len() / 2])?;
        Ok(n)
    }
    fn keeps_times(&self) -> bool {
        self.0.keeps_times()
    }
}

/// A file that comes shorter than the copy's listing says is not put in its place: it is
/// fetched again, and one that stays short is said, owed, and comes with the next restore;
/// what it was to replace is where it was put aside.
#[test]
fn a_file_cut_short_never_becomes_a_restored_one() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-short");
    let (dest, target) = (d.join("dest"), d.join("media"));
    put(&dest, "IDN/media/box/current/a.txt", "all of it", JAN2);
    put(&dest, "IDN/media/box/current/b.txt", "whole", JAN2);
    put(&target, "a.txt", "mine", JAN2 + 60);
    let owed = d.join("owed.json");
    let run = |place: &dyn Place, target: &Path| {
        restore_with(
            place,
            "IDN/media/box",
            target,
            &Filter::default(),
            Mode::Replace,
            None,
            &Attached(target),
            &mut |_| Ok(()),
            &|| false,
            Some(&owed),
            Patience {
                first: Duration::from_millis(1),
                most: Duration::from_millis(5),
                total: Duration::from_secs(60),
            },
            Some("IDN/media/box"),
            &Known::default(),
        )
        .unwrap()
    };
    let names = |dir: &Path| {
        let mut n: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    };
    // Always short: not there, nor half of it under any name.
    let done = run(&Short(place(&dest), u32::MAX.into()), &target);
    assert_eq!((done.aside, done.fetched, done.owed), (1, 1, 1));
    assert_eq!(done.failed.len(), 1, "{:?}", done.failed);
    assert!(done.failed[0].contains("4 bytes came"), "{:?}", done.failed);
    assert_eq!(names(&target), ["b.txt"]);
    assert_eq!(owed_rules(&owed).unwrap(), ["/a.txt"]);
    // Short once: whole at the second try.
    let done = run(&Short(place(&dest), 1.into()), &target);
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    assert_eq!((done.fetched, done.owed), (1, 0));
    assert_eq!(read(&target, "a.txt").as_deref(), Some("all of it"));
    assert_eq!(names(&target), ["a.txt", "b.txt"]);
    // One put aside for it is where it was put aside.
    let other = d.join("other");
    put(&other, "a.txt", "mine", JAN2 + 60);
    let host = Plain::new(&other);
    let done = restore_with(
        &Short(place(&dest), u32::MAX.into()),
        "IDN/media/box",
        &other,
        &Filter::new(&["/.replaced/**"]),
        Mode::Replace,
        None,
        &host,
        &mut |_| Ok(()),
        &|| false,
        None,
        Patience {
            first: Duration::from_millis(1),
            most: Duration::from_millis(5),
            total: Duration::from_secs(60),
        },
        Some("IDN/media/box"),
        &Known::default(),
    )
    .unwrap();
    assert_eq!((done.aside, done.fetched, done.owed), (1, 1, 1));
    let kept = names(&other.join(REPLACED_DIR)).remove(0);
    assert_eq!(
        read(&other.join(REPLACED_DIR).join(kept), "a.txt").as_deref(),
        Some("mine")
    );
}

/// The copy `base` of `dest` merged into `target`, for `host`.
fn merged(
    dest: &Path,
    base: &str,
    target: &Path,
    host: &dyn Host,
    owed: &Path,
    own: Option<&str>,
) -> Done {
    restore_with(
        &place(dest),
        base,
        target,
        &Filter::default(),
        Mode::Merge,
        None,
        host,
        &mut |_| Ok(()),
        &|| false,
        Some(owed),
        OUTAGE,
        own,
        &Known::default(),
    )
    .unwrap()
}

/// A merge of another machine's copy leaves what an earlier restore owes owed, as long as
/// this machine's copy has it: the next copy would take it for deleted.
#[test]
fn what_an_earlier_restore_owes_stays_owed_after_a_merge_of_another_copy() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-owed-kept");
    let (dest, target, owed) = (d.join("dest"), d.join("media"), d.join("owed.json"));
    put(&dest, "IDN/media/box/current/b.txt", "two", JAN2);
    put(&dest, "IDN/media/other/current/c.txt", "three", JAN2);
    std::fs::write(&owed, r#"["b.txt", "x.txt"]"#).unwrap();
    let plain = Plain::new(&target);
    let from = |base: &str, own: Option<&str>| merged(&dest, base, &target, &plain, &owed, own);
    // Where its own copy is isn't known: all that isn't here.
    let done = from("IDN/media/other", None);
    assert_eq!((done.fetched, done.owed), (1, 2), "{:?}", done.failed);
    assert_eq!(owed_rules(&owed).unwrap(), ["/b.txt", "/x.txt"]);
    let done = from("IDN/media/other", Some("IDN/media/box"));
    assert_eq!((done.fetched, done.owed), (0, 1), "{:?}", done.failed);
    assert_eq!(owed_rules(&owed).unwrap(), ["/b.txt"]);
    assert!(owed_warning(&owed).contains("run the restore again"));
    let done = from("IDN/media/box", Some("IDN/media/box"));
    assert_eq!((done.fetched, done.owed), (1, 0), "{:?}", done.failed);
    assert_eq!(owed_warning(&owed), "");
}

/// A disk that has room when asked at first, and for one file.
struct Fills(Plain, AtomicUsize);

impl Host for Fills {
    fn aside(&self, p: &str, coming: bool) -> io::Result<()> {
        self.0.aside(p, coming)
    }
    fn free(&self, p: &str) -> String {
        self.0.free(p)
    }
    fn room(&self, _: u64) -> io::Result<()> {
        match self.1.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => Ok(()),
            _ => Err(io::Error::other("no room")),
        }
    }
}

/// A disk that fills up meanwhile ends the restore, said once, the rest owed.
#[test]
fn a_disk_that_fills_up_ends_the_restore_once() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-full");
    let (dest, target, owed) = (d.join("dest"), d.join("media"), d.join("owed.json"));
    for n in ["a", "b", "c"] {
        put(&dest, &format!("IDN/media/box/current/{n}.txt"), n, JAN2);
    }
    let base = "IDN/media/box";
    let host = Fills(Plain::new(&target), AtomicUsize::new(0));
    let done = merged(&dest, base, &target, &host, &owed, Some(base));
    assert_eq!((done.fetched, done.owed), (1, 2));
    assert_eq!(done.failed.len(), 1, "{:?}", done.failed);
    assert!(
        done.failed[0].contains("when there is room"),
        "{:?}",
        done.failed
    );
    assert_eq!(owed_rules(&owed).unwrap(), ["/b.txt", "/c.txt"]);
}

/// A library that takes nothing now.
struct TakesNone(Plain);

impl Host for TakesNone {
    fn aside(&self, p: &str, coming: bool) -> io::Result<()> {
        self.0.aside(p, coming)
    }
    fn free(&self, p: &str) -> String {
        self.0.free(p)
    }
    fn coming(&self, _: &[(String, u64)]) -> io::Result<()> {
        Err(io::Error::other("the disk is away"))
    }
}

/// A restore refused at its start says why as its error too, not only among what failed; a
/// file that couldn't be brought is no such error.
#[test]
fn a_restore_refused_at_its_start_says_why_as_its_error() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-refused");
    let (dest, target, owed) = (d.join("dest"), d.join("media"), d.join("owed.json"));
    for n in ["a", "b"] {
        put(&dest, &format!("IDN/media/box/current/{n}.txt"), n, JAN2);
    }
    let base = "IDN/media/box";
    let host = TakesNone(Plain::new(&target));
    let done = merged(&dest, base, &target, &host, &owed, Some(base));
    assert_eq!((done.fetched, done.owed), (0, 2));
    assert_eq!(done.failed, ["the disk is away"]);
    assert_eq!(done.error(), Some("the disk is away"));
    let full = Fills(Plain::new(&target), AtomicUsize::new(0));
    let done = merged(&dest, base, &target, &full, &owed, Some(base));
    assert_eq!((done.fetched, done.failed.len()), (1, 1));
    assert_eq!(done.error(), None);
}

/// The folder's disk goes away once a file came.
#[cfg(target_os = "linux")]
struct Unplugged<'a>(Plain, &'a Path);

#[cfg(target_os = "linux")]
impl Host for Unplugged<'_> {
    fn aside(&self, p: &str, coming: bool) -> io::Result<()> {
        self.0.aside(p, coming)
    }
    fn free(&self, p: &str) -> String {
        self.0.free(p)
    }
    fn fetched(&self, _: &str) {
        // (Another file system at its path, which takes no file.)
        std::fs::remove_file(self.1).unwrap();
        std::os::unix::fs::symlink("/proc", self.1).unwrap();
    }
}

/// The disk the folder is on goes away: nothing is put on what is at its path then.
#[cfg(target_os = "linux")]
#[test]
fn a_restore_ends_when_the_disk_here_goes_away() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-unplugged");
    let (dest, target, owed) = (d.join("dest"), d.join("media"), d.join("owed.json"));
    for n in ["a", "b", "c"] {
        put(&dest, &format!("IDN/media/box/current/{n}.txt"), n, JAN2);
    }
    std::fs::create_dir(d.join("disk")).unwrap();
    std::os::unix::fs::symlink(d.join("disk"), &target).unwrap();
    let base = "IDN/media/box";
    let host = Unplugged(Plain::new(&target), &target);
    let done = merged(&dest, base, &target, &host, &owed, Some(base));
    assert_eq!(done.failed.len(), 1, "{:?}", done.failed);
    assert!(done.failed[0].contains("went away"), "{:?}", done.failed);
    assert_eq!((done.fetched, done.owed), (1, 2));
    assert_eq!(owed_rules(&owed).unwrap(), ["/b.txt", "/c.txt"]);
}

/// Stopped right after something was put aside: the file that went with it is owed too.
#[test]
fn a_file_that_went_with_one_put_aside_is_owed_at_a_stop() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-attached-stop");
    let (dest, target, owed) = (d.join("dest"), d.join("media"), d.join("owed.json"));
    put(&dest, "IDN/media/box/current/film.srt", "said", JAN2);
    put(&target, "film.srt", "said", JAN2);
    put(&target, "film.mp4", "only here", JAN2);
    let done = restore(
        &place(&dest),
        "IDN/media/box",
        &target,
        &Filter::default(),
        Mode::Replace,
        None,
        &Attached(&target),
        &mut |_| Ok(()),
        &|| !target.join("film.mp4").exists(),
        Some(&owed),
    )
    .unwrap();
    assert!(done.stopped);
    assert_eq!((done.fetched, done.owed), (0, 1));
    assert_eq!(owed_rules(&owed).unwrap(), ["/film.srt"]);
}

/// Work that ended with a part done as its place went away is no sign that the place is well.
#[test]
fn a_place_that_went_away_under_the_work_is_told_as_failing() {
    use idn_storage::{Scope, State, THIS_MACHINE};
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-health");
    std::fs::create_dir(d.join("dest")).unwrap();
    let storage = Storage::at(&d.join("state"));
    let remote = place(&d.join("dest")).remote().clone();
    let l = Location::new("Dest", remote, Scope::Machine(THIS_MACHINE.into()), "").unwrap();
    storage.locations().add(l.clone()).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let work = |gone: bool| {
        let lost = |_: &()| gone.then(|| told(Trouble::NotReached, "it went away"));
        with_place(&storage, &l, &stop, lost, |_, _| Ok(())).unwrap();
        storage.health(&l.id).state
    };
    assert_eq!(work(false), State::Ok);
    assert_eq!(work(true), State::Failing);
    assert_eq!(work(false), State::Ok);
}

/// A link in the restored folder that leads out of it is not written through: that file is
/// said to have failed, the others come, and what is put aside doesn't leave by one either.
#[cfg(unix)]
#[test]
fn a_restore_writes_through_no_link() {
    use std::os::unix::fs::symlink;
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-links");
    let (dest, target, other) = (d.join("dest"), d.join("media"), d.join("other"));
    put(&dest, "IDN/media/box/current/sub/a.txt", "theirs", JAN2);
    put(&dest, "IDN/media/box/current/b.txt", "fine", JAN2);
    put(&target, "mine.txt", "mine", JAN2);
    std::fs::create_dir_all(&other).unwrap();
    symlink(&other, target.join("sub")).unwrap();
    let run = |mode| {
        restore(
            &place(&dest),
            "IDN/media/box",
            &target,
            &Filter::default(),
            mode,
            None,
            &Plain::new(&target),
            &mut |_| Ok(()),
            &|| false,
            None,
        )
        .unwrap()
    };
    let done = run(Mode::Merge);
    assert_eq!((done.fetched, done.failed.len()), (1, 1), "{done:?}");
    assert!(done.failed[0].starts_with("sub/a.txt: "), "{done:?}");
    assert_eq!(read(&target, "b.txt").as_deref(), Some("fine"));
    assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
    // A link at the file's own place: said to be one, as it stands in the way of every run.
    symlink(other.join("none"), target.join("c.txt")).unwrap();
    put(&dest, "IDN/media/box/current/c.txt", "theirs", JAN2);
    let done = run(Mode::Merge);
    let said = done.failed.iter().find(|f| f.starts_with("c.txt: "));
    assert!(
        said.is_some_and(|f| f.contains("a link is at its place")),
        "{done:?}"
    );
    assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
    // The folder things are put aside in: a link too.
    symlink(&other, target.join(REPLACED_DIR)).unwrap();
    let done = run(Mode::Replace);
    assert_eq!(done.aside, 0, "{done:?}");
    assert_eq!(read(&target, "mine.txt").as_deref(), Some("mine"));
    assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
}

/// A place whose `a.txt` never ends, whatever its listing says.
struct Endless(FolderPlace);

impl Place for Endless {
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.0.reach(folder)
    }
    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        self.0.files(dir, each)
    }
    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        self.0.folders(dir)
    }
    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.0.size(path)
    }
    fn put(
        &self,
        _: &str,
        _: &Path,
        _: idn_rclone::place::PutAs<'_>,
        _: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        panic!("a restore writes nothing there")
    }
    fn rename(&self, _: &str, _: &str) -> io::Result<()> {
        panic!("a restore moves nothing there")
    }
    fn remove(&self, _: &str) -> io::Result<()> {
        panic!("a restore removes nothing there")
    }
    fn remove_all(&self, _: &str) -> io::Result<()> {
        panic!("a restore removes nothing there")
    }
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        if !path.ends_with("/a.txt") {
            return self.0.read(path, sink);
        }
        // (Ended here too, or a restore that goes on would never end.)
        for _ in 0..100_000 {
            sink(&[b'x'; 4096])?;
        }
        panic!("read on and on")
    }
    fn keeps_times(&self) -> bool {
        self.0.keeps_times()
    }
}

/// What a place sends beyond the size it listed isn't taken in: the fetch ends there and
/// leaves nothing. Where it listed none, the room here is asked for as it comes.
#[test]
fn a_file_without_end_is_given_up() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-endless");
    let dest = d.join("dest");
    put(&dest, "IDN/media/box/current/a.txt", "1", JAN2);
    let there = Endless(place(&dest));
    let target = d.join("media");
    let mut came = 0;
    let from = "IDN/media/box/current/a.txt";
    let to = target.join("a.txt");
    let e = fetch(&there, from, &target, &to, 1, JAN2, &mut |n| {
        came += n;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    assert_eq!(came, 0);
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);

    let mut beyond = Beyond::new(0);
    let asked = std::cell::Cell::new(0);
    let room = |_: u64| {
        asked.set(asked.get() + 1);
        if asked.get() < 3 {
            Ok(())
        } else {
            Err(io::Error::other("no room"))
        }
    };
    let mut here = 0;
    let e = loop {
        here += 1 << 20;
        if let Err(e) = beyond.came(here, &room) {
            break e;
        }
    };
    assert_eq!(e.kind(), io::ErrorKind::StorageFull);
    assert!(here <= 131 << 20, "{here}");

    // An index larger than one may be isn't held.
    let e = read_index(&there, from, 1 << 20, &mut |_| Ok(())).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
}

/// A file isn't fetched, nor tried again, once the disk it goes to went away: its folders
/// were made anew by their path, and it came whole onto the disk under the mount point.
#[test]
fn nothing_is_fetched_onto_what_lies_under_a_disk_that_went() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-disk-went");
    let (dest, target) = (d.join("dest"), d.join("target"));
    put(&dest, "copy/big/a.bin", "a file", JAN2);
    std::fs::create_dir_all(&target).unwrap();
    let to = target.join("big/a.bin");
    let fetch = |disk: &Disk<'_>| {
        fetch_patiently(
            &place(&dest),
            "copy",
            "copy/big/a.bin",
            disk,
            &to,
            6,
            JAN2,
            &mut |_, _| Ok(()),
            &|| false,
            OUTAGE,
        )
    };
    let got = fetch(&Disk::gone(&target));
    assert!(matches!(&got, Err(Miss::File(e)) if e.to_string().contains("went away")));
    assert!(!target.join("big").exists());
    assert!(fetch(&Disk::of(&target)).is_ok());
    assert_eq!(read(&target, "big/a.bin").as_deref(), Some("a file"));
}

/// A disk that goes while a file comes: the file isn't put in its place, isn't begun again
/// and leaves nothing behind. (Its part read as not found, so it was begun again: its folder
/// made by its path on the disk under the mount point, and the file fetched whole into it.)
#[test]
fn a_file_under_way_as_its_disk_goes_is_not_put_under_it() {
    let d = idn_common::testing::TempDir::new("idn-cloud-restore-disk-went-meanwhile");
    let (dest, target) = (d.join("dest"), d.join("target"));
    put(&dest, "copy/big/a.bin", "a file", JAN2);
    std::fs::create_dir_all(&target).unwrap();
    let to = target.join("big/a.bin");
    let asked = std::cell::Cell::new(0);
    // There as the file is begun, gone once it has come.
    let there = || {
        asked.set(asked.get() + 1);
        match asked.get() {
            1 => Ok(()),
            _ => Err(io::Error::other("the disk went away")),
        }
    };
    let got = super::work::fetch_while(
        &place(&dest),
        "copy/big/a.bin",
        &target,
        &to,
        6,
        JAN2,
        &mut |_| Ok(()),
        &there,
    );
    assert!(got.unwrap_err().to_string().contains("went away"));
    assert_eq!(asked.get(), 2, "not begun again");
    assert!(!to.exists());
    let left: Vec<_> = std::fs::read_dir(target.join("big"))
        .map(|l| l.map(|e| e.unwrap().file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
}
