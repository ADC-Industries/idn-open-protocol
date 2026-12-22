use super::*;
use idn_common::sync::LockOk as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// A remote that is a folder here, answering rclone's calls as rclone would: jobs
/// end at once (or never, `hang`), files named in `unreadable` can't be read back.
/// Every call is kept.
#[derive(Default)]
struct FakeRemote {
    root: PathBuf,
    hang: bool,
    unreadable: BTreeSet<String>,
    jobs: Mutex<BTreeMap<u64, Value>>,
    calls: Mutex<Vec<(String, Value)>>,
}

impl FakeRemote {
    fn new(root: &Path) -> FakeRemote {
        FakeRemote {
            root: root.to_owned(),
            ..Default::default()
        }
    }

    fn methods(&self) -> Vec<String> {
        self.calls
            .lock_ok()
            .iter()
            .map(|(m, _)| m.clone())
            .collect()
    }

    /// The files (or folders) under `dir`, as paths from it.
    fn walk(dir: &Path, prefix: &str, recurse: bool, out: &mut Vec<(String, PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            out.push((path.clone(), e.path()));
            if recurse && e.path().is_dir() {
                FakeRemote::walk(&e.path(), &path, true, out);
            }
        }
    }

    fn run(&self, method: &str, p: &Value) -> Result<Value, String> {
        match method {
            "operations/list" => {
                let dir = PathBuf::from(p["fs"].as_str().unwrap_or(""));
                if !dir.is_dir() {
                    return Err("directory not found".into());
                }
                let mut all = Vec::new();
                FakeRemote::walk(&dir, "", p["opt"]["recurse"] == true, &mut all);
                let list: Vec<Value> = all
                    .into_iter()
                    .filter(|(_, f)| {
                        !(p["opt"]["dirsOnly"] == true && !f.is_dir())
                            && !(p["opt"]["filesOnly"] == true && f.is_dir())
                    })
                    .map(|(path, f)| {
                        let size = if f.is_dir() {
                            -1
                        } else {
                            std::fs::metadata(&f).unwrap().len() as i64
                        };
                        let name = f.file_name().unwrap().to_string_lossy().into_owned();
                        json!({"Path": path, "Name": name, "Size": size,
                                "IsDir": f.is_dir()})
                    })
                    .collect();
                Ok(json!({ "list": list }))
            }
            "operations/hashsum" => {
                assert_eq!(p["download"], true);
                let dir = PathBuf::from(p["fs"].as_str().unwrap_or(""));
                let mut all = Vec::new();
                FakeRemote::walk(&dir, "", true, &mut all);
                let lines: Vec<String> = all
                    .into_iter()
                    .filter(|(_, f)| f.is_file())
                    .map(|(path, f)| {
                        if self.unreadable.contains(&path) {
                            format!("{:>64}  {path}", "ERROR")
                        } else {
                            format!("{}  {path}", crate::sha256_file(&f).unwrap())
                        }
                    })
                    .collect();
                Ok(json!({"hashType": p["hashType"], "hashsum": lines}))
            }
            "operations/copyfile" => {
                let from =
                    Path::new(p["srcFs"].as_str().unwrap()).join(p["srcRemote"].as_str().unwrap());
                let to =
                    Path::new(p["dstFs"].as_str().unwrap()).join(p["dstRemote"].as_str().unwrap());
                std::fs::copy(&from, &to)
                    .map(|_| json!({}))
                    .map_err(|_| "object not found".into())
            }
            other => Err(format!("not a call the check makes: {other}")),
        }
    }
}

impl Calls for FakeRemote {
    fn call(&self, method: &str, params: &Value) -> io::Result<Value> {
        self.calls
            .lock_ok()
            .push((method.to_owned(), params.clone()));
        match method {
            "operations/fsinfo" => Ok(json!({"Hashes": ["md5", "sha1", "sha256"],
                    "Features": {"SlowHash": true}})),
            "job/status" => {
                let id = params["jobid"].as_u64().unwrap();
                Ok(self
                    .jobs
                    .lock_ok()
                    .get(&id)
                    .cloned()
                    .unwrap_or(json!({"finished": false})))
            }
            "job/stop" | "core/stats-delete" => Ok(json!({})),
            _ if params["_async"] == true => {
                let mut jobs = self.jobs.lock_ok();
                let id = jobs.len() as u64 + 1;
                let status = if self.hang {
                    json!({"finished": false})
                } else {
                    match self.run(method, params) {
                        Ok(out) => json!({"finished": true, "success": true, "output": out}),
                        Err(e) => json!({"finished": true, "success": false, "error": e}),
                    }
                };
                jobs.insert(id, status);
                Ok(json!({ "jobid": id }))
            }
            _ => Err(io::Error::other(format!("{method} called without _async"))),
        }
    }
}

fn put(root: &Path, path: &str, data: &[u8]) {
    let p = root.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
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

fn run(fake: &FakeRemote, temp: &Path, only: &Only) -> Report {
    let stop = AtomicBool::new(false);
    verify_with(
        fake,
        &remote(&fake.root),
        "IDN",
        only,
        temp,
        &stop,
        &mut |_, _, _| {},
    )
}

#[test]
fn a_whole_copy_passes_against_its_index() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-whole");
    let root = d.join("remote");
    two_copies(&root);
    let fake = FakeRemote::new(&root);
    let temp = d.join("tmp");
    let mut seen = Vec::new();
    let stop = AtomicBool::new(false);
    let rep = verify_with(
        &fake,
        &remote(&root),
        "IDN",
        &Only::default(),
        &temp,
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
    for (m, p) in fake.calls.lock_ok().iter() {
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
    // The temporary folder gone.
    assert!(!temp.exists());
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
    let mut fake = FakeRemote::new(&root);
    fake.unreadable.insert("site-backup-x.idnsite".to_owned());
    let rep = run(&fake, &d.join("tmp"), &Only::default());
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

#[test]
fn an_index_that_cant_be_read_fails_its_copy() {
    let d = idn_common::testing::TempDir::new("idn-cloud-verify-index");
    let root = d.join("remote");
    let lib = two_copies(&root);
    put(&root, &format!("{lib}/{READABLE_INDEX}"), b"{not json");
    let fake = FakeRemote::new(&root);
    let rep = run(
        &fake,
        &d.join("tmp"),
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
    let fake = FakeRemote::new(&root);
    let rep = run(
        &fake,
        &d.join("tmp"),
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
        &d.join("tmp"),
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
    let mut fake = FakeRemote::new(&root);
    // rclone's jobs never end.
    fake.hang = true;
    let fake = Arc::new(fake);
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        s.store(true, Ordering::Relaxed);
    });
    let began = Instant::now();
    let temp = d.join("tmp");
    let rep = verify_with(
        fake.as_ref(),
        &remote(&root),
        "IDN",
        &Only::default(),
        &temp,
        &stop,
        &mut |_, _, _| {},
    );
    assert!(began.elapsed() < Duration::from_secs(2));
    assert!(rep.stopped && !rep.ok());
    // The job under way told to stop.
    assert!(fake.methods().iter().any(|m| m == "job/stop"));
    t.join().unwrap();
    assert!(!temp.exists());
}

#[test]
fn rclones_answers_read() {
    let v = json!({"hashType": "sha256", "hashsum": [
        "ab12  a.mp4",
        "                                                           ERROR  b.mp4",
        "UNSUPPORTED  c.mp4",
        "cd34  songs/two  spaces.wav"
    ]});
    let h = hashsums(&v);
    assert_eq!(h.len(), 2);
    assert_eq!(h["a.mp4"], "ab12");
    assert_eq!(h["songs/two  spaces.wav"], "cd34");
    let l = json!({"list": [
        {"Path": "a.mp4", "Name": "a.mp4", "Size": 10, "IsDir": false,
            "Hashes": {"MD5": "aa"}},
        {"Path": "d", "Name": "d", "Size": -1, "IsDir": true}
    ]});
    let got = listing(&l, Some("md5"));
    assert_eq!(got.len(), 1);
    assert_eq!(
        got["a.mp4"],
        Listed {
            size: 10,
            hash: Some("aa".into())
        }
    );
    assert!(index_items(b"[]").is_err());
    assert!(index_items(b"nope").is_err());
    // A file whose kept hash isn't what was read: mismatched.
    let mut cc = CopyCheck::default();
    let sums: BTreeMap<String, String> = [("a.mp4".to_owned(), "bb".to_owned())].into();
    compare(&mut cc, &got, None, &sums, true);
    assert_eq!(cc.mismatched, ["a.mp4"]);
    let mut cc = CopyCheck::default();
    compare(&mut cc, &got, None, &sums, false);
    assert!(cc.ok());
}

/// [`verify`] of the folder `root`: by this crate's own code, with no rclone.
fn run_own(d: &Path, root: &Path, only: &Only, stop: &AtomicBool) -> Report {
    verify(
        &d.join("work"),
        &remote(root),
        "IDN",
        "",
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
    // (A file a copy cut short left half written: no file of the copy.)
    put(&root, &format!("{lib}/big.mov.partial"), b"ha");
    let stop = AtomicBool::new(false);
    let rep = run_own(&d, &root, &Only::default(), &stop);
    assert!(rep.ok(), "{}", rep.to_json());
    assert_eq!(rep.copies.len(), 2);
    let c = rep.copies.iter().find(|c| c.job == "library").unwrap();
    assert!(c.index);
    assert_eq!(c.folder, "IDN/library/Stage PC (3fa9c1)");
    assert_eq!((c.files, c.listed, c.checked), (3, 2, 3));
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
    let stop = AtomicBool::new(false);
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
        &d.join("work"),
        &made,
        "IDN",
        "",
        &Only::default(),
        &stop,
        &mut |_, _, _| {},
    );
    assert!(rep.error.contains("no copy found"), "{}", rep.to_json());
    assert!(!d.join("nowhere").exists());
}
