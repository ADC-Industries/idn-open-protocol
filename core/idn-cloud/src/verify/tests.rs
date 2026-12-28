use super::*;
use crate::Remote;
use crate::sources::unlisted;
use idn_rclone::FolderPlace;
use idn_rclone::place::{Entry, PutAs, RclonePlace};
use idn_rclone::testing::Stand;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn put(root: &Path, path: &str, data: &[u8]) {
    idn_common::testing::put_file(root, path, data, None);
}

fn sha(data: &[u8]) -> String {
    idn_open_protocol::hash::sha256_hex(data)
}

/// A library's copy (with its index) and the site's (without one) under `IDN`, and
/// the `sync` folder older versions wrote beside them.
fn two_copies(root: &Path) -> String {
    let lib = "IDN/library/Stage PC (3fa9c1)/current";
    put(root, &format!("{lib}/intro.mp4"), b"video bytes");
    put(root, &format!("{lib}/songs/a.wav"), b"sound");
    let index = json!({"items": [
        {"id": "0000000000000001", "path": "intro.mp4", "size": 11,
            "sha256": sha(b"video bytes")},
        {"id": "0000000000000002", "path": "songs/a.wav", "size": 5, "sha256": null},
        // Of another indexed folder, and one an older index marks as not on this
        // machine: not in the copy.
        {"id": "0000000000000003", "path": "@share/b.mp4", "size": 3, "sha256": null},
        {"id": "0000000000000004", "path": "far.mp4", "size": 3, "away": true}
    ]});
    put(
        root,
        &format!("{lib}/{READABLE_INDEX}"),
        index.to_string().as_bytes(),
    );
    put(
        root,
        "IDN/site/Site Manager (aaaaaa)/current/site-backup-x.idnsite",
        b"IDNBACKUP/1\n...",
    );
    put(root, "IDN/sync/set/about", b"{}");
    put(root, "IDN/library/Old PC (bbbbbb)/removed/x", b"x");
    lib.to_owned()
}

fn remote(root: &Path) -> Remote {
    Remote::Folder {
        path: root.to_string_lossy().into_owned(),
        mount: None,
        create: false,
    }
}

/// The copies under `IDN` in the folder `root` checked through the rclone `r` stands for,
/// files fetched by way of `temp`.
fn check(
    r: &Stand,
    root: &Path,
    temp: &Path,
    only: &Only,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Report {
    let place = RclonePlace::new(r, &remote(root), temp, stop);
    verify_place(&place, &Limiter::new(""), "IDN", only, stop, progress).unwrap_or_else(|e| {
        Report {
            error: format!("the location: {e}"),
            ..Default::default()
        }
    })
}

fn run(r: &Stand, d: &Path, only: &Only) -> Report {
    let stop = AtomicBool::new(false);
    let (root, temp) = (d.join("remote"), d.join("tmp"));
    check(r, &root, &temp, only, &stop, &mut |_, _, _| {})
}

#[test]
fn a_whole_copy_passes_against_its_index() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-whole");
    let root = d.join("remote");
    two_copies(&root);
    let fake = Stand::default();
    let temp = d.join("tmp");
    let mut seen = Vec::new();
    let stop = AtomicBool::new(false);
    let rep = check(
        &fake,
        &root,
        &temp,
        &Only::default(),
        &stop,
        &mut |n, of, f| seen.push((n, of, f.to_owned())),
    );
    assert!(rep.ok(), "{}", rep.to_json());
    // The library's and the site's; not `sync`, nor a folder with no `current`.
    assert_eq!(rep.copies.len(), 2);
    assert_eq!(seen.len(), 2);
    let lib = rep.copies.iter().find(|c| c.job == "library").unwrap();
    assert!(lib.index);
    assert_eq!(lib.machine, "Stage PC (3fa9c1)");
    assert_eq!(lib.folder, "IDN/library/Stage PC (3fa9c1)");
    assert_eq!((lib.files, lib.listed, lib.checked), (3, 2, 3));
    let site = rep.copies.iter().find(|c| c.job == "site").unwrap();
    assert!(!site.index);
    assert_eq!((site.files, site.checked), (1, 1));
    let j = rep.to_json();
    assert_eq!(j["ok"], true);
    assert_eq!(j["copies"], 2);
    assert_eq!(j["files"], 4);
    // Nothing written in the remote: only listed, read, and the index fetched here.
    for (m, p) in fake.calls() {
        assert!(
            matches!(
                m.as_str(),
                "operations/list"
                    | "operations/hashsum"
                    | "operations/fsinfo"
                    | "operations/copyfile"
                    | "job/status"
                    | "core/stats-delete"
            ),
            "{m}"
        );
        if m == "operations/copyfile" {
            assert_eq!(p["dstFs"], temp.to_string_lossy().as_ref());
            assert!(
                p["srcFs"]
                    .as_str()
                    .unwrap()
                    .starts_with(root.to_str().unwrap())
            );
        }
    }
    // Nothing left in the temporary folder.
    assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);
}

#[test]
fn missing_changed_and_unreadable_files_named() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-bad");
    let root = d.join("remote");
    let lib = two_copies(&root);
    // One the index lists gone, one of another size, one of other bytes.
    std::fs::remove_file(root.join(&lib).join("songs/a.wav")).unwrap();
    put(&root, &format!("{lib}/intro.mp4"), b"other bytes");
    put(&root, &format!("{lib}/notes.txt"), b"n");
    let index = json!({"items": [
        {"id": "0000000000000001", "path": "intro.mp4", "size": 11,
            "sha256": sha(b"video bytes")},
        {"id": "0000000000000002", "path": "songs/a.wav", "size": 5, "sha256": null},
        {"id": "0000000000000005", "path": "notes.txt", "size": 2, "sha256": null}
    ]});
    put(
        &root,
        &format!("{lib}/{READABLE_INDEX}"),
        index.to_string().as_bytes(),
    );
    let mut fake = Stand::default();
    fake.unreadable.insert("site-backup-x.idnsite".to_owned());
    let rep = run(&fake, &d, &Only::default());
    assert!(!rep.ok());
    let lib = rep.copies.iter().find(|c| c.job == "library").unwrap();
    assert_eq!(lib.missing, ["songs/a.wav"]);
    assert_eq!(lib.mismatched, ["intro.mp4", "notes.txt"]);
    assert!(lib.unreadable.is_empty());
    let site = rep.copies.iter().find(|c| c.job == "site").unwrap();
    assert_eq!(site.unreadable, ["site-backup-x.idnsite"]);
    assert_eq!(site.checked, 0);
    let j = rep.to_json();
    assert_eq!(
        (&j["missing"], &j["mismatched"], &j["unreadable"]),
        (&json!(1), &json!(2), &json!(1))
    );
    assert_eq!(j["failed"], 2);
    assert_eq!(j["results"][0]["missing_paths"], json!(["songs/a.wav"]));
}

/// A place that takes names in another case for one keeps a folder's as it was made: its
/// files aren't missing there. A file's own name in another case is.
#[test]
fn a_folder_named_in_another_case_is_the_same_where_the_place_says_so() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-case");
    let root = d.join("remote");
    let lib = root.join(two_copies(&root));
    std::fs::rename(lib.join("songs"), lib.join("Songs")).unwrap();
    let share = || Stand {
        info: Some(json!({"Precision": 100, "Features": {"CaseInsensitive": true}})),
        ..Default::default()
    };
    let missing = |r: &Stand| {
        let rep = run(r, &d, &Only::default());
        let lib = rep.copies.iter().find(|c| c.job == "library").unwrap();
        lib.missing.clone()
    };
    assert!(missing(&share()).is_empty());
    assert_eq!(missing(&Stand::default()), ["songs/a.wav"]);
    std::fs::rename(lib.join("intro.mp4"), lib.join("Intro.mp4")).unwrap();
    assert_eq!(missing(&share()), ["intro.mp4"]);
}

/// Of two items whose names differ only in their letters' case, one is in the copy of a
/// place that takes both for one: the other isn't copied, not missing nor changed.
#[test]
fn an_item_left_out_for_anothers_sake_is_told_as_not_copied() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-clash");
    let lib = d.join("remote/IDN/library/box/current");
    put(&lib, "A.txt", b"first");
    put(&lib, "songs/x", b"x");
    let item = |path: &str, body: &[u8]| json!({"id": path, "path": path, "size": body.len(), "sha256": sha(body)});
    let index = json!({"items": [
        item("songs/y", b"y"), item("a.txt", b"other"), item("A.txt", b"first"),
        item("Songs/x", b"x"),
    ]});
    put(&lib, READABLE_INDEX, index.to_string().as_bytes());
    let share = |ignores_case: bool| Stand {
        info: Some(json!({"Precision": 100, "Features": {"CaseInsensitive": ignores_case}})),
        ..Default::default()
    };
    let rep = run(&share(true), &d, &Only::default());
    let c = &rep.copies[0];
    assert!(rep.ok(), "{c:?}");
    assert_eq!(c.listed, 2);
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(
        c.not_copied,
        [pair("a.txt", "A.txt"), pair("songs/y", "Songs/")]
    );
    let j = rep.to_json();
    assert_eq!(j["not_copied"], 2);
    assert_eq!(
        j["results"][0]["not_copied_files"][0],
        json!({"path": "a.txt",
            "reason": "not copied: its name differs only in case from A.txt"})
    );
    // Where both can be, each is missing.
    let rep = run(&share(false), &d, &Only::default());
    assert_eq!(rep.copies[0].missing, ["Songs/x", "a.txt", "songs/y"]);
    assert!(rep.copies[0].not_copied.is_empty());
}

#[test]
fn an_index_that_cant_be_read_fails_its_copy() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-index");
    let root = d.join("remote");
    let lib = two_copies(&root);
    put(&root, &format!("{lib}/{READABLE_INDEX}"), b"{not json");
    let fake = Stand::default();
    let rep = run(
        &fake,
        &d,
        &Only {
            job: "library".into(),
            ..Default::default()
        },
    );
    assert_eq!(rep.copies.len(), 1);
    let c = &rep.copies[0];
    assert!(c.index && !c.ok());
    assert!(c.error.contains("index"), "{}", c.error);
    // Its files are still read back.
    assert_eq!(c.checked, 3);
    assert!(!rep.ok());
}

#[test]
fn only_the_copies_asked_for() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-only");
    let root = d.join("remote");
    two_copies(&root);
    put(&root, "IDN/library/Lobby (cc11dd)/current/a.mp4", b"a");
    let fake = Stand::default();
    let rep = run(
        &fake,
        &d,
        &Only {
            machine: "Lobby (cc11dd)".into(),
            ..Default::default()
        },
    );
    assert_eq!(rep.copies.len(), 1);
    assert_eq!(rep.copies[0].folder, "IDN/library/Lobby (cc11dd)");
    // None there: said, and a failure.
    let rep = run(
        &fake,
        &d,
        &Only {
            job: "recordings".into(),
            ..Default::default()
        },
    );
    assert!(rep.copies.is_empty() && !rep.ok());
    assert!(
        rep.error.contains("no copy found under IDN"),
        "{}",
        rep.error
    );
}

#[test]
fn a_check_ends_promptly_at_a_stop() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-stop");
    let root = d.join("remote");
    two_copies(&root);
    // rclone's jobs never end.
    let fake = Stand {
        hang: true,
        ..Default::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        s.store(true, Ordering::Relaxed);
    });
    let began = Instant::now();
    let rep = check(
        &fake,
        &root,
        &d.join("tmp"),
        &Only::default(),
        &stop,
        &mut |_, _, _| {},
    );
    assert!(began.elapsed() < Duration::from_secs(2));
    assert!(rep.stopped && !rep.ok());
    // The job under way told to stop.
    assert!(fake.methods().iter().any(|m| m == "job/stop"));
    t.join().unwrap();
}

#[test]
fn an_index_that_isnt_one_is_refused() {
    assert!(index_items(b"[]").is_err());
    assert!(index_items(b"nope").is_err());
}

#[test]
fn the_hashes_a_remote_keeps_are_compared_with_what_was_read() {
    let sums = |h: &str| Sums::from([("a.mp4".to_owned(), h.to_owned())]);
    let listed = BTreeMap::from([("a.mp4".to_owned(), 10)]);
    let of = |kept: Option<&Sums>| {
        let mut cc = CopyCheck::default();
        compare(&mut cc, &listed, None, &sums("bb"), kept);
        cc
    };
    // A file whose kept hash isn't what was read: mismatched.
    assert_eq!(of(Some(&sums("aa"))).mismatched, ["a.mp4"]);
    assert!(of(Some(&sums("BB"))).ok() && of(Some(&Sums::new())).ok() && of(None).ok());
    // Through rclone: of the copy without an index only.
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-kept");
    two_copies(&d.join("remote"));
    let mut fake = Stand::default();
    fake.kept
        .insert("site-backup-x.idnsite".into(), "aa".into());
    fake.kept.insert("intro.mp4".into(), "aa".into());
    let rep = run(&fake, &d, &Only::default());
    let site = rep.copies.iter().find(|c| c.job == "site").unwrap();
    assert_eq!(site.mismatched, ["site-backup-x.idnsite"]);
    assert!(rep.copies.iter().any(|c| c.job == "library" && c.ok()));
}

/// [`verify`] of the folder `root`: by this crate's own code, with no rclone.
fn run_own(d: &Path, root: &Path, only: &Only, stop: &Arc<AtomicBool>) -> Report {
    verify(
        &Storage::at(&d.join("state")),
        &unlisted(remote(root), ""),
        "IDN",
        only,
        stop,
        &mut |_, _, _| {},
    )
}

#[test]
fn a_folder_is_checked_without_rclone() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-own");
    let root = d.join("remote");
    let lib = two_copies(&root);
    // (A file a copy cut short left half written: no file of the copy. One whose own name
    // ends so is.)
    put(&root, &format!("{lib}/big.mov.0123abcd.partial"), b"ha");
    put(&root, &format!("{lib}/mix.partial"), b"mine");
    let stop = Arc::new(AtomicBool::new(false));
    let rep = run_own(&d, &root, &Only::default(), &stop);
    assert!(rep.ok(), "{}", rep.to_json());
    assert_eq!(rep.copies.len(), 2);
    let c = rep.copies.iter().find(|c| c.job == "library").unwrap();
    assert!(c.index);
    assert_eq!(c.folder, "IDN/library/Stage PC (3fa9c1)");
    assert_eq!((c.files, c.listed, c.checked), (4, 2, 4));
    let site = rep.copies.iter().find(|c| c.job == "site").unwrap();
    assert_eq!((site.index, site.files, site.checked), (false, 1, 1));
    // Only one job's, one machine's.
    let only = Only {
        job: "site".into(),
        machine: "Site Manager (aaaaaa)".into(),
    };
    assert_eq!(run_own(&d, &root, &only, &stop).copies.len(), 1);
    let only = Only {
        job: "site".into(),
        machine: "Other".into(),
    };
    let rep = run_own(&d, &root, &only, &stop);
    assert!(rep.error.contains("no copy found"), "{}", rep.error);
}

#[test]
fn a_folders_missing_and_changed_files_are_named_without_rclone() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-own-bad");
    let root = d.join("remote");
    let lib = two_copies(&root);
    std::fs::remove_file(root.join(&lib).join("songs/a.wav")).unwrap();
    // (The same size, other bytes: only the hash tells.)
    put(&root, &format!("{lib}/intro.mp4"), b"other bytes");
    let stop = Arc::new(AtomicBool::new(false));
    let rep = run_own(&d, &root, &Only::default(), &stop);
    assert!(!rep.ok());
    let c = rep.copies.iter().find(|c| c.job == "library").unwrap();
    assert_eq!(c.missing, ["songs/a.wav"]);
    assert_eq!(c.mismatched, ["intro.mp4"]);
    assert!(c.unreadable.is_empty());
    // An index that can't be read fails its copy; its files are still read back.
    put(&root, &format!("{lib}/{READABLE_INDEX}"), b"{not json");
    let rep = run_own(&d, &root, &Only::default(), &stop);
    let c = rep.copies.iter().find(|c| c.job == "library").unwrap();
    assert!(c.error.contains("index"), "{}", c.error);
    assert_eq!(c.checked, 2);
    // Stopped: nothing checked.
    stop.store(true, Ordering::Relaxed);
    let rep = run_own(&d, &root, &Only::default(), &stop);
    assert!(rep.stopped && rep.copies.is_empty());
    // A folder that isn't there: no copy found, nothing made.
    stop.store(false, Ordering::Relaxed);
    let rep = run_own(&d, &d.join("nowhere"), &Only::default(), &stop);
    assert!(!rep.ok() && !rep.error.is_empty(), "{}", rep.to_json());
    assert!(!d.join("nowhere").exists());
    // Set to be made at the first copy: no copy found, and still nothing made.
    let made = Remote::Folder {
        path: d.join("nowhere").to_string_lossy().into_owned(),
        mount: None,
        create: true,
    };
    let rep = verify(
        &Storage::at(&d.join("state")),
        &unlisted(made, ""),
        "IDN",
        &Only::default(),
        &stop,
        &mut |_, _, _| {},
    );
    assert!(rep.error.contains("no copy found"), "{}", rep.to_json());
    assert!(!d.join("nowhere").exists());
}

/// An archived item has no file in the copy: it isn't looked for there.
#[test]
fn an_archived_item_is_not_looked_for() {
    let index = serde_json::json!({"items": [
        {"path": "a.mp4", "size": 3, "archived": null},
        {"path": "old.mp4", "size": 9, "archived": {"at": 5, "key": "k/old.mp4"}},
        {"path": "Recordings/old", "kind": "recording", "archived": {"at": 5, "key": "k"}},
    ]});
    let items = index_items(index.to_string().as_bytes()).unwrap();
    let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
    assert_eq!(paths, ["a.mp4"]);
}

/// A recording kept in a library is a folder of files: each is looked for, the folder is
/// not taken for a file that is missing.
#[test]
fn a_recording_in_the_index_is_its_files() {
    let index = serde_json::json!({"items": [
        {"path": "songs/a.wav", "size": 3, "sha256": "AB"},
        {"path": "Recordings/sunday", "kind": "recording", "size": 0, "files": [
            {"file": "01 Ch 1.wav", "size": 10, "mtime": 1},
            {"file": "desk.json", "size": 2, "mtime": 1},
        ]},
        {"path": "Recordings/empty", "kind": "recording"},
        {"path": "@Other/x.wav", "size": 1},
    ]});
    let items = index_items(index.to_string().as_bytes()).unwrap();
    let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "songs/a.wav",
            "Recordings/sunday/01 Ch 1.wav",
            "Recordings/sunday/desk.json"
        ]
    );
    // All there (the recording's first file grown since the index was written): whole.
    let listed: BTreeMap<String, u64> = [
        ("songs/a.wav", 3),
        ("Recordings/sunday/01 Ch 1.wav", 99),
        ("Recordings/sunday/desk.json", 2),
    ]
    .into_iter()
    .map(|(p, n)| (p.to_owned(), n))
    .collect();
    let sums: Sums = listed
        .keys()
        .map(|p| (p.clone(), "ab".to_owned()))
        .collect();
    let mut cc = CopyCheck::default();
    compare(&mut cc, &listed, Some(&items), &sums, None);
    assert!(cc.missing.is_empty() && cc.mismatched.is_empty(), "{cc:?}");
    // One of its files gone from the copy: named.
    let mut fewer = listed.clone();
    fewer.remove("Recordings/sunday/desk.json");
    let mut cc = CopyCheck::default();
    compare(&mut cc, &fewer, Some(&items), &sums, None);
    assert_eq!(cc.missing, ["Recordings/sunday/desk.json"]);
    // Its sound cut short: named. Its other files change size as they are written again.
    let mut short = listed.clone();
    short.insert("Recordings/sunday/01 Ch 1.wav".into(), 9);
    short.insert("Recordings/sunday/desk.json".into(), 1);
    let mut cc = CopyCheck::default();
    compare(&mut cc, &short, Some(&items), &sums, None);
    assert_eq!(cc.mismatched, ["Recordings/sunday/01 Ch 1.wav"]);
    assert!(!cc.ok());
}

/// A place that notes a file's SHA-256 with it, as an S3 store: a folder, and what is noted
/// by the files' paths. The file at `during.0` is put again, as `during.1` with that noted,
/// once it is read.
struct Noting {
    folder: FolderPlace,
    noted: std::sync::Mutex<BTreeMap<String, String>>,
    during: Option<(&'static str, &'static str)>,
}

impl Place for Noting {
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.folder.reach(folder)
    }
    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        self.folder.files(dir, each)
    }
    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        self.folder.folders(dir)
    }
    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.folder.size(path)
    }
    fn put(
        &self,
        _: &str,
        _: &Path,
        _: PutAs<'_>,
        _: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        panic!("a check writes nothing there")
    }
    fn rename(&self, _: &str, _: &str) -> io::Result<()> {
        panic!("a check moves nothing there")
    }
    fn remove(&self, _: &str) -> io::Result<()> {
        panic!("a check removes nothing there")
    }
    fn remove_all(&self, _: &str) -> io::Result<()> {
        panic!("a check removes nothing there")
    }
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let read = self.folder.read(path, sink);
        if let Some((_, body)) = self.during.filter(|(p, _)| *p == path) {
            let mut noted = self.noted.lock().unwrap();
            noted.insert(path.to_owned(), sha(body.as_bytes()));
        }
        read
    }
    fn keeps_times(&self) -> bool {
        false
    }
    fn kept_sha256(&self, path: &str) -> io::Result<Option<String>> {
        Ok(self.noted.lock().unwrap().get(path).cloned())
    }
    fn notes_sums(&self) -> bool {
        true
    }
}

/// In a store that notes each file's SHA-256 when it is put, a file whose bytes are others
/// now fails the check at the same size, with no index to tell it by, and so does one with
/// none noted. One put again while it was read isn't judged.
#[test]
fn a_stores_files_are_compared_with_what_was_noted_when_they_were_put() {
    const DESK: &str = "IDN/recordings-desk/box/current";
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-noted");
    let root = d.join("remote");
    let mut noted = BTreeMap::new();
    for name in ["a.wav", "b.wav", "c.wav"] {
        let at = format!("{DESK}/{name}");
        put(&root, &at, name.as_bytes());
        noted.insert(at, sha(name.as_bytes()));
    }
    let run = |noted: &BTreeMap<String, String>, during| {
        let place = Noting {
            folder: FolderPlace::new(&remote(&root)).unwrap(),
            noted: std::sync::Mutex::new(noted.clone()),
            during,
        };
        let stop = AtomicBool::new(false);
        let limit = Limiter::new("");
        verify_place(
            &place,
            &limit,
            "IDN",
            &Only::default(),
            &stop,
            &mut |_, _, _| {},
        )
        .unwrap()
    };
    let rep = run(&noted, None);
    assert!(rep.ok(), "{}", rep.to_json());
    assert_eq!(rep.copies[0].checked, 3);
    // The same size, other bytes; and one with nothing noted.
    put(&root, &format!("{DESK}/b.wav"), b"B.wav");
    noted.remove(&format!("{DESK}/c.wav"));
    let rep = run(&noted, None);
    let c = &rep.copies[0];
    assert_eq!(c.mismatched, ["b.wav"]);
    assert_eq!(c.unnoted, ["c.wav"]);
    assert!(!rep.ok() && c.missing.is_empty() && c.unreadable.is_empty());
    let j = rep.to_json();
    assert_eq!((&j["mismatched"], &j["unnoted"]), (&json!(1), &json!(1)));
    assert_eq!(j["results"][0]["unnoted_paths"], json!(["c.wav"]));
    // Put again by a copy while it was read.
    let during = Some(("IDN/recordings-desk/box/current/b.wav", "newer"));
    assert!(run(&noted, during).copies[0].mismatched.is_empty());
}

/// A place that goes away while files are read back ends that: what wasn't read is neither
/// read nor unreadable. A file that a copy replaced meanwhile isn't unreadable either.
#[test]
fn a_place_that_goes_away_is_no_unreadable_file() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-away");
    let root = d.join("remote");
    for (name, body) in [("a", "one"), ("b", "two"), ("c", "three")] {
        put(&root, &format!("IDN/x/box/current/{name}"), body.as_bytes());
    }
    let listed: BTreeMap<String, u64> = [("a", 3), ("b", 3), ("c", 5)]
        .map(|(p, n)| (p.to_owned(), n))
        .into();
    let place = idn_rclone::FolderPlace::new(&remote(&root)).unwrap();
    let stop = AtomicBool::new(false);
    let back = |during: &dyn Fn()| {
        let paced = |_: usize| {
            during();
            Ok(())
        };
        let most = Duration::from_millis(50);
        let heard = Cell::new(Instant::now());
        read_back(&place, "IDN/x/box", &listed, &paced, &heard, &stop, most)
            .map_err(|_| "stopped")
            .unwrap()
    };
    let replaced = back(&|| put(&root, "IDN/x/box/current/b", b"newer"));
    assert_eq!(replaced.sums.keys().collect::<Vec<_>>(), ["a", "c"]);
    assert!(replaced.changed.contains("b") && replaced.unread.is_empty());
    assert!(replaced.gone.is_none());
    put(&root, "IDN/x/box/current/b", b"two");
    let away = back(&|| {
        let _ = std::fs::rename(&root, d.join("away"));
    });
    assert_eq!(away.sums.keys().collect::<Vec<_>>(), ["a"]);
    assert!(away.gone.is_some());
    assert!(away.unread.is_empty() && away.changed.is_empty());
}

/// A place over a network that went silent: each request takes as long as it may, and then
/// fails.
struct Silent(std::sync::Mutex<Duration>);

impl Silent {
    fn wait<T>(&self) -> io::Result<T> {
        let most = *self.0.lock().unwrap();
        std::thread::sleep(most);
        Err(io::ErrorKind::TimedOut.into())
    }
}

impl Place for Silent {
    fn set_patience(&self, most: Duration) {
        *self.0.lock().unwrap() = most;
    }
    fn reach(&self, _: &str) -> io::Result<()> {
        self.wait()
    }
    fn files(
        &self,
        _: &str,
        _: &mut dyn FnMut(idn_rclone::place::Entry) -> io::Result<()>,
    ) -> io::Result<()> {
        self.wait()
    }
    fn folders(&self, _: &str) -> io::Result<Vec<String>> {
        self.wait()
    }
    fn size(&self, _: &str) -> io::Result<Option<u64>> {
        self.wait()
    }
    fn put(
        &self,
        _: &str,
        _: &Path,
        _: idn_rclone::place::PutAs<'_>,
        _: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        panic!("a check writes nothing")
    }
    fn rename(&self, _: &str, _: &str) -> io::Result<()> {
        panic!("a check moves nothing")
    }
    fn remove(&self, _: &str) -> io::Result<()> {
        panic!("a check removes nothing")
    }
    fn remove_all(&self, _: &str) -> io::Result<()> {
        panic!("a check removes nothing")
    }
    fn read(&self, _: &str, _: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<Option<u64>> {
        self.wait()
    }
    fn keeps_times(&self) -> bool {
        false
    }
}

/// The wait for a place that went silent is one: what the read waited for its answer counts,
/// and no look at the place waits past the end.
#[test]
fn a_silent_place_is_waited_for_once() {
    let place = Silent(std::sync::Mutex::new(Duration::from_millis(400)));
    let listed = BTreeMap::from([("a".to_owned(), 3)]);
    let most = Duration::from_secs(1);
    let began = Instant::now();
    let heard = Cell::new(began);
    let stop = AtomicBool::new(false);
    let back = read_back(
        &place,
        "IDN/x/box",
        &listed,
        &|_| Ok(()),
        &heard,
        &stop,
        most,
    )
    .unwrap();
    assert!(back.gone.is_some() && back.unread.is_empty());
    let took = began.elapsed();
    assert!(took >= most, "given up early: {took:?}");
    // (The read's time and a whole wait after it would be 1.4 s, a look's more on top.)
    assert!(took < Duration::from_millis(1_350), "{took:?}");
}
