use super::*;

#[test]
fn a_recordings_facts_from_its_files() {
    let lib = idn_common::testing::TempDir::new("lib-rec-facts");
    let dir = fake(&lib, "Sunday", 9600);
    let v = facts(&dir);
    assert_eq!(v["rate"], 48_000);
    assert_eq!(v["format"], "float32");
    // The longest track's length; the parts of a track counted together.
    assert_eq!(v["seconds"], 0.2);
    assert_eq!(v["tracks"][0]["files"], json!(["01 Vox.wav"]));
    assert_eq!(
        v["tracks"][1]["files"],
        json!(["02 Keys.wav", "02 Keys part 2.wav"])
    );
    assert_eq!(v["tracks"][1]["name"], "Keys");
    let wavs: u64 = ["01 Vox.wav", "02 Keys.wav", "02 Keys part 2.wav"]
        .iter()
        .map(|f| std::fs::metadata(dir.join(f)).unwrap().len())
        .sum();
    assert_eq!(
        v["tracks"][0]["bytes"].as_u64().unwrap() + v["tracks"][1]["bytes"].as_u64().unwrap(),
        wavs
    );
    assert_eq!(v["bytes"], stat(&dir).unwrap().0);
    assert_eq!(v["markers"].as_array().unwrap().len(), 2);
    assert_eq!(v["markers"][1]["kind"], "song");
    assert_eq!(v["marker_count"], 2);
    // The catalog's copy: the count without the list.
    let (size, mtime) = stat(&dir).unwrap();
    let l = listing(&dir, size, mtime);
    assert_eq!(l["marker_count"], 2);
    assert!(l.get("markers").is_none());
    assert_eq!(l["seconds"], v["seconds"]);
    assert_eq!(
        (&v["start"], &v["start_site_ns"], &v["desk"]),
        (
            &json!("2026-12-13 10:30:00"),
            &json!(1_234_567_890),
            &json!("Main desk")
        )
    );
    assert_eq!(v["growing"], false);
    // A header that doesn't say its length yet (being written): to the file's end.
    let mut b = std::fs::read(dir.join("01 Vox.wav")).unwrap();
    let at = b.len() - 9600 * 4 - 4;
    b[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&[0u8; 4800 * 4]);
    std::fs::write(dir.join("01 Vox.wav"), b).unwrap();
    assert_eq!(facts(&dir)["seconds"], 0.3);
    // 24-bit tracks.
    let mut b = idn_common::wav::header(idn_common::pcm::Pcm::I24, 1, 48_000, 6);
    b.extend_from_slice(&[0u8; 6]);
    let d2 = fake(&lib, "Pcm", 10);
    for f in ["01 Vox.wav", "02 Keys.wav", "02 Keys part 2.wav"] {
        std::fs::write(d2.join(f), &b).unwrap();
    }
    assert_eq!(facts(&d2)["format"], "pcm24");
}

#[test]
fn growing_while_locked_and_not_once_the_lock_is_stale() {
    let lib = idn_common::testing::TempDir::new("lib-rec-growing");
    let dir = fake(&lib, "Live", 480);
    assert!(!growing(&dir));
    mark_growing(&dir).unwrap();
    assert!(growing(&dir));
    assert_eq!(
        growing_excludes(&lib),
        vec!["/Recordings/Live/**".to_owned()]
    );
    // An old lock while the tracks are still written: growing.
    age(&dir, Duration::from_secs(120));
    std::fs::write(dir.join("01 Vox.wav"), b"more").unwrap();
    assert!(growing(&dir));
    // An old lock and nothing written for a minute: left by a desk that stopped.
    age(&dir, Duration::from_secs(120));
    assert!(!growing(&dir));
    assert!(growing_excludes(&lib).is_empty());
    mark_growing(&dir).unwrap();
    clear_growing(&dir).unwrap();
    clear_growing(&dir).unwrap();
    assert!(!growing(&dir));
    // A name with the filter's special characters matches only itself.
    let odd = fake(&lib, "Take [1] {a}", 48);
    mark_growing(&odd).unwrap();
    assert_eq!(
        growing_excludes(&lib),
        vec![r"/Recordings/Take \[1\] \{a\}/**".to_owned()]
    );
    // The folder of the recordings itself (a desk's own).
    assert_eq!(
        growing_in(&lib.join(FOLDER)),
        vec![r"/Take \[1\] \{a\}/**".to_owned()]
    );
}

/// A recording in one file: growing with its later parts while its mark is said again or
/// it is written, left out of the backup meanwhile; an old mark is taken away.
#[test]
fn a_file_grows_while_marked_and_not_once_the_mark_is_stale() {
    let lib = idn_common::testing::TempDir::new("lib-rec-file-growing");
    let dir = lib.join(FOLDER).join("Sunday");
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["cam.mp4", "cam-2.mp4", "cam-two.mp4", "other.mp4"] {
        std::fs::write(dir.join(f), b"video").unwrap();
    }
    let cam = dir.join("cam.mp4");
    assert!(!file_growing(&cam));
    mark_file_growing(&cam).unwrap();
    let growing_now = |f: &str| path_growing(&lib, &format!("Recordings/Sunday/{f}"));
    assert!(growing_now("cam.mp4") && growing_now("cam-2.mp4"));
    assert!(!growing_now("cam-two.mp4") && !growing_now("other.mp4"));
    assert_eq!(
        growing_excludes(&lib),
        [
            "/Recordings/Sunday/.cam.mp4.recording.lock",
            "/Recordings/Sunday/cam-[0-9]*.mp4",
            "/Recordings/Sunday/cam.mp4"
        ]
    );
    // An old mark while the file is still written: growing, and the mark stays.
    age(&dir, Duration::from_secs(120));
    std::fs::write(&cam, b"more video").unwrap();
    assert!(growing_now("cam.mp4"));
    assert!(finish_abandoned_in(&lib).is_empty());
    // Nothing for a minute: left by a recorder that stopped.
    age(&dir, Duration::from_secs(120));
    assert!(!growing_now("cam.mp4") && growing_excludes(&lib).is_empty());
    assert_eq!(finish_abandoned_in(&lib).len(), 1);
    assert!(!dir.join(".cam.mp4.recording.lock").exists());
    assert_eq!(std::fs::read(&cam).unwrap(), b"more video");
    assert!(finish_abandoned_in(&lib).is_empty());
    clear_file_growing(&cam).unwrap();
}

/// In the library such a file is an item that says so: not deleted, moved or given out
/// until it is whole, then an item like any other.
#[test]
fn a_file_being_written_is_left_alone_until_it_is_whole() {
    let lib = idn_common::testing::TempDir::new("lib-rec-file-item");
    let dir = lib.join(FOLDER);
    std::fs::create_dir_all(&dir).unwrap();
    let cam = dir.join("cam.mp4");
    std::fs::write(&cam, b"video").unwrap();
    mark_file_growing(&cam).unwrap();
    let s = crate::server::LibraryServer::open(&lib, "Lib").unwrap();
    s.rescan();
    let id = s.id_of("Recordings/cam.mp4").unwrap();
    let it = s.item(&id).unwrap();
    assert!(it.growing && it.sha256.is_none());
    assert_eq!(it.kind, "video");
    let c = s.catalog();
    assert_eq!(c.items.len(), 1, "its mark is no item");
    assert_eq!(crate::Catalog::from_json(&c.to_json()).unwrap(), c);
    let text: Value = serde_json::from_slice(&c.to_json_text()).unwrap();
    assert_eq!(text, c.to_json());
    assert_eq!(s.delete(&id, "test", None).unwrap_err(), GROWING);
    assert_eq!(s.move_item(&id, "Videos", None).unwrap_err(), GROWING);
    assert!(s.growing(&id) && s.path_of(&id).is_none());
    assert!(s.file(&format!("lib:{id}")).is_none());
    // Whole: told as a change, and like any other video.
    let (_, at, _) = s.changes(0, Duration::ZERO);
    clear_file_growing(&cam).unwrap();
    assert!(!s.growing(&id) && s.path_of(&id).is_some());
    s.rescan();
    let (changes, ..) = s.changes(at, Duration::ZERO);
    assert!(changes.iter().any(|c| c.id == id), "{changes:?}");
    assert!(!s.item(&id).unwrap().growing);
    let moved = s.move_item(&id, "Videos", None).unwrap();
    assert_eq!(moved.path, "Videos/cam.mp4");
    s.delete(&id, "test", None).unwrap();
}

/// The library's setting that leaves switchers' recordings out of its backup: in by
/// default, kept, and in what the backup reads.
#[test]
fn switchers_recordings_left_out_of_the_backup_when_set() {
    let lib = idn_common::testing::TempDir::new("lib-rec-backup-set");
    let s = crate::server::LibraryServer::open(&lib, "Lib").unwrap();
    let out = || {
        let text = crate::index::readable_index(&lib).unwrap();
        crate::index::switcher_recordings_left_out(&text)
    };
    assert_eq!(s.space()["backup_switcher_recordings"], true);
    assert!(s.backup_excludes().is_empty());
    s.set_backup_switcher_recordings(false).unwrap();
    assert_eq!(s.space()["backup_switcher_recordings"], false);
    assert_eq!(s.backup_excludes(), switcher_excludes());
    assert!(out());
    s.close().unwrap();
    let s = crate::server::LibraryServer::open(&lib, "Lib").unwrap();
    assert_eq!(s.space()["backup_switcher_recordings"], false);
    let set = json!({"op": "backup_switcher_recordings", "on": true});
    assert_eq!(s.local(&set).unwrap(), json!({"on": true}));
    assert!(!out());
    assert!(
        s.local(&json!({"op": "backup_switcher_recordings"}))
            .is_err()
    );
}

#[test]
fn files_inside_only() {
    let lib = idn_common::testing::TempDir::new("lib-rec-files");
    let dir = fake(&lib, "Sunday", 48);
    mark_growing(&dir).unwrap();
    std::fs::create_dir_all(dir.join("peaks")).unwrap();
    std::fs::write(dir.join("peaks/01.dat"), b"pk").unwrap();
    std::fs::write(dir.join(".hidden"), b"x").unwrap();
    std::fs::write(lib.join("secret.txt"), b"secret").unwrap();
    let names: Vec<String> = files(&dir).into_iter().map(|(f, _)| f).collect();
    assert_eq!(
        names,
        [
            "01 Vox.wav",
            "02 Keys part 2.wav",
            "02 Keys.wav",
            "markers.json",
            "peaks/01.dat",
            "session.json"
        ]
    );
    assert!(file_in(&dir, "01 Vox.wav").is_some());
    assert!(file_in(&dir, "peaks/01.dat").is_some());
    for bad in [
        "../../secret.txt",
        "peaks/../../../secret.txt",
        "/etc/passwd",
        "",
        ".hidden",
        LOCK,
        "peaks",
        "nothing.wav",
    ] {
        assert!(file_in(&dir, bad).is_none(), "{bad}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(lib.join("secret.txt"), dir.join("out.wav")).unwrap();
        std::os::unix::fs::symlink(dir.join("01 Vox.wav"), dir.join("in.wav")).unwrap();
        assert!(file_in(&dir, "out.wav").is_none());
        assert!(file_in(&dir, "in.wav").is_some());
        assert!(!files(&dir).iter().any(|(f, _)| f == "out.wav"));
    }
}

/// A recording in the library: one item of its own kind, the files in it none; its
/// facts read again when it changes; refused changes while it is being made; into the
/// trash and back as a whole folder; its files read by path, never one outside it.
#[test]
fn one_item_a_recording() {
    let base = idn_common::testing::TempDir::new("lib-rec-item");
    let lib = base.join("library");
    let dir = fake(&lib, "Sunday 12.13", 9600);
    // A `session.json` elsewhere is a file; a folder in Recordings without one is a
    // folder.
    std::fs::create_dir_all(lib.join("Other")).unwrap();
    std::fs::write(lib.join("Other/session.json"), b"{}").unwrap();
    std::fs::create_dir_all(lib.join("Recordings/Loose")).unwrap();
    std::fs::write(lib.join("Recordings/Loose/01 Bass.wav"), b"RIFF").unwrap();
    std::fs::write(base.join("secret.txt"), b"secret").unwrap();
    let s = crate::server::LibraryServer::open(&lib, "SERVER").unwrap();
    let c = s.catalog();
    let mut paths: Vec<&str> = c.items.iter().map(|i| i.path.as_str()).collect();
    paths.sort();
    assert_eq!(
        paths,
        [
            "Other/session.json",
            "Recordings/Loose/01 Bass.wav",
            "Recordings/Sunday 12.13"
        ]
    );
    assert!(c.folders.contains(&"Recordings/Loose".to_owned()));
    assert!(!c.folders.iter().any(|f| f.starts_with("Recordings/Sunday")));
    let it = c.items.iter().find(|i| i.kind == KIND).unwrap().clone();
    assert_eq!(
        (it.path.as_str(), it.folder.as_str(), it.title.as_str()),
        ("Recordings/Sunday 12.13", "Recordings", "Sunday 12.13")
    );
    assert_eq!((it.size, it.duration), (stat(&dir).unwrap().0, Some(0.2)));
    assert!(it.sha256.is_none());
    let r = it.recording.clone().unwrap();
    assert_eq!(
        (r["rate"].as_u64(), r["bytes"].as_u64()),
        (Some(48_000), Some(it.size))
    );
    assert_eq!(r["tracks"].as_array().unwrap().len(), 2);
    assert_eq!(r["growing"], false);
    assert_eq!(crate::Catalog::from_json(&c.to_json()).unwrap(), c);
    let text: Value = serde_json::from_slice(&c.to_json_text()).unwrap();
    assert_eq!(text, c.to_json());
    let id = it.id.clone();
    // Never hashed (a folder), never probed.
    assert!(!s.index.lock_ok().unhashed().iter().any(|(i, _)| *i == id));

    // A file more in it: the same item, its facts read again.
    std::fs::write(dir.join("03 Click.wav"), b"click").unwrap();
    let c = s.catalog();
    let it = c.item(&id).unwrap();
    assert_eq!(it.size, stat(&dir).unwrap().0);
    assert_eq!(
        it.recording.as_ref().unwrap()["bytes"].as_u64(),
        Some(it.size)
    );

    // While it is being made: not deleted or moved.
    mark_growing(&dir).unwrap();
    s.rescan();
    assert_eq!(s.item(&id).unwrap().recording.unwrap()["growing"], true);
    assert_eq!(s.delete(&id, "test", None).unwrap_err(), GROWING);
    assert_eq!(s.delete(&id, "test", Some(&id)).unwrap_err(), GROWING);
    assert_eq!(s.move_item(&id, "Recordings", None).unwrap_err(), GROWING);
    clear_growing(&dir).unwrap();
    // It stays in Recordings; nothing goes into its folder.
    assert!(
        s.move_item(&id, "Archive", None)
            .unwrap_err()
            .contains("stays in Recordings/")
    );
    assert_eq!(
        s.move_item(&id, "Recordings", None).unwrap().path,
        "Recordings/Sunday 12.13"
    );
    let other = s.id_of("Other/session.json").unwrap();
    for into in ["Recordings/Sunday 12.13", "Recordings/Sunday 12.13/sub"] {
        assert!(
            s.move_item(&other, into, None)
                .unwrap_err()
                .contains("inside a recording"),
            "{into}"
        );
    }

    // Its files by their path in it; nothing outside it, nor its lock.
    let v = s.recording(&id).unwrap();
    assert_eq!(v["path"], "Recordings/Sunday 12.13");
    assert_eq!(v["recording"]["tracks"][0]["name"], "Vox");
    let names: Vec<&str> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["file"].as_str())
        .collect();
    assert!(names.contains(&"01 Vox.wav") && names.contains(&"03 Click.wav"));
    assert!(s.recording(&other).is_err());
    let vox = dir.join("01 Vox.wav").canonicalize().unwrap();
    assert_eq!(s.recording_file(&id, "01 Vox.wav").unwrap(), vox);
    assert_eq!(s.file(&format!("lib:{id}/01 Vox.wav")), Some(vox));
    mark_growing(&dir).unwrap();
    for bad in [
        "../../secret.txt",
        "../Loose/01 Bass.wav",
        "/etc/passwd",
        "..",
        LOCK,
    ] {
        assert!(s.recording_file(&id, bad).is_err(), "{bad}");
        assert!(s.file(&format!("lib:{id}/{bad}")).is_none(), "{bad}");
    }
    clear_growing(&dir).unwrap();
    // The recording itself is no one file.
    assert!(s.file(&format!("lib:{id}")).is_none());

    // Into the trash as a whole folder, and back with its id.
    s.delete(&id, "test", None).unwrap();
    assert!(!dir.exists() && s.item(&id).is_none());
    assert!(
        !s.catalog()
            .items
            .iter()
            .any(|i| i.path.starts_with("Recordings/Sunday"))
    );
    let back = s.restore(&id).unwrap();
    assert_eq!(
        (back.path.as_str(), back.kind.as_str()),
        ("Recordings/Sunday 12.13", KIND)
    );
    assert!(dir.join(SESSION).is_file() && dir.join("01 Vox.wav").is_file());
    let c = s.catalog();
    assert_eq!(c.items.iter().filter(|i| i.kind == KIND).count(), 1);
    assert_eq!(
        c.item(&id).unwrap().recording.as_ref().unwrap()["seconds"],
        0.2
    );
    drop(s);
}

/// Only a mix version's file (or an edit list's) is put into a recording, whole, and
/// never one too big or outside it.
#[test]
fn only_mix_versions_and_edit_lists_are_put_into_a_recording() {
    let lib = idn_common::testing::TempDir::new("lib-rec-put");
    let dir = fake(&lib, "Sunday", 48);
    let longest = format!("mix.{}.jsonl", "a".repeat(MIX_NAME_MAX));
    for ok in [
        "mix.follow.jsonl",
        "mix.Evening_2-b.jsonl",
        "mix.x.jsonl",
        longest.as_str(),
    ] {
        assert!(mix_file(ok), "{ok}");
        put(&dir, ok, b"{\"at\": 0}\n").unwrap();
        assert_eq!(std::fs::read(dir.join(ok)).unwrap(), b"{\"at\": 0}\n");
    }
    let too_long = format!("mix.{}.jsonl", "a".repeat(MIX_NAME_MAX + 1));
    for bad in [
        "mix..jsonl",
        "mix.a.b.jsonl",
        "mix.a b.jsonl",
        "mix.a/b.jsonl",
        "mix.a\\b.jsonl",
        "sub/mix.a.jsonl",
        "../mix.a.jsonl",
        "mix.ä.jsonl",
        "mix.a.json",
        "mix.a.jsonl.bak",
        "Mix.a.jsonl",
        "moves.jsonl",
        "session.json",
        "01 Vox.wav",
        LOCK,
        "",
        too_long.as_str(),
    ] {
        assert!(!mix_file(bad), "{bad}");
        assert!(put(&dir, bad, b"x").is_err(), "{bad}");
    }
    // Nothing else was written, the recording's own files untouched.
    assert!(!dir.join("moves.jsonl").exists());
    assert!(std::fs::read(dir.join(SESSION)).unwrap().starts_with(b"{"));
    // Replaced whole; too big refused.
    put(&dir, "mix.follow.jsonl", b"second").unwrap();
    assert_eq!(
        std::fs::read(dir.join("mix.follow.jsonl")).unwrap(),
        b"second"
    );
    assert!(put_ok("mix.big.jsonl", PUT_MAX).is_ok());
    let e = put_ok("mix.big.jsonl", PUT_MAX + 1).unwrap_err();
    assert!(e.contains("more than"), "{e}");
    // Not into a folder that is no recording.
    let plain = lib.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    assert!(put(&plain, "mix.a.jsonl", b"x").is_err());
    // No temporary file left beside it, and the files list shows the version.
    let names: Vec<String> = files(&dir).into_iter().map(|(f, _)| f).collect();
    assert!(names.contains(&"mix.follow.jsonl".to_owned()));
    assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");
}

/// An edit list's file and its history's are put into a recording and taken out of
/// it as a mix version's are; its lock never is, and is never listed or read.
#[test]
fn edit_lists_are_put_and_taken_out_but_never_their_locks() {
    let lib = idn_common::testing::TempDir::new("lib-rec-edit");
    let dir = fake(&lib, "Sunday", 48);
    for ok in [
        "edit.cut.json",
        "edit.cut.undo.jsonl",
        "edit.Radio_2-b.json",
    ] {
        assert!(edit_file(ok) && desk_file(ok) && !edit_lock(ok), "{ok}");
        put(&dir, ok, b"{}").unwrap();
        assert_eq!(std::fs::read(dir.join(ok)).unwrap(), b"{}");
    }
    for bad in [
        "edit.cut.lock",
        "edit.cut.json.bak",
        "edit..json",
        "edit.a.b.json",
        "edit.cut.undo.json",
        "sub/edit.cut.json",
        "Edit.cut.json",
    ] {
        assert!(!edit_file(bad), "{bad}");
        assert!(put(&dir, bad, b"x").is_err(), "{bad}");
        assert!(take_out(&dir, bad).is_err(), "{bad}");
    }
    assert!(edit_lock("edit.cut.lock") && !desk_file("edit.cut.lock"));
    // A lock held there by a desk of the library's machine: not listed, not read, not
    // taken out.
    std::fs::write(dir.join("edit.cut.lock"), b"").unwrap();
    let names: Vec<String> = files(&dir).into_iter().map(|(f, _)| f).collect();
    assert!(names.contains(&"edit.cut.json".to_owned()));
    assert!(names.contains(&"edit.cut.undo.jsonl".to_owned()));
    assert!(!names.iter().any(|n| n.ends_with(".lock")), "{names:?}");
    assert!(file_in(&dir, "edit.cut.lock").is_none());
    assert!(file_in(&dir, "edit.cut.json").is_some());
    assert!(dir.join("edit.cut.lock").is_file());
    // Taken out: the list and its history, each once.
    assert_eq!(take_out(&dir, "edit.cut.json"), Ok(true));
    assert_eq!(take_out(&dir, "edit.cut.undo.jsonl"), Ok(true));
    assert_eq!(take_out(&dir, "edit.cut.json"), Ok(false));
    assert!(!dir.join("edit.cut.json").exists() && !dir.join("edit.cut.undo.jsonl").exists());
    assert!(dir.join("edit.Radio_2-b.json").is_file());
}

/// The sizes a WAV's header says: RIFF, the float `fact`'s sample count (none for
/// PCM), data.
fn said_sizes(path: &Path) -> (u32, Option<u32>, u32) {
    let b = std::fs::read(path).unwrap();
    let at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    if &b[38..42] == b"fact" {
        (at(4), Some(at(46)), at(54))
    } else {
        (at(4), None, at(40))
    }
}

/// A recording whose desk was killed: its mark stale, its tracks' headers behind what
/// the files hold (a part of a track too, and one never brought up to date). Each
/// header is put right to the file's size in whole frames, as the library's own
/// reader then reads it, and the mark removed. A fresh mark, a finished track with
/// marker chunks after its sound, a file that is no WAV, a copy being fetched, and a
/// recording with no mark are left as they are.
#[test]
fn a_killed_desks_recording_is_put_right() {
    let lib = idn_common::testing::TempDir::new("lib-rec-abandoned");
    let dir = fake(&lib, "Sunday", 9600);
    let append = |file: &str, bytes: usize| {
        let mut b = std::fs::read(dir.join(file)).unwrap();
        b.extend((0..bytes).map(|k| (k % 7) as u8));
        std::fs::write(dir.join(file), b).unwrap();
    };
    // 4800 frames written after the last header, and 2 bytes of a frame not whole.
    append("01 Vox.wav", 4800 * 4 + 2);
    append("02 Keys part 2.wav", 1200 * 4);
    // One never brought up to date: its data size still 0.
    let mut b = idn_common::wav::header(idn_common::pcm::Pcm::I24, 1, 48_000, 0);
    b.extend_from_slice(&[1u8; 300 * 3 + 1]);
    std::fs::write(dir.join("03 Click.wav"), &b).unwrap();
    let mut session: Value =
        serde_json::from_slice(&std::fs::read(dir.join(SESSION)).unwrap()).unwrap();
    session["tracks"]
        .as_array_mut()
        .unwrap()
        .push(json!({"channel": 3, "name": "Click", "input": 3, "file": "03 Click.wav"}));
    std::fs::write(dir.join(SESSION), session.to_string()).unwrap();
    let keys = std::fs::read(dir.join("02 Keys.wav")).unwrap();
    mark_growing(&dir).unwrap();
    // A fresh mark: being made, nothing touched.
    let before = std::fs::read(dir.join("01 Vox.wav")).unwrap();
    assert!(!finish_abandoned(&dir).unwrap());
    assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), before);
    assert!(dir.join(LOCK).is_file());
    // Nothing changed for a while: put right.
    age(&dir, Duration::from_secs(120));
    assert!(finish_abandoned(&dir).unwrap());
    assert!(!dir.join(LOCK).exists());
    let vox = dir.join("01 Vox.wav");
    assert_eq!(wav_head(&vox).unwrap().data, (9600 + 4800) * 4);
    assert_eq!(
        said_sizes(&vox),
        (50 + (9600 + 4800) * 4, Some(9600 + 4800), (9600 + 4800) * 4)
    );
    assert_eq!(std::fs::metadata(&vox).unwrap().len(), 58 + 14_400 * 4 + 2);
    assert_eq!(
        said_sizes(&dir.join("02 Keys part 2.wav")),
        (50 + 3600 * 4, Some(3600), 3600 * 4)
    );
    assert_eq!(said_sizes(&dir.join("03 Click.wav")), (36 + 900, None, 900));
    // The header agreed already: not rewritten.
    assert_eq!(std::fs::read(dir.join("02 Keys.wav")).unwrap(), keys);
    assert_eq!(facts(&dir)["seconds"], 0.3);
    // Done: nothing more to do.
    assert!(!finish_abandoned(&dir).unwrap());

    // A finished track with its markers after its sound, a file that is no WAV:
    // left as they are, the mark removed all the same.
    let done = fake(&lib, "Finished", 4800);
    let mut b = std::fs::read(done.join("01 Vox.wav")).unwrap();
    b.extend_from_slice(b"cue ");
    b.extend_from_slice(&4u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    std::fs::write(done.join("01 Vox.wav"), &b).unwrap();
    std::fs::write(done.join("02 Keys.wav"), b"not a sound file at all").unwrap();
    mark_growing(&done).unwrap();
    age(&done, Duration::from_secs(120));
    let found = finish_abandoned_in(&lib);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("Finished"), "{found:?}");
    assert_eq!(std::fs::read(done.join("01 Vox.wav")).unwrap(), b);
    assert_eq!(
        std::fs::read(done.join("02 Keys.wav")).unwrap(),
        b"not a sound file at all"
    );
    assert!(!done.join(LOCK).exists());

    // A copy being fetched (its mark says its whole length): never touched.
    let fetched = fake(&lib, "Fetched", 4800);
    append_to(&fetched.join("01 Vox.wav"), 400);
    let before = std::fs::read(fetched.join("01 Vox.wav")).unwrap();
    mark_fetching(&fetched, 1.0).unwrap();
    age(&fetched, Duration::from_secs(120));
    assert!(!finish_abandoned(&fetched).unwrap());
    assert!(finish_abandoned_in(&lib).is_empty());
    assert_eq!(std::fs::read(fetched.join("01 Vox.wav")).unwrap(), before);
    // No mark: nothing done.
    clear_growing(&fetched).unwrap();
    assert!(!finish_abandoned(&fetched).unwrap());
    assert_eq!(std::fs::read(fetched.join("01 Vox.wav")).unwrap(), before);
}

/// `bytes` bytes of sound added at the end of the file at `path`.
fn append_to(path: &Path, bytes: usize) {
    let mut b = std::fs::read(path).unwrap();
    b.resize(b.len() + bytes, 0);
    std::fs::write(path, b).unwrap();
}

#[test]
fn a_recordings_place() {
    assert!(item_path("Recordings/Sunday"));
    for not in [
        "Recordings",
        "Recordings/",
        "Recordings/Sunday/01 Vox.wav",
        "Sunday/Recordings/x",
        "RecordingsX/y",
    ] {
        assert!(!item_path(not), "{not}");
    }
}

/// What a listing reads of every WAV it may meet.
#[test]
fn the_heads_of_odd_wavs() {
    let d = idn_common::testing::TempDir::new("lib-rec-odd-wavs");
    let want = [
        ("as written", Some(("float32", 48_000, 4, 16))),
        ("not brought up to date", Some(("float32", 48_000, 4, 16))),
        ("no size known", Some(("float32", 48_000, 4, 16))),
        ("cut short", Some(("float32", 48_000, 4, 8))),
        ("header behind its sound", Some(("float32", 48_000, 4, 8))),
        ("markers after its sound", Some(("float32", 48_000, 4, 16))),
        ("chunks before its sound", Some(("pcm16", 44_100, 4, 8))),
        ("an extensible format", Some(("pcm24", 48_000, 3, 6))),
        ("sixty-four chunks first", None),
        ("its sound past 64 KB", Some(("pcm16", 48_000, 2, 4))),
        ("a long format", None),
        ("8-bit samples", None),
        ("no channels", Some(("pcm16", 48_000, 2, 4))),
        ("no rate", Some(("pcm16", 0, 2, 4))),
        ("a short format", None),
        ("sound before its format", None),
        ("no sound", None),
        ("cut in its format", None),
        ("cut in its head", None),
        ("an RF64", None),
    ];
    let files = idn_common::testing::odd_wavs();
    assert_eq!(files.len(), want.len());
    for ((name, bytes), (of, want)) in files.into_iter().zip(want) {
        assert_eq!(name, of);
        let path = d.join("x.wav");
        std::fs::write(&path, bytes).unwrap();
        let got = wav_head(&path).map(|h| (h.format, h.rate, h.frame, h.data));
        assert_eq!(got, want, "{name}");
    }
}

/// A track's parts: named after its first file, as far as they follow each other.
#[test]
fn a_tracks_parts() {
    let lib = idn_common::testing::TempDir::new("lib-rec-parts");
    let dir = fake(&lib, "Sunday", 48);
    let folder = RecordingFolder::new(&dir);
    std::fs::write(dir.join("02 Keys part 4.wav"), b"x").unwrap();
    assert_eq!(
        folder.parts("02 Keys.wav"),
        ["02 Keys.wav", "02 Keys part 2.wav"]
    );
    assert_eq!(part_name("01 a.b.WAV", 3), "01 a.b part 3.wav");
    assert_eq!(
        part_path(&dir.join("01 Vox.wav"), 2),
        dir.join("01 Vox part 2.wav")
    );
    let most = parts_where("x.wav", |_| true);
    assert_eq!(most.len(), PARTS_MAX as usize);
    assert_eq!(most.last().unwrap(), "x part 1000.wav");
}

/// A recording's tracks: by its manifest, only files of its folder; without one its WAVs
/// by name, a later part none of them; one that is no JSON an error.
#[test]
fn a_recordings_tracks() {
    let lib = idn_common::testing::TempDir::new("lib-rec-tracks");
    let dir = fake(&lib, "Sunday", 48);
    let folder = RecordingFolder::new(&dir);
    let of = |v: Vec<(usize, PathBuf)>| -> Vec<(usize, String)> {
        v.into_iter()
            .map(|(n, p)| (n, p.file_name().unwrap().to_string_lossy().into_owned()))
            .collect()
    };
    let session = json!({"id": "abcd1234", "rate": 48_000, "tracks": [
        {"channel": 7, "name": "Vox", "file": "01 Vox.wav"},
        {"name": "Out", "file": "../out.wav"},
        {"name": "Drive", "file": "C:out.wav"},
        {"name": "None"},
        {"name": "Keys", "file": "02 Keys.wav"},
    ]});
    std::fs::write(dir.join(SESSION), session.to_string()).unwrap();
    assert_eq!(
        of(folder.track_files().unwrap()),
        [(7, "01 Vox.wav".to_owned()), (2, "02 Keys.wav".to_owned())]
    );
    assert_eq!(folder.id().as_deref(), Some("abcd1234"));
    let m = folder.manifest().unwrap();
    assert_eq!((m.rate(), m.tracks().count()), (Some(48_000), 5));
    std::fs::write(dir.join(SESSION), b"{ no").unwrap();
    let e = folder.track_files().unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    std::fs::remove_file(dir.join(SESSION)).unwrap();
    // (A part whose first file isn't there is a track.)
    std::fs::write(dir.join("Bass part 2.WAV"), b"x").unwrap();
    assert_eq!(
        of(folder.track_files().unwrap()),
        [
            (1, "01 Vox.wav".to_owned()),
            (2, "02 Keys.wav".to_owned()),
            (3, "Bass part 2.WAV".to_owned())
        ]
    );
    assert!(folder.finished() && folder.id().is_none());
    mark_growing(&dir).unwrap();
    assert!(!folder.finished());
}

/// What counts as a change of a folder: with no depth its own files, else all in it that
/// deep.
#[cfg(unix)]
#[test]
fn a_folder_touched() {
    let d = idn_common::testing::TempDir::new("lib-rec-touched");
    let dir = d.join("Take");
    let deep = dir.join("a").join("b").join("c");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(dir.join("x.wav"), b"x").unwrap();
    let old = SystemTime::now() - Duration::from_secs(600);
    let set = |p: &Path| {
        std::fs::File::open(p).unwrap().set_modified(old).unwrap();
    };
    let within = Duration::from_secs(60);
    assert!(touched_within(&dir, within, 0));
    set(&dir.join("x.wav"));
    // (The folder's own time counts only with a depth.)
    assert!(!touched_within(&dir, within, 0));
    assert!(touched_within(&dir, within, 2));
    set(&dir);
    assert!(touched_within(&dir, within, 2));
    set(&dir.join("a"));
    set(&dir.join("a").join("b"));
    // (`c` is itself in the second folder down.)
    assert!(touched_within(&dir, within, 2));
    assert!(!touched_within(&dir, within, 1));
    set(&deep);
    assert!(!touched_within(&dir, within, 2));
    assert!(!touched_within(&d.join("nowhere"), within, 2));
}
