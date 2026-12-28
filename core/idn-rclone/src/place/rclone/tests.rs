//! The place's tests, and what the files of them share.

use super::*;
use crate::testing::{Stand, rfc3339_east};
use idn_common::testing::TempDir;

mod writes;

fn put(root: &Path, path: &str, data: &[u8], modified: u64) {
    idn_common::testing::put_file(root, path, data, Some(modified));
}

fn remote(root: &Path) -> Remote {
    Remote::Folder {
        path: root.to_string_lossy().into_owned(),
        mount: None,
        create: false,
    }
}

/// 2030-01-02 00:00:00, in seconds.
const JAN2: u64 = 21_916 * 86_400;

/// A copy of a machine's media under `IDN/media/box`, with a run's `removed`.
fn a_copy(root: &Path) {
    for (path, data, modified) in [
        ("current/intro.mp4", &b"video bytes"[..], JAN2),
        ("current/songs/a.wav", b"sound", JAN2 + 60),
        ("removed/2030-01-03/030405/songs/a.wav", b"old", JAN2 - 60),
    ] {
        put(root, &format!("IDN/media/box/{path}"), data, modified);
    }
}

fn all_files(p: &RclonePlace, dir: &str) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    p.files(dir, &mut |e| {
        out.push(e);
        Ok(())
    })?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// The stand-in's times are read back as they were given.
#[test]
fn times_as_rclone_writes_them() {
    assert_eq!(rfc3339(&rfc3339_east(JAN2 + 7)), Some(JAN2 + 7));
}

#[test]
fn hashes_as_rclone_writes_them() {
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
    let l = json!([
        {"Path": "a.mp4", "Name": "a.mp4", "Size": 10, "IsDir": false,
            "Hashes": {"SHA-1": "AA"}},
        {"Path": "b.mp4", "Name": "b.mp4", "Size": 10, "IsDir": false,
            "Hashes": {"SHA-1": ""}},
        {"Path": "d", "Name": "d", "Size": -1, "IsDir": true}
    ]);
    let l = listed_sums(l.as_array().unwrap(), "sha1");
    assert_eq!(l.len(), 1);
    assert_eq!(l["a.mp4"], "aa");
}

#[test]
fn one_that_owns_its_rclone_and_the_room_it_tells() {
    let d = TempDir::new("place-rclone-shared");
    let root = d.join("remote");
    a_copy(&root);
    let open = |about: Option<Value>| -> Box<dyn Place> {
        let r = Arc::new(Stand {
            about,
            ..Stand::default()
        });
        let stop = Arc::new(AtomicBool::new(false));
        Box::new(RclonePlace::shared(r, &remote(&root), &d.join("tmp"), stop))
    };
    // Only what the remote says; what it leaves out isn't 0.
    let p = open(Some(json!({"total": 100, "used": 30, "trashed": 4})));
    p.reach("IDN").unwrap();
    assert_eq!(
        p.space().unwrap(),
        Some(Space {
            used: Some(30),
            free: None,
            total: Some(100),
        })
    );
    assert_eq!(open(Some(json!({}))).space().unwrap(), None);
    // (One that has no such question.)
    assert_eq!(open(None).space().unwrap(), None);
}

#[test]
fn files_and_folders_with_sizes_and_times() {
    let d = TempDir::new("place-rclone-list");
    let root = d.join("remote");
    a_copy(&root);
    let r = Stand::default();
    let stop = AtomicBool::new(false);
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    p.reach("IDN").unwrap();
    let files = all_files(&p, "IDN/media/box/current").unwrap();
    assert_eq!(
        files,
        [
            Entry {
                path: "intro.mp4".into(),
                size: 11,
                modified: JAN2
            },
            Entry {
                path: "songs/a.wav".into(),
                size: 5,
                modified: JAN2 + 60
            },
        ]
    );
    assert_eq!(
        all_files(&p, "/IDN/media/box/removed/").unwrap()[0].path,
        "2030-01-03/030405/songs/a.wav"
    );
    assert_eq!(p.folders("IDN/media/box").unwrap(), ["current", "removed"]);
    assert_eq!(p.folders("").unwrap(), ["IDN"]);
    // Not there: no files, no folders.
    assert!(all_files(&p, "IDN/media/other").unwrap().is_empty());
    assert!(p.folders("IDN/nowhere").unwrap().is_empty());
    // Not a path in the destination.
    assert!(p.folders("IDN/../x").is_err());
    assert!(p.keeps_times());
    // One file asked for.
    let at = |f: &str| p.size(&format!("IDN/media/box/current/{f}")).unwrap();
    assert_eq!(at("intro.mp4"), Some(11));
    assert_eq!((at("gone.mp4"), at("songs")), (None, None));
    // Each a job, looked at and its stats dropped.
    let calls = r.calls();
    assert!(
        calls
            .iter()
            .all(|(m, p)| m != "operations/list" || p["_async"] == true)
    );
    assert!(calls.iter().any(|(m, _)| m == "core/stats-delete"));
    let listed = calls
        .iter()
        .find(|(m, p)| m == "operations/list" && p["opt"]["recurse"] == true)
        .unwrap();
    assert_eq!(listed.1["opt"]["filesOnly"], true);
    assert!(listed.1["opt"].get("noModTime").is_none());
}

#[test]
fn a_file_read_whole_or_none() {
    let d = TempDir::new("place-rclone-read");
    let root = d.join("remote");
    a_copy(&root);
    let big: Vec<u8> = (0..CHUNK * 2 + 17).map(|i| (i % 251) as u8).collect();
    put(&root, "IDN/media/box/current/big.mov", &big, JAN2);
    let r = Stand::default();
    let stop = AtomicBool::new(false);
    let temp = d.join("tmp");
    let p = RclonePlace::new(&r, &remote(&root), &temp, &stop);
    let mut got = Vec::new();
    let n = p
        .read("IDN/media/box/current/songs/a.wav", &mut |b| {
            got.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
    assert_eq!((n, got.as_slice()), (Some(5), b"sound".as_slice()));
    let mut got = Vec::new();
    let mut pieces = 0;
    let n = p
        .read("IDN/media/box/current/big.mov", &mut |b| {
            pieces += 1;
            got.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
    assert_eq!(n, Some(big.len() as u64));
    assert!(got == big && pieces >= 3);
    // Not there.
    assert_eq!(
        p.read("IDN/media/box/current/gone.mp4", &mut |_| Ok(()))
            .unwrap(),
        None
    );
    assert!(p.read("IDN/../etc", &mut |_| Ok(())).is_err());
    // An error from the sink ends the read.
    let e = p
        .read("IDN/media/box/current/big.mov", &mut |_| {
            Err(io::Error::other("full"))
        })
        .unwrap_err();
    assert_eq!(e.to_string(), "full");
    // Nothing left in the temporary folder; nothing written in the remote.
    assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);
    for (m, p) in r.calls() {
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
}

#[test]
fn a_file_brought_here_is_written_once_where_it_goes() {
    let d = TempDir::new("place-rclone-into");
    let root = d.join("remote");
    a_copy(&root);
    let r = Stand::default();
    let stop = AtomicBool::new(false);
    let temp = d.join("tmp");
    let p = RclonePlace::new(&r, &remote(&root), &temp, &stop);
    // (The second folder's name holds what rclone writes otherwise: by the temporary
    // folder then.)
    for folder in ["here", "f\u{ff1a}r"] {
        let dir = d.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        let to = dir.join("intro.mp4.part");
        let mut came = 0;
        let n = p
            .read_into("IDN/media/box/current/intro.mp4", &to, &mut |n| {
                came += n;
                Ok(())
            })
            .unwrap();
        assert_eq!((n, came), (Some(11), 11));
        assert_eq!(std::fs::read(&to).unwrap(), b"video bytes");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(temp.exists(), folder != "here");
    }
    // Its caller ends it: the error given back, nothing left.
    let dir = d.join("here");
    let e = p
        .read_into(
            "IDN/media/box/current/intro.mp4",
            &dir.join("b.part"),
            &mut |_| Err(io::Error::other("enough")),
        )
        .unwrap_err();
    assert_eq!(e.to_string(), "enough");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    // One that isn't there; a file brought whole under its own name.
    let mut go_on = |_: u64, _: u64| true;
    assert!(!p.fetch("IDN/none", &dir.join("x"), &mut go_on).unwrap());
    assert!(
        p.fetch(
            "IDN/media/box/current/songs/a.wav",
            &dir.join("a.wav"),
            &mut go_on
        )
        .unwrap()
    );
    assert_eq!(std::fs::read(dir.join("a.wav")).unwrap(), b"sound");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
}

#[test]
fn a_stop_ends_a_job_and_a_read() {
    let d = TempDir::new("place-rclone-stop");
    let root = d.join("remote");
    a_copy(&root);
    // rclone's jobs never end.
    let r = Stand {
        hang: true,
        ..Default::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let temp = d.join("tmp");
    let s = stop.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        s.store(true, Ordering::Relaxed);
    });
    let began = Instant::now();
    let p = RclonePlace::new(&r, &remote(&root), &temp, &stop);
    let e = all_files(&p, "IDN").unwrap_err();
    assert_eq!(super::super::trouble(&e), Trouble::Stopped);
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert!(began.elapsed() < Duration::from_secs(2));
    assert!(r.methods().iter().any(|m| m == "job/stop"));
    t.join().unwrap();
    // Stopped already: nothing asked of rclone.
    let before = r.methods().len();
    let e = p
        .read("IDN/media/box/current/intro.mp4", &mut |_| Ok(()))
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    assert_eq!(r.methods().len(), before);
    // A stop between the pieces of a file read: the rest not given, the file here
    // removed.
    let big = vec![7u8; CHUNK * 3];
    put(&root, "IDN/media/box/current/big.mov", &big, JAN2);
    let r = Stand::default();
    let stop = AtomicBool::new(false);
    let p = RclonePlace::new(&r, &remote(&root), &temp, &stop);
    let mut pieces = 0;
    let e = p
        .read("IDN/media/box/current/big.mov", &mut |_| {
            pieces += 1;
            stop.store(true, Ordering::Relaxed);
            Ok(())
        })
        .unwrap_err();
    assert_eq!((e.kind(), pieces), (io::ErrorKind::Interrupted, 1));
    assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0);
}

#[test]
fn what_a_remote_can_do_is_as_rclone_says() {
    let d = TempDir::new("place-rclone-info");
    let root = d.join("remote");
    std::fs::create_dir_all(&root).unwrap();
    put(&d, "src/a", b"a", JAN2);
    let stop = AtomicBool::new(false);
    let r = Stand {
        info: Some(json!({"Precision": 3_153_600_000_000_000_000i64,
            "Features": {"Move": false, "Copy": false, "CaseInsensitive": true}})),
        ..Default::default()
    };
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    assert!(!p.keeps_times() && p.ignores_case());
    assert!(!p.renames_folders());
    // No moves: a new file goes to its own name at once.
    let mut go_on = |_: u64, _: u64| true;
    p.put("a", &d.join("src/a"), PutAs::default(), &mut go_on)
        .unwrap();
    assert!(!r.methods().iter().any(|m| m == "operations/movefile"));
    assert_eq!(std::fs::read(root.join("a")).unwrap(), b"a");
    let r = Stand {
        info: Some(json!({"Precision": 100, "Features": {"Move": true}})),
        ..Default::default()
    };
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    assert!(p.keeps_times() && !p.ignores_case() && p.moves());
    assert!(p.renames_folders() && !p.moves_whole_folders());
}

/// What the remote can do, not answered at first: asked again, and only an answer kept.
#[test]
fn a_failed_question_about_the_remote_is_asked_again() {
    use std::sync::atomic::AtomicUsize;
    let d = TempDir::new("place-rclone-info-again");
    let root = d.join("remote");
    std::fs::create_dir_all(&root).unwrap();
    let stop = AtomicBool::new(false);
    // The first `times` questions fail.
    let failing = |times: usize| {
        let asked = AtomicUsize::new(0);
        Stand {
            info: Some(json!({"Precision": 3_153_600_000_000_000_000i64,
                "Features": {"CaseInsensitive": true}})),
            fails: Some(Box::new(move |method: &str, _: &Value| {
                (method == "operations/fsinfo" && asked.fetch_add(1, Ordering::Relaxed) < times)
                    .then(|| "connection lost".into())
            })),
            ..Default::default()
        }
    };
    let asked = |r: &Stand| {
        let m = r.methods();
        m.iter().filter(|m| *m == "operations/fsinfo").count()
    };
    // Failed once: the answer is there all the same, and kept.
    let r = failing(1);
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    assert!(p.ignores_case() && !p.keeps_times());
    assert_eq!(asked(&r), 2);
    // Failed twice: the usual taken this time, the answer the next.
    let r = failing(2);
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    assert!(!p.ignores_case());
    assert!(p.ignores_case() && !p.keeps_times());
    assert_eq!(asked(&r), 3);
}

/// A connection that wasn't made, or broke, is told as such; a refusal is one also when
/// its text speaks of a connection.
#[test]
fn a_network_failure_is_told_as_the_place_not_reached() {
    let d = TempDir::new("place-rclone-unreached");
    let stop = AtomicBool::new(false);
    let kind = |text: &str| {
        let r = Stand {
            refuse: Some(text.to_owned()),
            ..Default::default()
        };
        let p = RclonePlace::new(&r, &remote(&d), &d.join("tmp"), &stop);
        crate::place::trouble(&p.folders("").unwrap_err())
    };
    for text in [
        "couldn't connect: dial tcp 10.0.0.9:445: connect: connection refused",
        "read tcp 10.0.0.2:5000->10.0.0.9:445: read: connection reset by peer",
        "dial tcp 10.0.0.9:445: i/o timeout",
        "dial tcp 10.0.0.9:445: connect: no route to host",
        "dial tcp: lookup nas.lan: no such host",
    ] {
        assert_eq!(kind(text), Trouble::NotReached, "{text}");
    }
    assert_eq!(kind("the disk is failing"), Trouble::Other);
    // What it can do isn't known: only the connection's failure is an error.
    let known = |text: &'static str| {
        let r = Stand {
            fails: Some(Box::new(move |method: &str, _: &Value| {
                (method == "operations/fsinfo").then(|| text.into())
            })),
            ..Default::default()
        };
        let p = RclonePlace::new(&r, &remote(&d), &d.join("tmp"), &stop);
        p.known()
    };
    assert!(known("dial tcp 10.0.0.9:445: i/o timeout").is_err());
    assert!(known("fsinfo isn't supported").is_ok());
}

/// What a program that was ended left half fetched goes once it is old; nothing else does.
#[test]
fn files_left_half_fetched_are_removed_once_old() {
    let d = TempDir::new("place-rclone-parts");
    let part = "idn-0123456789abcdef.part";
    for name in [part, "idn-notes.part", "song.part"] {
        put(&d, name, b"half", JAN2);
    }
    clear_parts(&d);
    // (Its own time is old, but it was written to just now.)
    #[cfg(unix)]
    assert!(d.join(part).exists());
    assert!(d.join("idn-notes.part").exists() && d.join("song.part").exists());
    clear_parts(&d.join("none"));
}

#[test]
fn the_hashes_a_remote_keeps_and_those_read_back() {
    let d = TempDir::new("place-rclone-sums");
    let root = d.join("remote");
    a_copy(&root);
    let stop = AtomicBool::new(false);
    let current = "IDN/media/box/current";
    // None kept cheaply.
    let mut r = Stand::default();
    r.unreadable.insert("songs/a.wav".into());
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    assert_eq!(p.kept_sums(current).unwrap(), None);
    let sums = p.read_sums(current, "sha256").unwrap().unwrap();
    let sha = idn_open_protocol::hash::sha256_hex(b"video bytes");
    assert_eq!(sums, [("intro.mp4".to_owned(), sha)].into());
    // Kept: asked for once.
    let mut r = Stand::default();
    r.kept.insert("intro.mp4".into(), "0a0b".into());
    let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
    for _ in 0..2 {
        let (kind, sums) = p.kept_sums(current).unwrap().unwrap();
        assert_eq!(kind, "md5");
        assert_eq!(sums, [("intro.mp4".to_owned(), "0a0b".to_owned())].into());
    }
    let asked = |m: &&String| *m == "operations/fsinfo";
    assert_eq!(r.methods().iter().filter(asked).count(), 1);
}

/// A file against what was sent: by the hash the remote keeps of it, worked out of the file
/// here too; by its size where it keeps none.
#[test]
fn a_file_is_checked_by_the_hash_the_remote_keeps() {
    let d = TempDir::new("place-rclone-check");
    let root = d.join("remote");
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("a/b"), b"abc").unwrap();
    let from = d.join("from");
    std::fs::write(&from, b"abc").unwrap();
    let sha256 = idn_open_protocol::hash::sha256_hex(b"abc");
    let stop = AtomicBool::new(false);
    let check = |kept: Option<&str>, path: &str, size: u64| {
        let mut r = Stand::default();
        if let Some(h) = kept {
            r.kept.insert("b".into(), h.into());
        }
        let p = RclonePlace::new(&r, &remote(&root), &d.join("tmp"), &stop);
        let sent = Sent {
            from: &from,
            size,
            sha256: &sha256,
        };
        p.check_kept(path, &sent, &mut |_| true).unwrap()
    };
    let md5 = "900150983cd24fb0d6963f7d28e17f72";
    assert_eq!(check(Some(md5), "a/b", 3), Found::Same("md5".into()));
    assert_eq!(
        check(Some(&md5.replace('9', "8")), "a/b", 3),
        Found::Differs
    );
    assert_eq!(check(Some(md5), "a/b", 4), Found::Differs);
    assert_eq!(check(Some(md5), "a/c", 3), Found::NotThere);
    assert_eq!(check(None, "a/b", 3), Found::SameSize);
    assert_eq!(as_a_rule("a [1]*.mp4"), "a \\[1\\]\\*.mp4");
}

/// A remote that never answers is told to be away within the time set for all the looks at it
/// together, and rclone told to stop looking.
#[test]
fn a_silent_remote_is_not_reached_within_the_time_set() {
    let d = TempDir::new("place-rclone-silent");
    let r = Stand {
        hang: true,
        ..Default::default()
    };
    let stop = AtomicBool::new(false);
    let p = RclonePlace::new(&r, &remote(&d.join("remote")), &d.join("tmp"), &stop)
        .reach_within(Duration::from_millis(300));
    let began = Instant::now();
    let e = p.reach("IDN").unwrap_err();
    assert_eq!(super::super::trouble(&e), Trouble::NotReached, "{e}");
    assert!(began.elapsed() < Duration::from_secs(20), "not a minute");
    let made = r.methods();
    assert_eq!(made.iter().filter(|m| *m == "operations/list").count(), 1);
    assert!(made.iter().any(|m| m == "job/stop"));
}

#[test]
fn errors_show_no_secret() {
    let d = TempDir::new("place-rclone-secret");
    let r = Stand {
        refuse: Some("couldn't connect: Forbidden for guest (verysecretpass)".into()),
        ..Default::default()
    };
    let smb = Remote::Smb {
        host: "nas".into(),
        port: 0,
        user: "guest".into(),
        pass: "verysecretpass".into(),
        domain: String::new(),
        share: "copies".into(),
        path: String::new(),
    };
    let stop = AtomicBool::new(false);
    let p = RclonePlace::new(&r, &smb, &d.join("tmp"), &stop);
    let e = p.reach("IDN").unwrap_err();
    assert_eq!(super::super::trouble(&e), Trouble::Refused);
    let e = e.to_string();
    assert!(
        e.contains("Forbidden") && !e.contains("verysecretpass"),
        "{e}"
    );
    // The top refused: the plan's folder asked too.
    let lists = |r: &Stand| {
        let m = r.methods();
        m.iter().filter(|m| *m == "operations/list").count()
    };
    assert_eq!(lists(&r), 2);
    let e = p.folders("IDN").unwrap_err().to_string();
    assert!(!e.contains("verysecretpass"), "{e}");
    // A top that is said to be a file: asked again, then what it may be.
    let r = Stand {
        refuse: Some("is a file not a directory".into()),
        ..Default::default()
    };
    let p = RclonePlace::new(&r, &smb, &d.join("tmp"), &stop);
    let e = p.reach("IDN").unwrap_err().to_string();
    assert!(e.contains("check the keys"), "{e}");
    assert_eq!(lists(&r), 2);
}
