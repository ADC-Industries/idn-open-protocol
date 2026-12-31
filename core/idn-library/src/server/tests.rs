use super::*;
use idn_common::code::LIBRARY_FOLDER_AWAY;

/// A file moved out of the library by hand and back: `removed`, then the same id
/// `added` again, on the feed.
#[test]
fn a_file_moved_away_and_back_is_told_on_the_feed() {
    let base = idn_common::testing::TempDir::new("lib-away-back");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/clip.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let id = s.id_of("sub/clip.mp4").unwrap();
    let (_, at, _) = s.changes(0, Duration::ZERO);
    std::fs::rename(dir.join("sub/clip.mp4"), base.join("clip.mp4")).unwrap();
    s.rescan();
    let (c, at2, missed) = s.changes(at, Duration::ZERO);
    // (The background's reading of the file's details may tell `changed` too.)
    let told = |c: &[index::Change]| -> Vec<_> {
        c.iter()
            .filter(|c| c.kind != "changed")
            .map(|c| (c.kind, c.id.clone()))
            .collect()
    };
    let kinds = told(&c);
    assert!(!missed);
    assert_eq!(kinds, vec![("removed", id.clone())], "gone");
    std::fs::rename(base.join("clip.mp4"), dir.join("sub/clip.mp4")).unwrap();
    s.rescan();
    let (c, _, _) = s.changes(at2, Duration::ZERO);
    assert_eq!(told(&c), vec![("added", id.clone())], "back");
    assert!(s.path_of(&id).is_some());
}

/// A host's own media taken in (a migration): copied in with its SHA-256 kept; the
/// same file again is the item already there, nothing copied.
#[test]
fn existing_files_are_imported_with_their_sha() {
    let base = idn_common::testing::TempDir::new("lib-import");
    let (dir, old) = (base.join("library"), base.join("host-media"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("Walk in.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let sha = index::sha256_of(&old.join("Walk in.mp4"), 0).unwrap();
    let e = s
        .import(&old.join("Walk in.mp4"), "Imported", true)
        .unwrap();
    assert_eq!(
        (e.path.as_str(), e.sha256.as_deref()),
        ("Imported/Walk in.mp4", Some(sha.as_str()))
    );
    assert!(old.join("Walk in.mp4").exists(), "copied, not moved");
    let again = s
        .import(&old.join("Walk in.mp4"), "Elsewhere", false)
        .unwrap();
    assert_eq!(again.id, e.id);
    assert!(!dir.join("Elsewhere").exists());
    assert_eq!(
        s.catalog().item(&e.id).unwrap().path,
        "Imported/Walk in.mp4"
    );
    assert!(s.import(&old.join("x.txt"), "", true).is_err());
    // A host's prober: each item's facts read once, listed in the catalog.
    s.set_prober(Arc::new(|_p: &Path| {
        Some(
            json!({"duration": 12.5, "width": 1920, "height": 1080, "codec": "h264",
                "alpha": false, "audio_tracks": 2}),
        )
    }));
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let it = s.catalog().item(&e.id).cloned().unwrap();
        if it.duration.is_some() {
            assert_eq!(
                (it.width, it.alpha, it.audio_tracks),
                (Some(1920), Some(false), Some(2))
            );
            break;
        }
        assert!(Instant::now() < end, "never probed");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(s);
    // (What the background found is written by the end at the latest: the end comes
    // on a background thread when that held the last reference just then.)
    idn_common::testing::wait_for("the facts' file", Duration::from_secs(5), || {
        dir.join(META_DIR).join(FACTS_FILE).is_file()
    });
}

/// The folders and settings only for the site's administrators
/// (since 2026-12-09 by a site token for the Node with `control`, not an admin
/// certificate); a place past the newest answered at once as missed; a move taken in.
#[test]
fn admins_only_and_a_place_past_the_newest() {
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims, Scope};
    let base = idn_common::testing::TempDir::new("lib-admin");
    let (dir, nas) = (base.join("library"), base.join("nas"));
    std::fs::create_dir_all(&nas).unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let peer = Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    let ask = |kind, v: Value| s.request(&peer, kind, v.to_string().as_bytes());
    let add = |tok: Option<&str>| {
        ask(
            kinds::ROOTS,
            json!({"add": "NAS", "path": nas.to_string_lossy(), "token": tok}),
        )
    };
    // The site's keys, and tokens of each sort.
    let key = KeyFile::generate().unwrap();
    let site = key.fingerprint()[..16].to_owned();
    let now = idn_common::epoch::secs();
    let make = |key: &KeyFile, engine: &str, scope: Scope| {
        let c = Claims::new(&site, "ann", "Ann", engine, "*", scope, now, 600).unwrap();
        token::sign(&c, key).unwrap()
    };
    let admin = make(&key, ADMIN_ENGINE, Scope::Control);
    // No check given: no change over the site, whatever the token.
    assert!(matches!(add(Some(&admin)), Some(Reply::Error(_))));
    let (public, s2) = (key.public, site.clone());
    s.set_admin_check(
        idn_web::TokenCheck::builder(ADMIN_ENGINE)
            .keys(move || {
                Some(idn_web::SiteKeys {
                    ca_public: public,
                    site: s2.clone(),
                    machine: "lib".into(),
                    options: Default::default(),
                })
            })
            .build(),
    );
    // None, a reader's, another engine's (an operator's), another site's: refused.
    assert!(matches!(add(None), Some(Reply::Error(_))));
    for bad in [
        make(&key, ADMIN_ENGINE, Scope::Read),
        make(&key, "data", Scope::Control),
        make(&KeyFile::generate().unwrap(), ADMIN_ENGINE, Scope::Control),
    ] {
        assert!(matches!(add(Some(&bad)), Some(Reply::Error(_))));
    }
    assert!(s.roots()["roots"].as_array().is_none_or(|r| r.is_empty()));
    assert!(
        matches!(ask(kinds::ROOTS, json!({})), Some(Reply::Ok(_))),
        "listing is open"
    );
    assert!(matches!(add(Some(&admin)), Some(Reply::Ok(_))));
    assert!(matches!(
        ask(kinds::SETTINGS, json!({"trash_days": 3})),
        Some(Reply::Error(_))
    ));
    assert!(matches!(
        ask(kinds::SETTINGS, json!({"trash_days": 3, "token": admin})),
        Some(Reply::Ok(_))
    ));
    // The preview copies' settings: administrators only over the site, the program
    // beside the keeper too; shown in the space.
    assert!(matches!(
        ask(kinds::SETTINGS, json!({"previews": {"on": false}})),
        Some(Reply::Error(_))
    ));
    assert!(matches!(
        ask(
            kinds::SETTINGS,
            json!({"previews": {"height": 9}, "token": admin})
        ),
        Some(Reply::Error(_))
    ));
    let Some(Reply::Ok(b)) = ask(
        kinds::SETTINGS,
        json!({"previews": {"kbps": 900}, "token": admin}),
    ) else {
        panic!("previews refused")
    };
    let sp: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(
        sp["previews"],
        json!({"on": true, "height": 540, "kbps": 900})
    );
    assert_eq!(
        s.local(&json!({"op": "previews", "on": false})).unwrap(),
        json!({"on": false, "height": 540, "kbps": 900})
    );
    assert!(!s.index.lock_ok().previews().on);
    // Switchers' recordings in the backup or not: administrators only too, true or false.
    let backup = |v: Value, token: Option<&str>| {
        let mut b = json!({"backup_switcher_recordings": v});
        if let Some(t) = token {
            b["token"] = json!(t);
        }
        ask(kinds::SETTINGS, b)
    };
    assert!(matches!(backup(json!(false), None), Some(Reply::Error(_))));
    let no = backup(json!("no"), Some(&admin));
    assert!(matches!(no, Some(Reply::Error(_))));
    assert!(s.index.lock_ok().backup_switcher_recordings());
    let off = backup(json!(false), Some(&admin));
    assert!(matches!(off, Some(Reply::Ok(_))));
    assert!(!s.index.lock_ok().backup_switcher_recordings());
    // The trash's days out of bounds: refused.
    assert!(matches!(
        ask(kinds::SETTINGS, json!({"trash_days": 0, "token": admin})),
        Some(Reply::Error(_))
    ));
    // A place past the newest (another index, or this one started again): at once.
    let (t, newest) = (Instant::now(), s.index.lock_ok().seq());
    let (_, next, missed) = s.changes(newest + 50, Duration::from_secs(5));
    assert!(missed && t.elapsed() < Duration::from_secs(2));
    assert_eq!(next, newest);
    // Moved in (not kept): the original gone, the item there.
    std::fs::write(base.join("Clip.mp4"), b"moved bytes").unwrap();
    let e = s.import(&base.join("Clip.mp4"), "", false).unwrap();
    assert!(!base.join("Clip.mp4").exists() && dir.join("Clip.mp4").is_file());
    assert_eq!(e.path, "Clip.mp4");
    drop(s);
}

/// A library another program has open is refused, the folder named, and nothing in it is
/// touched; it opens once that one lets go, also when it was killed (the lock file still there).
#[test]
fn a_library_open_in_another_program_is_refused() {
    let d = idn_common::testing::TempDir::new("lib-open-elsewhere");
    let dir = d.join("library");
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let lock = dir.join(META_DIR).join(OPEN_LOCK);
    // (A lock of an open of the file of its own is what another program has.)
    let other = std::fs::File::open(&lock).unwrap();
    assert!(matches!(
        other.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    s.close().unwrap();
    other.try_lock().unwrap();
    let arriving = dir.join(META_DIR).join(INCOMING_DIR).join("up");
    std::fs::create_dir_all(&arriving).unwrap();
    let e = LibraryServer::open(&dir, "Lib").err().expect("refused");
    assert_eq!(idn_common::code::code_of(&e), Code::InUse, "{e}");
    assert!(e.to_string().contains(&dir.display().to_string()), "{e}");
    assert!(arriving.exists());
    drop(other);
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    assert!(!arriving.exists());
    s.close().unwrap();
    LibraryServer::open(&dir, "Lib").unwrap().close().unwrap();
}

/// One instance on a folder at a time: a second open waits for the first's end;
/// `close` returns once it has ended and saved. The formats
/// a host's users bring are taken, and a host may add endings.
#[test]
fn one_open_at_a_time_and_more_formats() {
    let base = idn_common::testing::TempDir::new("lib-once");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    for f in [
        "a.mpg", "b.m2ts", "c.3gp", "d.ogv", "e.flv", "f.tga", "g.heif", "h.jfif",
    ] {
        std::fs::write(dir.join(f), f.as_bytes()).unwrap();
    }
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    assert_eq!(s.catalog().items.len(), 8);
    // A second while the first is held elsewhere: refused after the wait (shortened
    // here by holding it in another thread that lets go after 300 ms).
    let held = s.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    s.close().unwrap();
    t.join().unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    // A host's own endings.
    assert!(super::super::kind_of("x.r3d").is_none());
    super::super::take_endings(&["R3D"], "video").unwrap();
    assert_eq!(super::super::kind_of("x.r3d"), Some("video"));
    assert!(super::super::take_endings(&["a.b"], "video").is_err());
    assert!(super::super::take_endings(&["x"], "text").is_err());
    drop(s);
}

/// An upload offered and never sent ends after a while without a byte, its place among the
/// uploads (and its room) given back; one whose bytes keep coming stays. One machine has
/// only its part of the places: with all of them taken another still uploads.
#[test]
fn an_upload_never_sent_ends_once_idle() {
    let base = idn_common::testing::TempDir::new("lib-upload-idle");
    let s = LibraryServer::open(&base.join("library"), "MyLibrary").unwrap();
    let v = json!({"name": "Clip.mp4", "folder": "", "size": 1000});
    let offer = |fp: &str| {
        let peer = Peer {
            fingerprint: fp.into(),
            name: "Presenter".into(),
            kind: "app".into(),
        };
        s.request(&peer, kinds::UPLOAD, v.to_string().as_bytes())
    };
    let mut tokens = Vec::new();
    for fp in ["a", "b", "c", "d"] {
        for _ in 0..UPLOADS_OF_ONE {
            let Some(Reply::Ok(b)) = offer(fp) else {
                panic!("an offer refused")
            };
            let a: Value = serde_json::from_slice(&b).unwrap();
            tokens.push(a["token"].as_str().unwrap().to_owned());
        }
        if fp == "a" {
            assert!(matches!(offer(fp), Some(Reply::Error(e)) if e.contains("too many")));
        }
    }
    assert_eq!(tokens.len(), UPLOADS_MOST);
    assert!(matches!(offer("e"), Some(Reply::Error(e)) if e.contains("too many")));
    // One arriving: a byte more since it was last looked at.
    {
        let mut ups = s.inbound.uploads.lock_ok();
        let u = ups.get_mut(&tokens[0]).unwrap();
        u.state = "receiving";
        u.done.store(1, Ordering::Relaxed);
        *u.latest.lock_ok() = 1;
        // One cut: kept longer than those never begun.
        let u = ups.get_mut(&tokens[1]).unwrap();
        u.state = "cut";
        *u.latest.lock_ok() = 1;
    }
    let left = || -> std::collections::BTreeSet<String> {
        s.inbound.uploads.lock_ok().keys().cloned().collect()
    };
    let now = Instant::now();
    s.end_old_uploads(now + UPLOAD_UNSENT + Duration::from_secs(1));
    assert_eq!(left(), tokens[..2].iter().cloned().collect());
    s.end_old_uploads(now + UPLOAD_IDLE + Duration::from_secs(1));
    assert_eq!(left(), tokens[..1].iter().cloned().collect());
    assert!(matches!(offer("e"), Some(Reply::Ok(_))));
}

/// Uploads that ended take no place: hundreds one after another all pass, and only the
/// newest are still told of.
#[test]
fn ended_uploads_take_no_place() {
    let base = idn_common::testing::TempDir::new("lib-upload-many");
    let s = LibraryServer::open(&base.join("library"), "MyLibrary").unwrap();
    let mut last = String::new();
    for n in 0..300 {
        let v = json!({"name": format!("{n}.mp4"), "folder": "", "size": 1000});
        let Some(Reply::Ok(b)) = s.request(&peer(), kinds::UPLOAD, v.to_string().as_bytes()) else {
            panic!("upload {n} refused")
        };
        let a: Value = serde_json::from_slice(&b).unwrap();
        last = a["token"].as_str().unwrap().to_owned();
        let mut ups = s.inbound.uploads.lock_ok();
        let u = ups.get_mut(&last).unwrap();
        (u.state, u.active) = ("done", Instant::now());
    }
    s.end_old_uploads(Instant::now());
    let ups = s.inbound.uploads.lock_ok();
    assert_eq!(ups.len(), UPLOADS_ENDED_OF_ONE);
    assert!(ups.contains_key(&last));
}

/// What one machine announced and hasn't sent leaves every other its part of the room.
#[test]
fn announced_uploads_leave_others_room() {
    let base = idn_common::testing::TempDir::new("lib-upload-room");
    let s = LibraryServer::open(&base.join("library"), "MyLibrary").unwrap();
    const GB: u64 = 1_000_000_000;
    let v = json!({"name": "Big.mp4", "folder": "", "size": 1000});
    let r = s.request(&peer(), kinds::UPLOAD, v.to_string().as_bytes());
    assert!(matches!(r, Some(Reply::Ok(_))));
    // (As if it had announced all the room there is.)
    for u in s.inbound.uploads.lock_ok().values_mut() {
        u.size = 80 * GB;
    }
    let free = 80 * GB + KEEP_FREE;
    let own = peer().fingerprint;
    assert!(
        s.fits_in(free, Some(&own), 1)
            .unwrap_err()
            .contains("no room")
    );
    s.fits_in(free, Some("another"), 5 * GB).unwrap();
    // More than its part only while it really fits.
    assert!(s.fits_in(free, Some("another"), 11 * GB).is_err());
    s.fits_in(free + 11 * GB, Some("another"), 11 * GB).unwrap();
}

/// A push cut part way leaves its upload `cut`, its bytes kept: the same file offered
/// again by the same machine is that upload (so is one whose push stalled, not one
/// still arriving), a newer push takes over from one not yet ended, and a failure of
/// the library's own side is not a cut.
#[test]
fn an_upload_cut_part_way_is_taken_up_again() {
    let base = idn_common::testing::TempDir::new("lib-upload-cut");
    let s = LibraryServer::open(&base.join("library"), "MyLibrary").unwrap();
    let peer = |fp: &str| Peer {
        fingerprint: fp.into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    let offer = |p: &Peer, size: u64| -> String {
        let v = json!({"name": "Clip.mp4", "folder": "Sunday", "size": size});
        let Some(Reply::Ok(b)) = s.request(p, kinds::UPLOAD, v.to_string().as_bytes()) else {
            panic!("an offer refused")
        };
        let a: Value = serde_json::from_slice(&b).unwrap();
        a["token"].as_str().unwrap().to_owned()
    };
    let (a, b) = (peer("a"), peer("b"));
    let token = offer(&a, 1000);
    let info = FileInfo {
        id: format!("{UPLOAD_PREFIX}{token}"),
        name: "Clip.mp4".into(),
        size: 1000,
        version: "0".repeat(64),
    };
    let state = || s.upload_state(&token).unwrap();
    let at = || {
        let v = state();
        (
            v["state"].as_str().unwrap_or("").to_owned(),
            v["done"].as_u64(),
        )
    };

    // Cut after 400 bytes.
    let mut sink = s.on_push(&a, &info).unwrap();
    sink.begin(&info).unwrap();
    sink.write(&[7u8; 400]).unwrap();
    drop(sink);
    s.on_received(&info, Err(io::Error::from(io::ErrorKind::ConnectionReset)));
    assert_eq!(at(), ("cut".to_owned(), Some(400)));

    // Another machine's offer, or another size: an upload of its own. The same again:
    // that upload.
    assert_ne!(offer(&b, 1000), token);
    assert_ne!(offer(&a, 999), token);
    assert_eq!(offer(&a, 1000), token);
    assert_eq!(state()["state"], "waiting");

    // Two pushes: the newer one goes on after the 400 bytes; the older one writes
    // nothing more, and its end says nothing.
    let mut old = s.on_push(&a, &info).unwrap();
    let mut new = s.on_push(&a, &info).unwrap();
    assert_eq!(new.held().unwrap(), Some((400, "0".repeat(64))));
    assert!(old.write(b"late").is_err());
    new.write(&[7u8; 100]).unwrap();
    drop(old);
    s.on_received(&info, Err(io::Error::from(io::ErrorKind::TimedOut)));
    assert_eq!(at(), ("receiving".to_owned(), Some(500)));

    // Still receiving, its push alive: the same file offered again is an upload of its
    // own. Its push stalled (no byte for a while): that upload, from its 500 bytes.
    assert_ne!(offer(&a, 1000), token);
    {
        let mut ups = s.inbound.uploads.lock_ok();
        let u = ups.get_mut(&token).unwrap();
        *u.stirred.lock_ok() = Instant::now()
            .checked_sub(UPLOAD_STALLED + Duration::from_secs(1))
            .unwrap();
    }
    assert_eq!(offer(&a, 1000), token);
    assert_eq!(at(), ("waiting".to_owned(), Some(500)));

    // The library's own side failing (no room): failed, not cut.
    let full = || own_side(io::Error::from(io::ErrorKind::StorageFull));
    assert_eq!(state_after(&full()), "failed");
    // However the way broke, and with the uploading program gone: a cut.
    for e in [
        io::Error::other("a QUIC stream reset"),
        idn_open_protocol::fetch::final_answer(io::ErrorKind::NotFound, "no such file"),
    ] {
        assert_eq!(state_after(&e), "cut", "{e}");
    }
    s.on_received(&info, Err(full()));
    assert_eq!(state()["state"], "failed");
    // A file that isn't the one offered isn't a cut either.
    let other = io::Error::from(io::ErrorKind::InvalidData);
    assert_eq!(state_after(&other), "failed");
    drop(new);
    drop(s);
}

/// Folders an upload or import may name: inside the library only, on every system.
#[test]
fn folders_stay_inside() {
    assert_eq!(
        safe_folder("Sunday/Easter").as_deref(),
        Some("Sunday/Easter")
    );
    assert_eq!(safe_folder("").as_deref(), Some(""));
    // Each refused outright (the check let any answer without `:` or
    // a leading `/` pass).
    for bad in [
        "C:/Users/Public",
        "D:x",
        "a/../b",
        ".hidden",
        "a\\b",
        "@NAS/x",
    ] {
        assert_eq!(safe_folder(bad), None, "{bad}");
    }
    // A leading `/` is dropped: inside the library all the same.
    assert_eq!(safe_folder("/etc").as_deref(), Some("etc"));
}

/// Profile: a large library (20 000 files in 200 folders) looked at, listed, one item
/// asked for. `cargo test -p idn-library --release -- --ignored large_library
/// --nocapture`
#[test]
#[ignore = "a profile that only prints times: writes 20 000 small files into the temporary \
            folder; up to a few minutes, by the disk"]
fn large_library() {
    let base = idn_common::testing::TempDir::new("lib-large");
    let dir = base.join("library");
    for f in 0..200 {
        let d = dir.join(format!("Folder {f}"));
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..100 {
            std::fs::write(d.join(format!("Clip {i}.mp3")), format!("{f}-{i}")).unwrap();
        }
    }
    let t = Instant::now();
    let mut ix = Index::open(&dir);
    ix.rescan();
    eprintln!("first look: {:?}", t.elapsed());
    let t = Instant::now();
    assert!(!ix.rescan());
    eprintln!("look again, nothing new: {:?}", t.elapsed());
    let t = Instant::now();
    for f in 0..10 {
        let p = format!("Folder {f}/Clip 5.mp3");
        assert!(ix.by_path(&p).is_some());
    }
    eprintln!("by_path x10: {:?}", t.elapsed());
    // The whole folder moved away and back under another name: every item a move.
    std::fs::rename(dir.join("Folder 0"), dir.join("Folder zero")).unwrap();
    let t = Instant::now();
    assert!(ix.rescan());
    eprintln!("a folder of 100 renamed: {:?}", t.elapsed());
    ix.save().unwrap();
    drop(ix);
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    s.work.stop.store(true, Ordering::Relaxed);
    let t = Instant::now();
    let c = s.catalog();
    eprintln!("catalog ({} items): {:?}", c.items.len(), t.elapsed());
    let t = Instant::now();
    let json = c.to_json().to_string();
    eprintln!("catalog as text ({} bytes): {:?}", json.len(), t.elapsed());
    let t = Instant::now();
    let text = c.to_json_text();
    eprintln!(
        "catalog written straight ({} bytes): {:?}",
        text.len(),
        t.elapsed()
    );
    let id = c.items[c.items.len() / 2].id.clone();
    let peer = Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    let t = Instant::now();
    let r = s.request(&peer, kinds::ITEM, json!({"id": id}).to_string().as_bytes());
    assert!(matches!(r, Some(Reply::Ok(_))));
    eprintln!("one item: {:?}", t.elapsed());
    drop(s);
}

/// IDN Data's facts read once and kept while their file stays the same, read again once
/// it is replaced (read and parsed for every item asked for).
#[test]
fn data_facts_read_again_only_when_changed() {
    let base = idn_common::testing::TempDir::new("lib-meta");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Welcome.mp4"), b"video").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let id = s.id_of("Welcome.mp4").unwrap();
    let it = s.item(&id).unwrap();
    assert_eq!(it.duration, None);
    let file = dir.join(META_DIR).join(META_FILE);
    let put = |duration: f64| {
        let v = json!({"items": {(id.clone()): {"size": it.size, "modified": it.modified,
                "duration": duration}}});
        idn_common::fsutil::write_atomic(&file, v.to_string().as_bytes()).unwrap();
    };
    put(12.5);
    assert_eq!(s.item(&id).unwrap().duration, Some(12.5));
    // The file the same: not read again.
    assert!(Arc::ptr_eq(&s.meta(), &s.meta()));
    put(125.25);
    assert_eq!(s.item(&id).unwrap().duration, Some(125.25));
    assert_eq!(s.catalog().item(&id).unwrap().duration, Some(125.25));
}

/// The prober's facts of an item gone for good are dropped; those of items here or in
/// the trash kept (they were kept for ever).
#[test]
fn facts_of_items_gone_are_dropped() {
    let base = idn_common::testing::TempDir::new("lib-stale-facts");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
    std::fs::write(dir.join("b.mp4"), b"bbbbbb").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let a = s.id_of("a.mp4").unwrap();
    let b = s.id_of("b.mp4").unwrap();
    s.delete(&b, "Presenter", None).unwrap();
    for id in [a.clone(), b.clone(), "0123456789abcdef".to_owned()] {
        s.known.facts.lock_ok().insert(id, (1, 1, Value::Null));
    }
    s.drop_stale_facts();
    let mut want = vec![a, b];
    want.sort();
    let kept: Vec<String> = s.known.facts.lock_ok().keys().cloned().collect();
    assert_eq!(kept, want);
    // Written so by the end at the latest.
    s.close().unwrap();
    assert_eq!(load_facts(&dir).into_keys().collect::<Vec<_>>(), want);
}

/// What a test's prober says: 60 s at 1080 lines, a short one 480 lines, a picture no
/// length.
fn test_prober() -> Prober {
    Arc::new(|p: &Path| {
        Some(match p.file_name()?.to_str()? {
            "Short.mp4" => json!({"duration": 60.0, "width": 640, "height": 480}),
            "Slide.png" => json!({"width": 1920, "height": 1080}),
            _ => json!({"duration": 60.0, "width": 1920, "height": 1080}),
        })
    })
}

/// A stand-in for the copies' maker: writes "copy", or fails as told, or (`hold`) waits until it
/// is told to stop; counts its runs.
struct StandIn {
    runs: Arc<AtomicU64>,
    fail: Arc<Mutex<Option<make::CopyFailed>>>,
    hold: Arc<AtomicBool>,
    held: Arc<AtomicBool>,
}

fn stand_in(s: &Arc<LibraryServer>) -> StandIn {
    let si = StandIn {
        runs: Arc::default(),
        fail: Arc::default(),
        hold: Arc::default(),
        held: Arc::default(),
    };
    let (runs, fail, hold, held) = (
        si.runs.clone(),
        si.fail.clone(),
        si.hold.clone(),
        si.held.clone(),
    );
    let maker: make::CopyMaker = Arc::new(
        move |_from: &Path, to: &Path, plan: &make::CopyPlan, stop: &AtomicBool| {
            runs.fetch_add(1, Ordering::SeqCst);
            assert!(plan.limit >= Duration::from_secs(300));
            if hold.load(Ordering::SeqCst) {
                // (Part of it made so far.)
                let _ = std::fs::write(to, b"part");
                held.store(true, Ordering::SeqCst);
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                return Err(make::CopyFailed {
                    error: "stopped".into(),
                    again: true,
                });
            }
            if let Some(x) = fail.lock_ok().take() {
                return Err(x);
            }
            std::fs::write(to, b"copy").map_err(|e| make::CopyFailed {
                error: e.to_string(),
                again: true,
            })
        },
    );
    s.previews
        .copies
        .get_or_init(|| Arc::new(Copies::new(&s.dir, s.work.stop.clone())))
        .set_maker(maker);
    si
}

/// Waits until the prober has read every item's facts.
fn probed_all(s: &LibraryServer) {
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(10), || {
            let facts = s.known.facts.lock_ok();
            let ix = s.index.lock_ok();
            ix.items().all(|e| {
                facts
                    .get(&e.id)
                    .is_some_and(|(sz, mt, _)| (*sz, *mt) == (e.size, e.mtime))
            })
        }),
        "never probed"
    );
}

fn proxy_of(s: &LibraryServer, id: &str) -> Value {
    s.item(id)
        .and_then(|i| i.proxy)
        .map_or(Value::Null, |p| p.to_json())
}

/// A library a program serves itself makes its own preview copies once asked: a video
/// higher than a copy gets one (in the catalog, answered by `idn.library.proxy` with
/// its size, its file to serve), a small one is its own preview, a picture gets none.
/// Made again for other settings, and when the video's file changes (the old copy gone
/// with its facts).
#[test]
fn an_item_is_found_by_the_path_of_a_file_just_put_there() {
    let base = idn_common::testing::TempDir::new("lib-id-at");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("Exports/Sunday")).unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    assert!(s.id_at("Exports/Sunday/main.wav").is_none());
    assert!(s.id_at("../outside.wav").is_none());
    std::fs::write(dir.join("Exports/Sunday/main.wav"), b"the mix").unwrap();
    // Not looked at yet: found all the same, by the item request too.
    let id = s.id_at("Exports/Sunday/main.wav").unwrap();
    assert_eq!(s.id_of("Exports/Sunday/main.wav"), Some(id.clone()));
    let peer = Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    let ask = json!({"path": "Exports/Sunday/main.wav"}).to_string();
    let Some(Reply::Ok(b)) = s.request(&peer, kinds::ITEM, ask.as_bytes()) else {
        panic!("no answer")
    };
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(
        (v["id"].as_str(), v["local_only"].as_bool()),
        (Some(id.as_str()), Some(true))
    );
    drop(s);
}

#[test]
fn a_hosted_library_makes_its_own_preview_copies() {
    let base = idn_common::testing::TempDir::new("lib-host-copies");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("Sunday")).unwrap();
    std::fs::write(dir.join("Sunday/Talk.mp4"), b"a long talk").unwrap();
    std::fs::write(dir.join("Short.mp4"), b"small").unwrap();
    std::fs::write(dir.join("Slide.png"), b"a picture").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    s.set_prober(test_prober());
    let si = stand_in(&s);
    let runs = || si.runs.load(Ordering::SeqCst);
    let (talk, short, slide) = (
        s.id_of("Sunday/Talk.mp4").unwrap(),
        s.id_of("Short.mp4").unwrap(),
        s.id_of("Slide.png").unwrap(),
    );
    probed_all(&s);
    assert!(s.preview_maker().is_none());
    s.make_previews(true).unwrap();
    assert_eq!(s.preview_maker(), Some(Ok(())));
    let ready = |height: u64| {
        idn_common::testing::wait_until(Duration::from_secs(10), || {
            let p = proxy_of(&s, &talk);
            p["state"] == "ready" && p["height"] == height
        })
    };
    assert!(ready(540), "{}", proxy_of(&s, &talk));
    assert_eq!(runs(), 1);
    assert_eq!(
        proxy_of(&s, &talk),
        json!({"state": "ready", "size": 4, "height": 540})
    );
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(5),
        || proxy_of(&s, &short) == json!({"state": "none"})
    ));
    assert!(proxy_of(&s, &slide).is_null());
    let at = s.preview_file(&talk).unwrap();
    assert_eq!(at, crate::proxy_file(&dir, &talk));
    assert_eq!(std::fs::read(&at).unwrap(), b"copy");
    assert!(s.preview_file(&short).is_none());
    // Fetched by its own file id; the item's own stays the item.
    assert_eq!(s.file(&format!("{PROXY_PREFIX}{talk}")), Some(at.clone()));
    assert!(s.file(&format!("{PROXY_PREFIX}{short}")).is_none());
    assert_eq!(
        s.file(&format!("{FILE_PREFIX}{talk}")),
        Some(dir.join("Sunday/Talk.mp4"))
    );
    // In the catalog; answered with its size, no link; the settings say who makes them.
    assert_eq!(
        s.catalog()
            .item(&talk)
            .unwrap()
            .proxy
            .as_ref()
            .unwrap()
            .state,
        "ready"
    );
    let peer = Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    let Some(Reply::Ok(b)) = s.request(&peer, kinds::PROXY, talk.as_bytes()) else {
        panic!("no answer")
    };
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v, json!({"state": "ready", "size": 4, "height": 540}));
    assert!(matches!(
        s.request(&peer, kinds::PROXY, short.as_bytes()),
        Some(Reply::Error(e)) if e.contains("no preview copy")
    ));
    assert_eq!(
        s.space()["previews"],
        json!({"on": true, "height": 540, "kbps": 1500, "made_here": true})
    );
    // Other settings: made again.
    let p = s.set_previews(&json!({"height": 720})).unwrap();
    assert_eq!(
        (p["height"].as_u64(), p["made_here"].as_bool()),
        (Some(720), Some(true))
    );
    assert!(ready(720), "{}", proxy_of(&s, &talk));
    assert_eq!(runs(), 2);
    // Its file changed: the old copy gone with its facts, made again once probed.
    std::fs::write(dir.join("Sunday/Talk.mp4"), b"a longer talk now").unwrap();
    s.rescan();
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || runs() == 3 && proxy_of(&s, &talk)["state"] == "ready"
    ));
    assert_eq!(std::fs::read(&at).unwrap(), b"copy");
    s.close().unwrap();
    // Kept with the facts.
    assert_eq!(load_facts(&dir)[&talk].2["proxy"]["state"], "ready");
}

/// A copy made here removed while the library was closed is made again at the next
/// start, not left told ready; one removed while it is open is not served, no longer
/// told ready, and made again at once.
#[test]
fn a_hosted_copy_removed_is_made_again() {
    let base = idn_common::testing::TempDir::new("lib-host-copy-gone");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
    let open = || {
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        s.set_prober(test_prober());
        let si = stand_in(&s);
        (s, si)
    };
    let (s, si) = open();
    let talk = s.id_of("Talk.mp4").unwrap();
    probed_all(&s);
    s.make_previews(true).unwrap();
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(10), || {
            proxy_of(&s, &talk)["state"] == "ready"
        }),
        "{}",
        proxy_of(&s, &talk)
    );
    assert_eq!(si.runs.load(Ordering::SeqCst), 1);
    s.close().unwrap();
    // Removed while closed: made again at the start.
    let at = crate::proxy_file(&dir, &talk);
    std::fs::remove_file(&at).unwrap();
    let (s, si) = open();
    probed_all(&s);
    s.make_previews(true).unwrap();
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(10), || {
            si.runs.load(Ordering::SeqCst) == 1 && proxy_of(&s, &talk)["state"] == "ready"
        }),
        "{}",
        proxy_of(&s, &talk)
    );
    assert_eq!(std::fs::read(&at).unwrap(), b"copy");
    // Removed while open: not served, not told ready, made again.
    std::fs::remove_file(&at).unwrap();
    assert!(s.preview_file(&talk).is_none());
    assert_ne!(
        s.known.facts.lock_ok()[&talk].2["proxy"]["state"],
        "ready",
        "still told ready"
    );
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(10), || {
            si.runs.load(Ordering::SeqCst) == 2 && proxy_of(&s, &talk)["state"] == "ready"
        }),
        "{}",
        proxy_of(&s, &talk)
    );
    assert_eq!(s.preview_file(&talk), Some(at.clone()));
    s.close().unwrap();
}

/// A copy that ran out of time is failed with its wait (an hour first), made once the
/// wait is over; one under way when the library closes is stopped at once and left
/// `making` (made again at the next start). Copies off in the settings: none made.
/// Turned off here: not made here, the settings say nothing of it.
#[test]
fn hosted_copies_wait_retry_and_stop_at_close() {
    let base = idn_common::testing::TempDir::new("lib-host-copies-stop");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Long.mp4"), b"a long one").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    s.set_prober(test_prober());
    let si = stand_in(&s);
    let runs = || si.runs.load(Ordering::SeqCst);
    let long = s.id_of("Long.mp4").unwrap();
    probed_all(&s);
    // Off in the settings: none made.
    s.set_previews(&json!({"on": false})).unwrap();
    s.make_previews(true).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(runs(), 0);
    assert!(proxy_of(&s, &long).is_null());
    // On, and out of time: failed, tried again after its wait.
    *si.fail.lock_ok() = Some(make::CopyFailed {
        error: "ffmpeg didn't finish within 390 s: stopped".into(),
        again: true,
    });
    s.set_previews(&json!({"on": true})).unwrap();
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || proxy_of(&s, &long)["state"] == "failed"
    ));
    let p = s.known.facts.lock_ok()[&long].2["proxy"].clone();
    let wait = p["retry_at"].as_u64().unwrap() - idn_common::epoch::secs();
    assert!((3590..=3600).contains(&wait), "{p}");
    assert_eq!(p["tries"], 1);
    assert_eq!(
        proxy_of(&s, &long),
        json!({"state": "failed", "error": "ffmpeg didn't finish within 390 s: stopped"})
    );
    s.set_previews(&json!({})).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(runs(), 1, "waiting");
    // Its wait over (as if an hour went by): made.
    s.known.facts.lock_ok().get_mut(&long).unwrap().2["proxy"]["retry_at"] = json!(1);
    s.set_previews(&json!({})).unwrap();
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || proxy_of(&s, &long)["state"] == "ready"
    ));
    assert_eq!(runs(), 2);
    // Made again for other settings, held until the library closes: stopped at once,
    // left `making`, no copy left half made.
    si.hold.store(true, Ordering::SeqCst);
    s.set_previews(&json!({"kbps": 800})).unwrap();
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || si.held.load(Ordering::SeqCst)
    ));
    // Being made: the bytes made so far.
    assert_eq!(proxy_of(&s, &long), json!({"state": "making", "size": 4}));
    let t0 = Instant::now();
    s.close().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    let p = load_facts(&dir)[&long].2["proxy"].clone();
    assert_eq!(
        (&p["state"], &p["made_for"]),
        (&json!("making"), &json!([540, 800])),
        "{p}"
    );
    assert!(
        p["part"].as_str().is_some_and(|n| n.ends_with(".part")),
        "{p}"
    );
    let parts = std::fs::read_dir(dir.join(META_DIR).join(crate::proxy::DIR))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .count();
    assert_eq!(parts, 0);
    // Turned off here: the settings say nothing of who makes them.
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    s.make_previews(false).unwrap();
    assert!(s.preview_maker().is_none());
    assert!(s.space()["previews"]["made_here"].is_null());
    // (Not turned on in this run: `idn.library.proxy` is left to the IDN Node.)
    let peer = Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    assert!(s.request(&peer, kinds::PROXY, long.as_bytes()).is_none());
}

/// In a program without a media worker: turning copies on says so, and so do the settings,
/// with its code; none is attempted, and nothing is done in this process instead.
#[test]
fn copies_need_a_media_worker() {
    let base = idn_common::testing::TempDir::new("lib-host-copies-none");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    s.set_prober(test_prober());
    let e = s.make_previews(true).unwrap_err();
    assert!(e.starts_with("no media worker: "), "{e}");
    assert_eq!(s.preview_maker(), Some(Err(e.clone())));
    let p = s.space()["previews"].clone();
    assert_eq!(
        (p["made_here"].as_bool(), p["error"].as_str()),
        (Some(true), Some(e.as_str()))
    );
    assert_eq!(p["code"], "no_media_worker");
    probed_all(&s);
    std::thread::sleep(Duration::from_millis(1500));
    let id = s.id_of("Talk.mp4").unwrap();
    assert!(proxy_of(&s, &id).is_null());
    // Thumbnails the same: none attempted.
    let e = s.make_thumbnails(true).unwrap_err();
    assert!(e.starts_with("no media worker: "), "{e}");
    assert_eq!(s.thumbnail_maker(), Some(Err(e.clone())));
    assert_eq!(
        s.space()["thumbnails"],
        json!({"made_here": true, "error": e, "code": "no_media_worker"})
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!s.item(&id).unwrap().thumb);
    assert!(s.known.facts.lock_ok()[&id].2["thumb"].is_null());
    // Asked for: why there is none (its code is known from the text).
    let Some(Reply::Error(said)) = s.request(&peer(), kinds::THUMB, id.as_bytes()) else {
        panic!("a thumbnail made with nothing")
    };
    assert_eq!(said, format!("no thumbnail: {e}"));
}

/// A stand-in for the thumbnails' maker: writes "jpeg"; counts its runs.
fn thumb_stand_in(s: &LibraryServer) -> Arc<AtomicU64> {
    let runs = Arc::new(AtomicU64::new(0));
    let r = runs.clone();
    let maker: make::ThumbMaker = Arc::new(
        move |_from: &Path, kind: &str, _d: Option<f64>, to: &Path, _stop: &AtomicBool| {
            r.fetch_add(1, Ordering::SeqCst);
            assert!(kind == "video" || kind == "picture", "{kind}");
            std::fs::create_dir_all(to.parent().unwrap()).is_ok()
                && std::fs::write(to, b"jpeg").is_ok()
        },
    );
    *s.thumbs.thumb_maker.lock_ok() = Some(maker);
    runs
}

fn peer() -> Peer {
    Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    }
}

/// A library a program serves itself makes its own thumbnails once asked: a video's
/// and a picture's, none of a sound file without a cover; in the catalog (`thumb`),
/// answered by `idn.library.thumb`, kept by the item's id. Made again when the item's
/// file changes. Not asked: none, and `idn.library.thumb` is left to the IDN Node.
#[test]
fn a_hosted_library_makes_its_own_thumbnails() {
    let base = idn_common::testing::TempDir::new("lib-host-thumbs");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
    std::fs::write(dir.join("Slide.png"), b"a picture").unwrap();
    std::fs::write(dir.join("Song.mp3"), b"a song").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    s.set_prober(test_prober());
    let runs = thumb_stand_in(&s);
    let runs = || runs.load(Ordering::SeqCst);
    let (talk, slide, song) = (
        s.id_of("Talk.mp4").unwrap(),
        s.id_of("Slide.png").unwrap(),
        s.id_of("Song.mp3").unwrap(),
    );
    probed_all(&s);
    assert!(s.thumbnail_maker().is_none());
    assert!(s.request(&peer(), kinds::THUMB, talk.as_bytes()).is_none());
    assert!(s.space()["thumbnails"].is_null());
    s.make_thumbnails(true).unwrap();
    assert_eq!(s.thumbnail_maker(), Some(Ok(())));
    assert_eq!(s.space()["thumbnails"], json!({"made_here": true}));
    let thumbed = |id: &str| s.item(id).is_some_and(|i| i.thumb);
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || thumbed(&talk) && thumbed(&slide)
    ));
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(runs(), 2);
    assert!(!thumbed(&song));
    let at = s.thumbnail_file(&talk).unwrap();
    assert_eq!(at, crate::thumb_file(&dir, &talk));
    assert!(s.thumbnail_file(&song).is_none());
    let Some(Reply::Ok(b)) = s.request(&peer(), kinds::THUMB, talk.as_bytes()) else {
        panic!("no thumbnail")
    };
    assert_eq!(b, b"jpeg");
    assert!(matches!(
        s.request(&peer(), kinds::THUMB, song.as_bytes()),
        Some(Reply::Error(e)) if e == "no thumbnail"
    ));
    assert!(matches!(
        s.request(&peer(), kinds::THUMB, b"no-such-id"),
        Some(Reply::Error(e)) if e == "no such item"
    ));
    // Its file changed: made again once probed.
    std::fs::write(dir.join("Talk.mp4"), b"a longer talk now").unwrap();
    s.rescan();
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || runs() == 3 && thumbed(&talk)
    ));
    // Off: the settings say nothing of it; those made stay.
    s.make_thumbnails(false).unwrap();
    assert!(s.thumbnail_maker().is_none());
    assert!(s.space()["thumbnails"].is_null());
    assert!(at.is_file());
    s.close().unwrap();
    assert_eq!(load_facts(&dir)[&talk].2["thumb"], true);
}

/// A probe that runs out of time is not kept as an item without details: it waits
/// (20 s at first, longer each time), the other files probed meanwhile.
#[test]
fn a_hosted_probe_out_of_time_waits() {
    let base = idn_common::testing::TempDir::new("lib-host-probe-wait");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Slow.mp4"), b"on a slow share").unwrap();
    std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let slow_asks = Arc::new(AtomicU64::new(0));
    let asks = slow_asks.clone();
    let inner = test_prober();
    s.set_prober(Arc::new(move |p: &Path| {
        if p.ends_with("Slow.mp4") {
            asks.fetch_add(1, Ordering::SeqCst);
            make::probe_ran_out();
            return None;
        }
        inner(p)
    }));
    let (slow, talk) = (s.id_of("Slow.mp4").unwrap(), s.id_of("Talk.mp4").unwrap());
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || s.known.facts.lock_ok().contains_key(&talk) && slow_asks.load(Ordering::SeqCst) == 1
    ));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(slow_asks.load(Ordering::SeqCst), 1, "asked again at once");
    assert!(!s.known.facts.lock_ok().contains_key(&slow));
    assert_eq!(s.item(&talk).unwrap().duration, Some(60.0));
    assert_eq!(s.item(&slow).unwrap().duration, None);
}

/// A file renamed just before it is probed is not kept as an item without details (its size
/// and time stay, so it never got any): it waits.
#[test]
fn a_file_renamed_before_its_probe_waits() {
    let base = idn_common::testing::TempDir::new("lib-host-probe-renamed");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Before.mp4"), b"a long talk").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let id = s.id_of("Before.mp4").unwrap();
    let (asks, after) = (Arc::new(AtomicU64::new(0)), dir.join("After.mp4"));
    let asked = asks.clone();
    s.set_prober(Arc::new(move |p: &Path| {
        if p.ends_with("Before.mp4") {
            std::fs::rename(p, &after).unwrap();
            asked.fetch_add(1, Ordering::SeqCst);
        }
        None
    }));
    let soon = Duration::from_secs(10);
    idn_common::testing::wait_for("its probe", soon, || asks.load(Ordering::SeqCst) == 1);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!s.known.facts.lock_ok().contains_key(&id));
}

/// An HTTP request to `addr`: the answer's head (status line and headers) and body.
fn http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    range: Option<&str>,
) -> (String, Vec<u8>) {
    use std::io::{Read as _, Write as _};
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    if let Some(r) = range {
        req.push_str(&format!("Range: {r}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    c.write_all(req.as_bytes()).unwrap();
    let mut b = Vec::new();
    c.read_to_end(&mut b).unwrap();
    let at = b
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("an answer's head");
    (
        String::from_utf8_lossy(&b[..at]).into_owned(),
        b[at + 4..].to_vec(),
    )
}

/// With links served, `idn.library.link`, `recording_link` and `proxy` from a library
/// a program serves itself answer links as an IDN Node's library does, played over
/// plain HTTP with byte ranges (a range, a HEAD, past the end, a token never given).
/// Not served: left to the IDN Node, as before. Its port free once the library closes.
#[test]
fn a_hosted_library_serves_play_links() {
    let base = idn_common::testing::TempDir::new("lib-host-links");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("Sunday")).unwrap();
    let bytes: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
    std::fs::write(dir.join("Sunday/Welcome Talk.mp4"), &bytes).unwrap();
    let rec = crate::recording::fake(&dir, "Sunday", 48);
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let talk = s.id_of("Sunday/Welcome Talk.mp4").unwrap();
    let take = s.id_of("Recordings/Sunday").unwrap();
    let rec_ask = json!({"id": take, "file": "01 Vox.wav"}).to_string();
    // Not served: left to the IDN Node; served by its program alone, refused as no
    // links served (not as no library).
    for (kind, payload) in [
        (kinds::LINK, talk.as_bytes()),
        (kinds::PROXY, talk.as_bytes()),
        (kinds::RECORDING_LINK, rec_ask.as_bytes()),
    ] {
        assert!(s.request(&peer(), kind, payload).is_none(), "{kind}");
        assert!(
            matches!(s.answer(&peer(), kind, payload), Reply::Error(e) if e == NO_LINKS),
            "{kind}"
        );
    }
    assert!(matches!(
        s.answer(&peer(), "idn.library.no_such_kind", b""),
        Reply::Unknown
    ));
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let spare = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    assert_eq!(
        s.serve_links(spare(), "ftp://somewhere")
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    s.serve_links(l, &format!("http://{addr}/")).unwrap();
    assert_eq!(
        s.serve_links(spare(), &format!("http://{addr}"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    let ask = |kind: &str, payload: &[u8]| -> Value {
        match s.request(&peer(), kind, payload) {
            Some(Reply::Ok(b)) => serde_json::from_slice(&b).unwrap(),
            other => panic!("{kind}: {other:?}"),
        }
    };
    let v = ask(kinds::LINK, talk.as_bytes());
    let url = v["url"].as_str().unwrap().to_owned();
    let start = format!("http://{addr}");
    assert!(url.starts_with(&format!("{start}/lib/")), "{url}");
    assert!(url.ends_with("/Welcome%20Talk.mp4"), "{url}");
    let life = crate::LINK_LIFE.as_secs();
    assert!(
        v["expires"]
            .as_u64()
            .unwrap()
            .abs_diff(idn_common::epoch::secs() + life)
            <= 5,
        "{v}"
    );
    let path = url.strip_prefix(&start).unwrap().to_owned();
    // A range; a HEAD, the whole length; past the end.
    let (head, body) = http(addr, "GET", &path, Some("bytes=10-19"));
    assert!(head.starts_with("HTTP/1.1 206"), "{head}");
    assert!(head.contains("Content-Range: bytes 10-19/1000"), "{head}");
    assert!(head.contains("Content-Type: video/mp4"), "{head}");
    assert_eq!(body, &bytes[10..20]);
    let (head, body) = http(addr, "HEAD", &path, None);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.contains("Content-Length: 1000"), "{head}");
    assert!(body.is_empty());
    let (head, _) = http(addr, "GET", &path, Some("bytes=2000-"));
    assert!(head.starts_with("HTTP/1.1 416"), "{head}");
    let never = format!("/lib/{}/Welcome%20Talk.mp4", "0".repeat(32));
    let (head, _) = http(addr, "GET", &never, None);
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    // A recording's file: with its size.
    let v = ask(kinds::RECORDING_LINK, rec_ask.as_bytes());
    let vox = std::fs::metadata(rec.join("01 Vox.wav")).unwrap().len();
    assert_eq!(v["size"].as_u64(), Some(vox));
    let rec_path = v["url"]
        .as_str()
        .unwrap()
        .strip_prefix(&start)
        .unwrap()
        .to_owned();
    let (head, body) = http(addr, "GET", &rec_path, Some("bytes=0-3"));
    assert!(head.contains("Content-Type: audio/wav"), "{head}");
    assert_eq!(body, b"RIFF");
    // A preview copy: none yet, then one (as IDN Data or the library itself makes it).
    assert!(matches!(
        s.request(&peer(), kinds::PROXY, talk.as_bytes()),
        Some(Reply::Error(e)) if e.contains("no preview copy")
    ));
    let copy = crate::proxy_file(&dir, &talk);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, b"a small copy").unwrap();
    let v = ask(kinds::PROXY, talk.as_bytes());
    assert_eq!(
        (v["state"].as_str(), v["size"].as_u64()),
        (Some("ready"), Some(12))
    );
    let u = v["url"].as_str().unwrap();
    assert!(u.ends_with("/Welcome%20Talk.mp4"), "{u}");
    let (_, body) = http(addr, "GET", u.strip_prefix(&start).unwrap(), None);
    assert_eq!(body, b"a small copy");
    // No such item.
    assert!(matches!(
        s.request(&peer(), kinds::LINK, b"no-such-id"),
        Some(Reply::Error(e)) if e == "no such item"
    ));
    // Closed: the port free.
    s.close().unwrap();
    assert!(std::net::TcpListener::bind(addr).is_ok());
}

/// The listened-to log names who made a play link: the user of the request's site token. A
/// link asked with no token, or one that isn't good, is given all the same and names no one.
#[test]
fn the_listened_log_names_the_tokens_user() {
    use idn_common::listened::ListenedPick;
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims, Scope};
    let base = idn_common::testing::TempDir::new("lib-listened-user");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("talk.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let id = s.id_of("talk.mp4").unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    s.serve_links(l, &format!("http://{addr}")).unwrap();
    s.set_listened(true, 365).unwrap();
    let key = KeyFile::generate().unwrap();
    let site = key.fingerprint()[..16].to_owned();
    let make = |key: &KeyFile, user: &str, scope: Scope| {
        let now = idn_common::epoch::secs();
        let c = Claims::new(&site, user, user, ADMIN_ENGINE, "*", scope, now, 600).unwrap();
        token::sign(&c, key).unwrap()
    };
    let (public, s2) = (key.public, site.clone());
    s.set_admin_check(
        idn_web::TokenCheck::builder(ADMIN_ENGINE)
            .keys(move || {
                Some(idn_web::SiteKeys {
                    ca_public: public,
                    site: s2.clone(),
                    machine: "lib".into(),
                    options: Default::default(),
                })
            })
            .build(),
    );
    let link = |ask: &str| {
        assert!(
            matches!(
                s.request(&peer(), kinds::LINK, ask.as_bytes()),
                Some(Reply::Ok(_))
            ),
            "a link"
        );
    };
    link(&json!({"id": id, "token": make(&key, "ann", Scope::Read)}).to_string());
    link(&json!({"id": id, "token": make(&key, "bob", Scope::Control)}).to_string());
    link(&json!({"id": id}).to_string());
    link(&id);
    let other = KeyFile::generate().unwrap();
    link(&json!({"id": id, "token": make(&other, "eve", Scope::Read)}).to_string());
    let page = s.listened(&ListenedPick::default());
    let users: Vec<&str> = page.entries.iter().map(|e| e.user.as_str()).collect();
    assert_eq!(users, ["ann", "bob", "", "", ""]);
    let anns = s.listened(&ListenedPick {
        user: Some("ann".into()),
        ..ListenedPick::default()
    });
    assert_eq!(anns.len(), 1);
    assert_eq!(anns.entries[0].id, id);
    s.close().unwrap();
}

/// `bytes` put at library path `path` in the library at `dir` with time `mtime` (Unix
/// seconds), as a restore puts a copy's file: written under a name the library doesn't
/// take, given its time, then renamed into its place.
fn put_with_time(dir: &Path, path: &str, bytes: &[u8], mtime: u64) {
    let to = dir.join(path);
    let name = to.file_name().unwrap().to_string_lossy().into_owned();
    let part = to.with_file_name(format!(".{name}.part"));
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::write(&part, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&part)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(mtime))
        .unwrap();
    std::fs::rename(&part, &to).unwrap();
}

/// The library's index as a backup keeps it (its readable form), from its files.
fn readable_copy(s: &LibraryServer) -> Value {
    s.saved(&s.index.lock_ok());
    serde_json::from_str(&index::readable_index(s.dir()).unwrap()).unwrap()
}

/// Items of a copy of the library expected back: their files, put in with the times
/// given, come back as those items (id, title, tags, SHA-256), at their own place or
/// beside another file's, also after the library was closed and opened between; a file
/// the copy's index has no item at is counted unknown.
#[test]
fn a_copy_s_items_come_back_with_their_files() {
    let base = idn_common::testing::TempDir::new("lib-copy-back");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("Sunday")).unwrap();
    std::fs::write(dir.join("Sunday/Welcome.mp4"), b"welcome bytes").unwrap();
    std::fs::write(dir.join("Sunday/Song.mp3"), b"song bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let welcome = s.id_of("Sunday/Welcome.mp4").unwrap();
    let song = s.id_of("Sunday/Song.mp3").unwrap();
    s.set_info(&welcome, "Welcome loop", &["intro".into()])
        .unwrap();
    let sha = index::sha256_of(&dir.join("Sunday/Welcome.mp4"), 0).unwrap();
    {
        let mut ix = s.index.lock_ok();
        let e = ix.get(&welcome).cloned().unwrap();
        ix.set_sha(&welcome, (e.size, e.mtime), sha.clone());
    }
    let copy = readable_copy(&s);
    // Their files deleted here longer ago than items are kept aside: let go of.
    std::fs::remove_file(dir.join("Sunday/Welcome.mp4")).unwrap();
    std::fs::remove_file(dir.join("Sunday/Song.mp3")).unwrap();
    s.rescan();
    s.index
        .lock_ok()
        .gone
        .iter_mut()
        .for_each(|(_, at, _)| *at = 0);
    s.rescan();
    assert!(s.index.lock_ok().gone.is_empty());
    // A file of the same name here now: the song comes in beside it.
    std::fs::write(dir.join("Sunday/Song.mp3"), b"another song").unwrap();
    s.rescan();
    assert_eq!(s.free_place_for("Sunday/Song.mp3"), "Sunday/Song (2).mp3");
    let r = s
        .expect_back(
            &copy,
            &[
                ("Sunday/Welcome.mp4".into(), "Sunday/Welcome.mp4".into()),
                ("Sunday/Song.mp3".into(), "Sunday/Song (2).mp3".into()),
                ("Sunday/Nothing.mp4".into(), "Sunday/Nothing.mp4".into()),
            ],
        )
        .unwrap();
    assert_eq!((r.expected, r.in_use, r.unknown, r.skipped), (2, 0, 1, 0));
    let time = |p: &str| {
        r.times
            .iter()
            .find(|t| t.0 == p)
            .map(|t| (t.1, t.2))
            .unwrap()
    };
    let (mtime, size) = time("Sunday/Welcome.mp4");
    assert_eq!(size, 13);
    put_with_time(&dir, "Sunday/Welcome.mp4", b"welcome bytes", mtime);
    s.rescan();
    let e = s.index.lock_ok().get(&welcome).cloned().unwrap();
    assert_eq!(e.path, "Sunday/Welcome.mp4");
    assert_eq!(
        (e.title.as_str(), e.tags.clone()),
        ("Welcome loop", vec!["intro".to_owned()])
    );
    assert_eq!(e.sha256, Some(sha));
    // Closed and opened again before the song's file is in: still expected.
    s.close().unwrap();
    let (mtime, _) = time("Sunday/Song (2).mp3");
    put_with_time(&dir, "Sunday/Song (2).mp3", b"song bytes", mtime);
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    assert_eq!(s.id_of("Sunday/Song (2).mp3"), Some(song));
    assert!(s.id_of("Sunday/Song.mp3").is_some());
}

/// A copy's item whose id is an item's here is not expected back: its file comes in as a
/// new item. One in the trash here is: the trash's entry keeps its file under another id.
#[test]
fn a_copy_s_item_whose_id_is_used_here_comes_in_as_a_new_one() {
    let base = idn_common::testing::TempDir::new("lib-copy-in-use");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
    std::fs::write(dir.join("b.mp4"), b"bbbb").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let a = s.id_of("a.mp4").unwrap();
    let b = s.id_of("b.mp4").unwrap();
    let copy = readable_copy(&s);
    s.delete(&b, "test", None).unwrap();
    let r = s
        .expect_back(
            &copy,
            &[
                ("a.mp4".into(), "a (2).mp4".into()),
                ("b.mp4".into(), "b.mp4".into()),
            ],
        )
        .unwrap();
    assert_eq!((r.expected, r.in_use, r.unknown, r.skipped), (1, 1, 0, 0));
    assert_eq!((r.times.len(), r.times[0].0.as_str()), (1, "b.mp4"));
    assert!(!s.index.lock_ok().trash.contains_key(&b));
    let mtime = s.index.lock_ok().get(&a).unwrap().mtime;
    put_with_time(&dir, "a (2).mp4", b"aaaa", mtime);
    s.rescan();
    let new = s.id_of("a (2).mp4").unwrap();
    assert_ne!(new, a);
    assert_eq!(s.id_of("a.mp4"), Some(a));
}

/// An item deleted here comes back from a copy as itself, with what was attached to it:
/// its title, tags, programs' data and place in its set as the copy has them. The trash
/// keeps what was deleted, under other ids, still put back together.
#[test]
fn an_item_in_the_trash_comes_back_from_a_copy_as_itself() {
    let base = idn_common::testing::TempDir::new("lib-copy-trashed");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("a")).unwrap();
    std::fs::write(dir.join("a/film.mp4"), b"the film").unwrap();
    std::fs::write(dir.join("a/film.srt"), b"its words").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let film = s.id_of("a/film.mp4").unwrap();
    let words = s.id_of("a/film.srt").unwrap();
    s.set_info(&film, "The film", &["easter".into()]).unwrap();
    {
        let mut ix = s.index.lock_ok();
        let e = ix.items.get_mut(&film).unwrap();
        e.data.insert("show".into(), r#"{"cue":7}"#.into());
    }
    s.local(&json!({"op": "attach", "id": words, "to": film, "role": "subtitle"}))
        .unwrap();
    let copy = readable_copy(&s);
    s.delete(&film, "ann", None).unwrap();
    assert_eq!(s.index.lock_ok().trash.len(), 2);
    let pair = |p: &str| (p.to_owned(), p.to_owned());
    let r = s
        .expect_back(&copy, &[pair("a/film.mp4"), pair("a/film.srt")])
        .unwrap();
    assert_eq!((r.expected, r.in_use, r.skipped), (2, 0, 0));
    for (path, mtime, _) in &r.times {
        let bytes: &[u8] = if path.ends_with(".mp4") {
            b"the film"
        } else {
            b"its words"
        };
        put_with_time(&dir, path, bytes, *mtime);
    }
    s.rescan();
    {
        let ix = s.index.lock_ok();
        let e = ix.by_path("a/film.mp4").unwrap();
        assert_eq!(
            (e.id.as_str(), e.title.as_str(), e.tags.clone()),
            (film.as_str(), "The film", vec!["easter".to_owned()])
        );
        assert_eq!(e.data_of("show").unwrap()["cue"], 7);
        let w = ix.by_path("a/film.srt").unwrap();
        assert_eq!(
            (w.id.as_str(), w.attached_to.as_deref()),
            (words.as_str(), Some(film.as_str()))
        );
    }
    // The trash: both, under other ids; put back together beside those here.
    let old: Vec<index::Trashed> = s.index.lock_ok().trash();
    assert_eq!(old.len(), 2);
    let main = old.iter().find(|t| t.entry.path == "a/film.mp4").unwrap();
    assert_ne!(main.entry.id, film);
    assert_eq!(
        (main.entry.title.as_str(), main.by.as_str()),
        ("The film", "ann")
    );
    assert_eq!(s.restore(&main.entry.id).unwrap().path, "a/film (2).mp4");
    assert_eq!(
        std::fs::read(dir.join("a/film (2).srt")).unwrap(),
        b"its words"
    );
    assert!(s.index.lock_ok().trash.is_empty());
}

/// A recording comes back from a copy as itself once its files come, whatever is there of
/// it when a look first finds it; its files' times are told from the copy's index.
#[test]
fn a_recording_comes_back_from_a_copy_as_itself() {
    let base = idn_common::testing::TempDir::new("lib-copy-recording");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    let rec = crate::recording::fake(&dir, "Sunday", 4800);
    crate::recording::age(&rec, Duration::from_secs(5_000));
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.set_info(&id, "Sunday morning", &["10:30".into()])
        .unwrap();
    let copy = readable_copy(&s);
    let sound = s.sound_keys(&id, None).unwrap();
    let files = crate::recording::files(&rec);
    let kept: Vec<(String, Vec<u8>)> = files
        .iter()
        .map(|(f, _)| (f.clone(), std::fs::read(rec.join(f)).unwrap()))
        .collect();
    let pairs: Vec<(String, String)> = files
        .iter()
        .map(|(f, _)| {
            let p = format!("Recordings/Sunday/{f}");
            (p.clone(), p)
        })
        .collect();
    // Here still: nothing to expect, its files' times told all the same.
    let r = s.expect_back(&copy, &pairs).unwrap();
    assert_eq!((r.expected, r.in_use, r.unknown, r.skipped), (0, 0, 0, 0));
    assert_eq!(r.times.len(), files.len());
    s.delete(&id, "ann", None).unwrap();
    let r = s.expect_back(&copy, &pairs).unwrap();
    assert_eq!((r.expected, r.in_use, r.unknown, r.skipped), (1, 0, 0, 0));
    let put = |file: &str| {
        let path = format!("Recordings/Sunday/{file}");
        let (_, mtime, size) = r.times.iter().find(|t| t.0 == path).unwrap();
        let (_, bytes) = kept.iter().find(|(f, _)| f == file).unwrap();
        assert_eq!(bytes.len() as u64, *size);
        put_with_time(&dir, &path, bytes, *mtime);
    };
    put(crate::recording::SESSION);
    s.rescan();
    assert_eq!(s.id_of("Recordings/Sunday"), Some(id.clone()));
    for (f, _) in files.iter().filter(|(f, _)| f != crate::recording::SESSION) {
        put(f);
    }
    s.rescan();
    let e = s.index.lock_ok().get(&id).cloned().unwrap();
    assert_eq!(e.kind, crate::recording::KIND);
    assert_eq!(
        (e.title.as_str(), e.tags.clone()),
        ("Sunday morning", vec!["10:30".to_owned()])
    );
    // As it was in the copy: its bytes and its newest file's time.
    let was = copy["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == json!(id))
        .unwrap();
    assert_eq!(
        (json!(e.size), json!(e.mtime)),
        (was["size"].clone(), was["mtime"].clone())
    );
    assert_eq!(s.index.lock_ok().trash.len(), 1);
    // Its sound as it was: transcripts made of it are still of it.
    let now = s.sound_keys(&id, None).unwrap();
    assert_eq!((now.mix, now.tracks), (sound.mix, sound.tracks));
}

/// What a copy keeps per item comes back for the items that are here as the copy has
/// them, and not in the place of what is here; its facts are taken in from beside the
/// library's own.
#[test]
fn a_copy_s_side_files_come_back_with_their_items() {
    let base = idn_common::testing::TempDir::new("lib-copy-side");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    for (n, b) in [("a.wav", "aaaa"), ("b.wav", "bbbb"), ("c.wav", "cccc")] {
        std::fs::write(dir.join(n), b).unwrap();
    }
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let id = |n: &str| s.id_of(n).unwrap();
    let (a, b, c) = (id("a.wav"), id("b.wav"), id("c.wav"));
    let mut copy = readable_copy(&s);
    // (The copy has other bytes of `b`.)
    for v in copy["items"].as_array_mut().unwrap() {
        if v["id"] == json!(b) {
            v["size"] = json!(99);
            v["sha256"] = Value::Null;
        }
    }
    let picture = |i: &str| format!(".library/thumbs/{}.jpg", crate::id_hash(i));
    std::fs::create_dir_all(dir.join(".library/thumbs")).unwrap();
    std::fs::write(dir.join(picture(&c)), "here").unwrap();
    let words = |i: &str| format!(".library/transcripts/{i}.en.json");
    let there = [
        words(&a),
        words(&b),
        words(&format!("{a}.track-1")),
        picture(&a),
        picture(&c),
        picture("0000000000000000"),
        format!(".library/proxies/{}.mp4", crate::id_hash(&a)),
        ".library/facts.json".to_owned(),
    ];
    assert!(there.iter().all(|p| LibraryServer::is_side_file(p)));
    for not in [
        ".library/index.cbor",
        ".library/library.json",
        ".library/transcripts/../x.en.json",
        ".library/thumbs/x/y.jpg",
        "thumbs/00.jpg",
    ] {
        assert!(!LibraryServer::is_side_file(not), "{not}");
    }
    let want: Vec<(String, String)> = [&there[0], &there[2], &there[3], &there[6]]
        .into_iter()
        .map(|p| (p.clone(), p.clone()))
        .chain([(
            ".library/facts.json".to_owned(),
            ".library/facts.copy.json".to_owned(),
        )])
        .collect();
    assert_eq!(s.side_files_wanted(&copy, &there).unwrap(), want);
    // The copy's facts, in: those of an item as it is here.
    let e = s.index.lock_ok().get(&a).cloned().unwrap();
    let facts = json!({
        a.clone(): {"size": e.size, "mtime": e.mtime, "facts": {"duration": 12.5}},
        b.clone(): {"size": 99, "mtime": e.mtime, "facts": {"duration": 1.0}},
    });
    let copied = dir.join(".library/facts.copy.json");
    std::fs::write(&copied, facts.to_string()).unwrap();
    s.sidecars_changed().unwrap();
    assert!(!copied.exists());
    let kept = load_facts(&dir);
    assert_eq!(kept[&a].2["duration"], 12.5);
    assert!(!kept.contains_key(&b));
}

/// A file at the place of an item archived in the copy and a recording's folder named as a
/// file are not expected back, nor one whose place here is another item's or not a library
/// path; the same item named again once it is. The archived item is here all the same,
/// beside the file coming to its place.
#[test]
fn what_a_copy_s_index_can_t_expect_back_is_skipped() {
    let base = idn_common::testing::TempDir::new("lib-copy-skipped");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("here.mp4"), b"here").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let copy = json!({"items": [
        {"id": "0123456789abcdef", "path": "old.mp4", "size": 4, "mtime": 1000,
            "archived": {"at": 5, "key": "k/old.mp4"}},
        {"id": "1123456789abcdef", "path": "Recordings/Sunday", "size": 9, "mtime": 1000,
            "kind": crate::recording::KIND},
        {"id": "2123456789abcdef", "path": "new.mp4", "size": 4, "mtime": 1000},
    ]});
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    let r = s
        .expect_back(
            &copy,
            &[
                pair("old.mp4", "old.mp4"),
                pair("Recordings/Sunday", "Recordings/Sunday"),
                pair("new.mp4", "here.mp4"),
                pair("new.mp4", "../new.mp4"),
                pair("new.mp4", "new.mp4"),
                pair("new.mp4", "new (2).mp4"),
                pair("gone.mp4", "gone.mp4"),
            ],
        )
        .unwrap();
    assert_eq!((r.expected, r.in_use, r.unknown, r.skipped), (1, 0, 1, 5));
    assert_eq!(r.times, vec![("new.mp4".to_owned(), 1000, 4)]);
    assert_eq!(r.archived, 1);
    assert_eq!(
        s.id_of("old (2).mp4").as_deref(),
        Some("0123456789abcdef"),
        "old.mp4 is taken by the file coming"
    );
}

/// A copy's archived items are items here at once, archived as they were, with their ids,
/// titles, tags, programs' data and places in their sets, beside one that has their place;
/// a look and a reopen keep them. One that is here is left as it is, and so is one whose
/// object something here or in the trash has. With no archive set, their bytes are refused
/// saying so.
#[test]
fn a_copy_s_archived_items_come_back_archived() {
    let base = idn_common::testing::TempDir::new("lib-copy-archived");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("here.mp4"), b"here").unwrap();
    std::fs::write(dir.join("deleted.mp4"), b"deleted").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let here = s.id_of("here.mp4").unwrap();
    let deleted = s.id_of("deleted.mp4").unwrap();
    s.index.lock_ok().items.get_mut(&deleted).unwrap().archived = Some(index::Archived {
        at: 1,
        key: "k/deleted.mp4".into(),
        ..Default::default()
    });
    std::fs::remove_file(dir.join("deleted.mp4")).unwrap();
    s.delete(&deleted, "ann", None).unwrap();
    let (old, beside) = ("0123456789abcdef", "1123456789abcdef");
    let set = "2123456789abcdef";
    let sha = "ab".repeat(32);
    let copy = json!({
        "items": [
            {"id": old, "path": "Sunday/old.mp4", "size": 4, "mtime": 1000, "sha256": sha,
                "title": "The old one", "tags": ["easter"], "kind": "video",
                "data": {"show": {"cue": 7}}, "archived": {"at": 5, "key": "k/old.mp4"}},
            {"id": beside, "path": "here.mp4", "size": 9, "mtime": 1000,
                "archived": {"at": 5, "key": "k/here.mp4"}},
            {"id": here, "path": "elsewhere.mp4", "size": 4, "mtime": 1000,
                "archived": {"at": 5, "key": "k/own.mp4"}},
            {"id": deleted, "path": "deleted.mp4", "size": 7, "mtime": 1000,
                "archived": {"at": 1, "key": "k/deleted.mp4"}},
            {"id": "3123456789abcdef", "path": "deleted too.mp4", "size": 7, "mtime": 1000,
                "archived": {"at": 1, "key": "k/deleted.mp4"}},
            {"id": "4123456789abcdef", "path": "@nas/a.mp4", "size": 7, "mtime": 1000,
                "archived": {"at": 1, "key": "k/nas.mp4"}},
            {"id": "5123456789abcdef", "path": "../a.mp4", "size": 7, "mtime": 1000,
                "archived": {"at": 1, "key": "k/out.mp4"}},
        ],
        "sets": [{"id": set, "name": "Sunday", "rev": 1, "items": [old]}],
        "top_sets": [set],
    });
    let r = s.expect_back(&copy, &[]).unwrap();
    assert_eq!((r.archived, r.expected, r.skipped), (2, 0, 0));
    assert_eq!(s.take_sets(&copy, false).unwrap(), 1);
    // Asked again: nothing doubled.
    assert_eq!(s.expect_back(&copy, &[]).unwrap().archived, 0);
    s.rescan();
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.rescan();
    {
        let ix = s.index.lock_ok();
        assert_eq!(ix.items.len(), 3);
        assert_eq!(ix.trash.len(), 1);
        assert!(ix.trash.contains_key(&deleted));
        let e = &ix.items[old];
        assert_eq!(
            (e.path.as_str(), e.title.as_str(), e.tags.clone()),
            ("Sunday/old.mp4", "The old one", vec!["easter".to_owned()])
        );
        assert_eq!((e.size, e.mtime, e.sha256.as_ref()), (4, 1000, Some(&sha)));
        assert_eq!(e.data_of("show").unwrap()["cue"], 7);
        let a = e.archived.as_ref().unwrap();
        assert_eq!((a.at, a.key.as_str(), a.from_copy), (5, "k/old.mp4", true));
        assert_eq!(ix.items[beside].path, "here (2).mp4");
        assert!(ix.items[&here].archived.is_none());
    }
    assert!(s.item(old).unwrap().archived);
    let op = Caller {
        machine: String::new(),
        fingerprint: String::new(),
        user: "ann".into(),
        role: "operator".into(),
    };
    let sets = crate::sets::request(&s, &op, kinds::SETS, &json!({ "id": set }))
        .unwrap()
        .unwrap();
    assert_eq!(sets["items"], json!([old]));
    let e = s.archived_source(old).unwrap_err();
    assert!(
        e.starts_with(crate::BUCKET_UNREACHABLE) && e.contains("no bucket set"),
        "{e}"
    );
    let e = s.archive_restore(Some(old), None, None).unwrap_err();
    assert!(e.contains("no bucket set"), "{e}");
}

/// An item of the copy that is archived in it and lies deleted here with its file: back as
/// itself, archived; the trash's entry keeps its file under another id.
#[test]
fn a_copy_s_archived_item_deleted_here_with_its_file_comes_back_archived() {
    let base = idn_common::testing::TempDir::new("lib-copy-archived-trash");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let a = s.id_of("a.mp4").unwrap();
    s.delete(&a, "ann", None).unwrap();
    let copy = json!({"items": [{"id": a, "path": "a.mp4", "size": 4, "mtime": 1000,
        "archived": {"at": 5, "key": "k/a.mp4"}}]});
    assert_eq!(s.expect_back(&copy, &[]).unwrap().archived, 1);
    assert!(s.is_archived(&a));
    let trash: Vec<index::Trashed> = s.index.lock_ok().trash();
    assert_eq!(trash.len(), 1);
    assert_ne!(trash[0].entry.id, a);
    let back = s.restore(&trash[0].entry.id).unwrap();
    assert_eq!(back.path, "a (2).mp4");
    assert_eq!(std::fs::read(dir.join("a (2).mp4")).unwrap(), b"aaaa");
}

/// A free place beside a path: never an archived item's (its file is in the bucket), nor
/// a file's on disk; a path that is not a library path answered as it is.
#[test]
fn a_free_place_is_never_an_archived_item_s() {
    let base = idn_common::testing::TempDir::new("lib-free-place");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
    std::fs::write(dir.join("c.mp4"), b"cccc").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let a = s.id_of("a.mp4").unwrap();
    s.index.lock_ok().items.get_mut(&a).unwrap().archived = Some(index::Archived {
        at: 1,
        key: "k/a.mp4".into(),
        ..Default::default()
    });
    std::fs::remove_file(dir.join("a.mp4")).unwrap();
    s.rescan();
    assert_eq!(s.id_of("a.mp4"), Some(a), "archived: kept");
    assert_eq!(s.free_place_for("a.mp4"), "a (2).mp4");
    assert_eq!(s.free_place_for("c.mp4"), "c (2).mp4");
    assert_eq!(s.free_place_for("b.mp4"), "b.mp4");
    assert_eq!(s.free_place_for("Sunday/a.mp4"), "Sunday/a.mp4");
    assert_eq!(s.free_place_for("../a.mp4"), "../a.mp4");
}

/// An item put aside for a copy's file: its file into the trash under a new id
/// (restorable), the item kept aside; the copy's item expected back at its place then
/// takes it over, so the copy's file (another size and time) is that item again, with the
/// copy's title, still in its set. Refused where no item is, or for an archived one.
#[test]
fn an_item_put_aside_comes_back_as_itself_with_a_copy_s_file() {
    let base = idn_common::testing::TempDir::new("lib-put-aside");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("a")).unwrap();
    std::fs::write(dir.join("a/b.wav"), b"the sound here").unwrap();
    std::fs::write(dir.join("a/c.wav"), b"archived").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let x = s.id_of("a/b.wav").unwrap();
    s.set_info(&x, "Here", &["new".into()]).unwrap();
    let op = Caller {
        machine: String::new(),
        fingerprint: String::new(),
        user: "ann".into(),
        role: "operator".into(),
    };
    let ask = |kind, v: Value| crate::sets::request(&s, &op, kind, &v).unwrap().unwrap();
    let set = ask(kinds::SET_MAKE, json!({"name": "Sunday"}))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    ask(
        kinds::SET_ITEMS,
        json!({"id": set, "how": "set", "ids": [x]}),
    );
    // Refused: no item there; an archived one.
    assert!(s.put_aside("a/none.wav", "restore").is_err());
    let c = s.id_of("a/c.wav").unwrap();
    s.index.lock_ok().items.get_mut(&c).unwrap().archived = Some(index::Archived {
        at: 1,
        key: "k/c.wav".into(),
        ..Default::default()
    });
    assert!(
        s.put_aside("a/c.wav", "restore")
            .unwrap_err()
            .contains("archived")
    );
    let old = s.put_aside("a/b.wav", "restore").unwrap();
    assert_ne!(old, x);
    assert!(!dir.join("a/b.wav").exists());
    assert!(s.id_of("a/b.wav").is_none());
    {
        let ix = s.index.lock_ok();
        let t = &ix.trash[&old];
        assert_eq!((t.entry.title.as_str(), t.by.as_str()), ("Here", "restore"));
        assert!(ix.gone.iter().any(|(e, ..)| e.id == x));
        assert!(!ix.trash.contains_key(&x));
    }
    let copy = json!({"items": [{"id": x, "path": "a/b.wav", "size": 16, "mtime": 1_000_000,
        "title": "From the copy", "tags": ["old"], "kind": "sound"}]});
    let r = s
        .expect_back(&copy, &[("a/b.wav".into(), "a/b.wav".into())])
        .unwrap();
    assert_eq!((r.expected, r.in_use), (1, 0));
    put_with_time(&dir, "a/b.wav", b"the copy's sound", 1_000_000);
    s.rescan();
    assert_eq!(s.id_of("a/b.wav"), Some(x.clone()));
    let e = s.index.lock_ok().get(&x).cloned().unwrap();
    assert_eq!((e.title.as_str(), e.size), ("From the copy", 16));
    assert_eq!(ask(kinds::SETS, json!({ "id": set }))["items"], json!([x]));
    // The file that was here: restored from the trash beside it, under its own id.
    let back = s.restore(&old).unwrap();
    assert_eq!(back.path, "a/b (2).wav");
    assert_eq!(
        std::fs::read(dir.join("a/b (2).wav")).unwrap(),
        b"the sound here"
    );
}

/// Files put aside together: what came of each is told in order, one that went with the item
/// it was attached to is nobody's by its turn, and the note made for a stop is gone.
#[test]
fn files_are_put_aside_together() {
    let base = idn_common::testing::TempDir::new("lib-aside-all");
    let dir = base.join("library");
    for f in ["film.mp4", "film.srt", "a.wav", "kept.wav"] {
        put_with_time(&dir, f, f.as_bytes(), 1_000_000);
    }
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let id = |f: &str| s.id_of(f).unwrap();
    let (film, words, a, kept) = (id("film.mp4"), id("film.srt"), id("a.wav"), id("kept.wav"));
    crate::filekinds::attach(&mut s.index.lock_ok(), &words, &film, "subtitle").unwrap();
    s.index.lock_ok().items.get_mut(&kept).unwrap().protected = Some(index::Protected::default());
    let files = [
        ("film.mp4", false),
        ("film.srt", false),
        ("kept.wav", false),
        ("a.wav", true),
        ("none.wav", true),
    ];
    let r = s.put_aside_all(&files, "restore");
    assert_eq!(r.len(), 5);
    assert_eq!(
        (&r[0], &r[1], &r[3], &r[4]),
        (&Some(Ok(())), &None, &Some(Ok(())), &None)
    );
    let refused = r[2].clone().unwrap().unwrap_err();
    assert!(refused.contains("protected"), "{refused}");
    assert!(dir.join("kept.wav").exists() && !dir.join("a.wav").exists());
    {
        let ix = s.index.lock_ok();
        assert!(ix.trash.contains_key(&film) && ix.trash.contains_key(&words));
        assert!(!ix.trash.contains_key(&a) && ix.trash.len() == 3);
        assert!(ix.gone.iter().any(|(e, ..)| e.id == a));
    }
    assert!(!dir.join(META_DIR).join("aside.json").exists());
    // As the index's files have it too.
    s.close().unwrap();
    assert_eq!(Index::load(&dir).unwrap().trash.len(), 3);
}

/// A stop while files are put aside together, before the index is written: at the next open
/// each one moved is listed in the trash, and each not moved is at its place, still itself.
#[test]
fn a_stop_while_files_are_put_aside_loses_none() {
    for moved in 0..=2 {
        let base = idn_common::testing::TempDir::new("lib-aside-stop");
        let dir = base.join("library");
        for (n, f) in ["film.mp4", "film.srt", "a.wav", "b.wav"]
            .iter()
            .enumerate()
        {
            put_with_time(&dir, f, f.as_bytes(), 1_000_000 + n as u64);
        }
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let id = |f: &str| s.id_of(f).unwrap();
        let (film, words, a, b) = (id("film.mp4"), id("film.srt"), id("a.wav"), id("b.wav"));
        s.set_info(&a, "Said here", &[]).unwrap();
        crate::filekinds::attach(&mut s.index.lock_ok(), &words, &film, "subtitle").unwrap();
        s.close().unwrap();
        // The film with its words, then `a`, then the stop: nothing written after the moves.
        let files = [("film.mp4", false), ("a.wav", true), ("b.wav", true)];
        let mut ix = Index::load(&dir).unwrap();
        let (ids, noted) = ix.note_aside(&files, "restore");
        noted.unwrap();
        if moved > 0 {
            ix.delete_in_use(&film, "restore", &film).unwrap();
        }
        if moved > 1 {
            ix.put_aside_as("a.wav", "restore", ids[1].clone()).unwrap();
        }
        drop(ix);
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        assert!(!dir.join(META_DIR).join("aside.json").exists());
        assert_eq!(s.id_of("b.wav"), Some(b));
        assert_eq!(s.id_of("film.mp4"), (moved < 1).then(|| film.clone()));
        assert_eq!(s.id_of("film.srt"), (moved < 1).then(|| words.clone()));
        assert_eq!(s.id_of("a.wav"), (moved < 2).then(|| a.clone()));
        let listed = s.index.lock_ok().trash.len();
        assert_eq!(listed, [0, 2, 3][moved]);
        if moved > 0 {
            // (Its words come back with it.)
            assert_eq!(s.restore(&film).unwrap().path, "film.mp4");
            assert_eq!(std::fs::read(dir.join("film.mp4")).unwrap(), b"film.mp4");
            assert_eq!(s.id_of("film.srt"), Some(words));
        }
        if moved > 1 {
            assert!(s.index.lock_ok().gone.iter().any(|(e, ..)| e.id == a));
            let back = s.restore(&ids[1]).unwrap();
            assert_eq!(
                (back.path.as_str(), back.title.as_str()),
                ("a.wav", "Said here")
            );
            assert_eq!(std::fs::read(dir.join("a.wav")).unwrap(), b"a.wav");
        }
        // Opened again: nothing is taken in twice.
        s.close().unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        assert_eq!(s.index.lock_ok().trash.len(), 0);
    }
}

/// A set changed while a restore's files are still coming keeps the items expected back:
/// they are in it again once their files are here.
#[test]
fn a_set_changed_during_a_restore_keeps_the_items_still_coming() {
    let base = idn_common::testing::TempDir::new("lib-set-coming");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("here.wav"), b"here").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let here = s.id_of("here.wav").unwrap();
    let (coming, never) = ("0123456789abcdef", "1123456789abcdef");
    let set = "2123456789abcdef";
    let copy = json!({
        "items": [{"id": coming, "path": "b.wav", "size": 4, "mtime": 1_000_000}],
        "sets": [{"id": set, "name": "Sunday", "rev": 1, "items": [coming, never]}],
        "top_sets": [set],
    });
    let r = s
        .expect_back(&copy, &[("b.wav".into(), "b.wav".into())])
        .unwrap();
    assert_eq!(r.expected, 1);
    assert_eq!(s.take_sets(&copy, false).unwrap(), 1);
    let op = Caller {
        machine: String::new(),
        fingerprint: String::new(),
        user: "ann".into(),
        role: "operator".into(),
    };
    let ask = |kind, v: Value| crate::sets::request(&s, &op, kind, &v).unwrap().unwrap();
    let v = ask(
        kinds::SET_ITEMS,
        json!({"id": set, "how": "add", "ids": [here]}),
    );
    assert_eq!(v["items"], json!([here]), "only what is here is listed");
    // (One nothing is expected of is let go of, as ever.)
    let kept = s.index.lock_ok().sets[set].items.clone();
    assert!(!kept.iter().any(|i| i == never), "{kept:?}");
    put_with_time(&dir, "b.wav", b"bbbb", 1_000_000);
    s.rescan();
    assert_eq!(s.id_of("b.wav").as_deref(), Some(coming));
    let items = ask(kinds::SETS, json!({ "id": set }))["items"].clone();
    let items: Vec<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(items.len(), 2, "{items:?}");
    assert!(items.contains(&coming) && items.contains(&here.as_str()));
}

/// A restore's items are listed as coming before their files are here, each an item as any
/// other once its files are, and gone from the list at the end when they didn't come; all
/// told on the feed.
#[test]
fn a_restore_s_items_are_listed_as_coming_until_their_files_are_here() {
    let base = idn_common::testing::TempDir::new("lib-coming");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let copy = json!({"items": [
        {"id": "1111111111111111", "path": "Sunday/a.wav", "size": 5, "mtime": 700_000,
            "title": "First", "tags": ["intro"], "kind": "sound"},
        {"id": "2222222222222222", "path": "Sunday/b.wav", "size": 7, "mtime": 700_000,
            "title": "Second", "tags": [], "kind": "sound"},
    ]});
    let pair = |p: &str| (p.to_owned(), p.to_owned());
    s.expect_back(&copy, &[pair("Sunday/a.wav"), pair("Sunday/b.wav")])
        .unwrap();
    assert!(s.catalog().items.is_empty(), "expected is not listed yet");
    assert!(
        s.coming_first(&["1111111111111111".into()]).is_err(),
        "none comes"
    );
    let rescan = || s.local(&json!({"op": "rescan"})).unwrap();
    assert!(rescan().get("coming").is_none(), "no restore runs");
    let (_, at, _) = s.changes(0, Duration::ZERO);
    s.coming_begin(&[("Sunday/a.wav".into(), 5), ("Sunday/b.wav".into(), 7)])
        .unwrap();
    let told = |at: u64| -> (Vec<(&'static str, String)>, u64) {
        let (c, at, _) = s.changes(at, Duration::ZERO);
        (c.iter().map(|c| (c.kind, c.id.clone())).collect(), at)
    };
    let (c, at) = told(at);
    assert_eq!(
        c,
        [
            ("added", "1111111111111111".into()),
            ("added", "2222222222222222".into())
        ]
    );
    let c = s.catalog();
    assert_eq!(c.folders, ["Sunday"]);
    let one = c.item("1111111111111111").unwrap();
    assert_eq!((one.title.as_str(), one.size), ("First", 5));
    let state = one.coming.unwrap();
    assert_eq!((state.owed_files, state.owed_bytes), (1, 5));
    assert_eq!(s.not_here("1111111111111111"), COMING);
    assert_eq!(s.not_here("3333333333333333"), "no such item");
    assert_eq!(s.coming_counts().owed_bytes, 12);
    // First the second; said again, in place of that; an unknown id changes nothing.
    assert_eq!(s.coming_first(&["2222222222222222".into()]), Ok(1));
    assert!(s.coming_turn("Sunday/b.wav") < s.coming_turn("Sunday/a.wav"));
    assert_eq!(s.coming_first(&["1111111111111111".into()]), Ok(1));
    assert!(s.coming_turn("Sunday/a.wav") < s.coming_turn("Sunday/b.wav"));
    let e = s
        .coming_first(&["2222222222222222".into(), "3333333333333333".into()])
        .unwrap_err();
    assert_eq!(e, "no such item: 3333333333333333");
    assert_eq!(s.coming_said(), 2);
    // The first one's file on its way: less is owed, and nothing is told on the feed.
    let (_, before, _) = s.changes(at, Duration::ZERO);
    s.coming_arriving("Sunday/a.wav", Some(3));
    let state = |id: &str| s.item(id).unwrap().coming.unwrap();
    let one = state("1111111111111111");
    assert_eq!((one.owed_files, one.owed_bytes, one.fetching), (1, 2, true));
    assert_eq!(one.to_json()["owed_bytes"], 2);
    assert!(!state("2222222222222222").fetching);
    assert_eq!(s.coming_counts().owed_bytes, 9);
    assert_eq!(
        s.coming_item_at("Sunday/a.wav").as_deref(),
        Some("1111111111111111")
    );
    // One that was left is owed whole again.
    s.coming_arriving("Sunday/a.wav", None);
    let one = state("1111111111111111");
    assert_eq!((one.owed_bytes, one.fetching), (5, false));
    // (Never more than its size.)
    s.coming_arriving("Sunday/a.wav", Some(50));
    assert_eq!(s.coming_counts().owed_bytes, 7);
    assert_eq!(s.changes(at, Duration::ZERO).1, before);
    // The first one's file comes in.
    put_with_time(&dir, "Sunday/a.wav", b"sound", 700_000);
    s.coming_fetched("Sunday/a.wav");
    let one = s.item("1111111111111111").unwrap();
    assert!(one.coming.is_none());
    assert_eq!(s.id_of("Sunday/a.wav").as_deref(), Some("1111111111111111"));
    let n = s.coming_counts();
    assert_eq!((n.items, n.here, n.owed_bytes), (2, 1, 7));
    // A program that reads the index's file is told what isn't in it yet.
    assert_eq!(
        rescan()["coming"],
        json!({"of": 2, "here": 1, "coming": 1, "owed_bytes": 7})
    );
    let (c, at) = told(at);
    assert!(
        c.iter().any(|(_, id)| id == "1111111111111111")
            && !c.iter().any(|(_, id)| id == "2222222222222222")
    );
    // The restore ends without the other, part of it here.
    s.coming_arriving("Sunday/b.wav", Some(6));
    s.coming_end();
    let c = s.catalog();
    assert!(c.item("1111111111111111").is_some() && c.item("2222222222222222").is_none());
    assert!(told(at).0.contains(&("removed", "2222222222222222".into())));
    let n = s.coming_counts();
    assert_eq!((n.here, n.owed_bytes), (1, 7), "still told after the end");
    assert!(rescan().get("coming").is_none(), "none comes any more");
}

/// The check asked for: read in the background, the items put right at its end, its state
/// told; a second changes nothing; refused to a viewer.
#[test]
fn the_check_puts_items_right_in_the_background() {
    let base = idn_common::testing::TempDir::new("lib-check");
    let dir = base.join("library");
    put_with_time(&dir, "a.mp4", b"aaaa", 1_000_000);
    put_with_time(&dir, "b.mp4", b"bbbb", 1_000_000);
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let hashed = || s.index.lock_ok().unhashed().is_empty();
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        hashed
    ));
    let (a, b) = (s.id_of("a.mp4").unwrap(), s.id_of("b.mp4").unwrap());
    s.set_info(&a, "A", &[]).unwrap();
    {
        let mut ix = s.index.lock_ok();
        let (mut x, mut y) = (ix.take(&a).unwrap(), ix.take(&b).unwrap());
        std::mem::swap(&mut x.path, &mut y.path);
        ix.put(x);
        ix.put(y);
    }
    let ask = |v: Value| s.local(&v);
    assert_eq!(ask(json!({"op": "check"})).unwrap()["state"], "none");
    let viewer = json!({"op": "check", "how": "start", "as": {"role": "viewer"}});
    assert!(ask(viewer).is_err());
    assert!(ask(json!({"op": "check", "how": "now"})).is_err());
    let run = || {
        let v = ask(json!({"op": "check", "how": "start"})).unwrap();
        assert_eq!((&v["state"], &v["files"]), (&json!("running"), &json!(2)));
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(10),
            || s.check_status()["state"] == "done"
        ));
        s.check_status()
    };
    let v = run();
    assert_eq!((&v["put_right"], &v["hashed"]), (&json!(2), &json!(2)));
    assert_eq!((&v["new_ids"], &v["kept_aside"]), (&json!(0), &json!(0)));
    assert_eq!((s.id_of("a.mp4"), s.id_of("b.mp4")), (Some(a), Some(b)));
    let v = run();
    assert_eq!((&v["put_right"], &v["skipped"]), (&json!(0), &json!(0)));
    assert_eq!(v["edited"], 0);
    // Edited in place, its size and time kept: the same item, counted.
    let a = s.id_of("a.mp4").unwrap();
    put_with_time(&dir, "a.mp4", b"AAAA", 1_000_000);
    let v = run();
    assert_eq!((&v["edited"], &v["new_ids"]), (&json!(1), &json!(0)));
    assert_eq!(s.id_of("a.mp4").as_deref(), Some(a.as_str()));
    let it = s.item(&a).unwrap();
    assert_eq!(it.title, "A");
    assert_eq!(it.sha256, index::sha256_of(&dir.join("a.mp4"), 0).ok());
    // Stopped when none runs: as it was.
    assert_eq!(s.check_stop()["state"], "done");
}

/// A program on the library's machine is told where an item's file is, by id (one merged
/// into it too) and by library path, those of a folder indexed in place too; never one in the
/// trash, away or outside its folder.
#[test]
fn a_program_here_is_told_where_an_items_file_is() {
    let base = idn_common::testing::TempDir::new("lib-file-here");
    let (dir, disk) = (base.join("library"), base.join("disk"));
    for d in [dir.join("co"), disk.clone()] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(dir.join("co/a.mp4"), b"a video").unwrap();
    std::fs::write(dir.join("away.mp4"), b"one that goes away").unwrap();
    std::fs::write(disk.join("b.mp4"), b"another video").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.add_root("Disk", &disk).unwrap();
    let ask = |v: Value| s.local(&v);
    let a = s.id_of("co/a.mp4").unwrap();
    s.index.lock_ok().put_alias("0a0a0a0a0a0a0a0a", &a);
    for (path, at) in [
        ("co/a.mp4", dir.join("co/a.mp4")),
        ("@Disk/b.mp4", disk.join("b.mp4")),
    ] {
        let id = s.id_of(path).unwrap();
        let file = at.canonicalize().unwrap();
        let told = json!({"id": id, "path": path, "file": file.to_string_lossy()});
        assert_eq!(ask(json!({"op": "file", "id": id})), Ok(told.clone()));
        assert_eq!(ask(json!({"op": "file", "path": path})), Ok(told));
    }
    let merged = ask(json!({"op": "file", "id": "0a0a0a0a0a0a0a0a"})).unwrap();
    assert_eq!(merged["id"], a.as_str());

    let none = Err(NO_SUCH_ITEM.to_owned());
    for v in [
        json!({"op": "file"}),
        json!({"op": "file", "id": "0123456789abcdef"}),
        json!({"op": "file", "path": "co/none.mp4"}),
        json!({"op": "file", "path": "co/../co/a.mp4"}),
        json!({"op": "file", "path": dir.join("co/a.mp4").to_string_lossy()}),
    ] {
        assert_eq!(ask(v.clone()), none, "{v}");
    }
    assert!(ask(json!({"op": "file", "id": a, "folder": "co"})).is_err());
    let away = s.id_of("away.mp4").unwrap();
    std::fs::remove_file(dir.join("away.mp4")).unwrap();
    let e = ask(json!({"op": "file", "id": away})).unwrap_err();
    assert!(e.contains("isn't in the library's folder"), "{e}");
    // A link put in its place since: what it leads to is not the library's.
    #[cfg(unix)]
    {
        let out = base.join("private.mp4");
        std::fs::write(&out, b"not the library's").unwrap();
        std::os::unix::fs::symlink(&out, dir.join("away.mp4")).unwrap();
        assert!(ask(json!({"op": "file", "id": away})).is_err());
    }
    s.delete(&a, "test", None).unwrap();
    assert_eq!(ask(json!({"op": "file", "id": a})), none, "in the trash");
    // Over the site there is no such request.
    let peer = Peer {
        fingerprint: "cd".repeat(32),
        name: "BOOTH".into(),
        kind: "app".into(),
    };
    let asked = json!({"path": "@Disk/b.mp4"}).to_string();
    assert!(
        s.request(&peer, "idn.library.file", asked.as_bytes())
            .is_none()
    );
}

/// A library with one item and a set of it, its facts read, closed again: the item's id.
fn library_on_a_disk(dir: &Path) -> String {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
    let s = LibraryServer::open(dir, "MyLibrary").unwrap();
    let id = s.id_of("Talk.mp4").unwrap();
    {
        let mut facts = s.known.facts.lock_ok();
        let mut ix = s.index.lock_ok();
        let e = ix.get(&id).unwrap();
        facts.insert(id.clone(), (e.size, e.mtime, json!({"duration": 5.0})));
        s.work.facts_changed();
        ix.sets.insert(
            DISK_SET.into(),
            index::Set {
                id: DISK_SET.into(),
                name: "Sunday".into(),
                items: vec![id.clone()],
                ..Default::default()
            },
        );
        ix.top_sets.push(DISK_SET.into());
        s.saved(&ix);
    }
    s.close().unwrap();
    id
}

const DISK_SET: &str = "5e70000000000001";

/// `s` holds the library [`library_on_a_disk`] made.
fn holds_the_disks(s: &LibraryServer, id: &str) {
    assert_eq!(s.id_of("Talk.mp4").as_deref(), Some(id));
    assert!(s.known.facts.lock_ok().contains_key(id), "its facts");
    let ix = s.index.lock_ok();
    assert_eq!(ix.items.len(), 1);
    assert_eq!(ix.sets()[DISK_SET].items, [id.to_owned()]);
}

/// The library's disk mounted after the library opened on its empty folder: the disk's own
/// index is taken in, its items, sets and facts as they were, and still there at the next
/// open.
#[test]
fn a_disk_mounted_after_the_open_keeps_its_library() {
    let base = idn_common::testing::TempDir::new("lib-late-disk");
    let (dir, disk) = (base.join("library"), base.join("disk"));
    let id = library_on_a_disk(&disk);
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let (_, at, _) = s.changes(0, Duration::ZERO);
    std::fs::rename(&dir, base.join("under")).unwrap();
    std::fs::rename(&disk, &dir).unwrap();
    assert!(s.rescan());
    holds_the_disks(&s, &id);
    let (_, _, missed) = s.changes(at, Duration::ZERO);
    assert!(missed, "the catalog is to be read again");
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    holds_the_disks(&s, &id);
}

/// The same with something saved in the folder before its disk was there: neither index is
/// written into the other.
#[test]
fn a_disk_mounted_over_a_saved_index_keeps_its_library() {
    let base = idn_common::testing::TempDir::new("lib-late-disk-saved");
    let (dir, disk) = (base.join("library"), base.join("disk"));
    let id = library_on_a_disk(&disk);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Early.mp4"), b"came in first").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let early = s.id_of("Early.mp4").unwrap();
    std::fs::rename(&dir, base.join("under")).unwrap();
    std::fs::rename(&disk, &dir).unwrap();
    let kept = std::fs::read(dir.join(META_DIR).join(index::INDEX_FILE)).unwrap();
    {
        // A change to the index held: not written over the disk's, nor beside it.
        let mut ix = s.index.lock_ok();
        assert_eq!(ix.folder_now().unwrap(), index::FolderNow::Another);
        ix.items.get_mut(&early).unwrap().title = "First".into();
        assert!(!s.saved_whether(&ix));
        assert!(s.index_unsaved());
        let now = std::fs::read(dir.join(META_DIR).join(index::INDEX_FILE)).unwrap();
        assert!(now == kept);
        assert!(!dir.join(META_DIR).join(index::JOURNAL_FILE).exists());
    }
    s.rescan();
    holds_the_disks(&s, &id);
    assert!(s.item(&early).is_none());
    assert!(!s.index_unsaved(), "written again");
}

/// The library's disk gone while it runs, its folder empty: the items stay, nothing is
/// written there, and all goes on once the disk is back. A file deleted is an item gone, the
/// last one too.
#[test]
fn a_disk_gone_a_while_loses_no_items() {
    let base = idn_common::testing::TempDir::new("lib-disk-gone");
    let (dir, away) = (base.join("library"), base.join("away"));
    let id = library_on_a_disk(&dir);
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    std::fs::rename(&dir, &away).unwrap();
    std::fs::create_dir(&dir).unwrap();
    assert!(!s.rescan());
    assert_eq!(s.id_of("Talk.mp4").as_ref(), Some(&id));
    {
        let mut ix = s.index.lock_ok();
        ix.items.get_mut(&id).unwrap().title = "The talk".into();
        assert!(!s.saved_whether(&ix));
    }
    assert!(!dir.join(META_DIR).join(index::INDEX_FILE).exists());
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::rename(&away, &dir).unwrap();
    s.rescan();
    holds_the_disks(&s, &id);
    assert!(s.saved_whether(&s.index.lock_ok()));
    assert_eq!(
        Index::load(&dir).unwrap().get(&id).unwrap().title,
        "The talk"
    );
    std::fs::remove_file(dir.join("Talk.mp4")).unwrap();
    s.rescan();
    assert!(s.id_of("Talk.mp4").is_none());
}

/// While the library's disk is away, what would change it is refused with `busy`, in one
/// place for the requests and the host's own; what only reads answers from memory. Taken
/// again once the same disk is back.
#[test]
fn changes_wait_for_the_librarys_disk() {
    let base = idn_common::testing::TempDir::new("lib-disk-busy");
    let (dir, away) = (base.join("library"), base.join("away"));
    let id = library_on_a_disk(&dir);
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let peer = Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    let ask = |kind, v: Value| s.request(&peer, kind, v.to_string().as_bytes());
    let titled = |t: &str| ask(kinds::SET, json!({"id": id, "title": t, "tags": []}));
    let new = base.join("New.mp4");
    std::fs::write(&new, b"a new clip").unwrap();
    assert!(matches!(titled("Before"), Some(Reply::Ok(_))));

    std::fs::rename(&dir, &away).unwrap();
    std::fs::create_dir(&dir).unwrap();
    s.rescan();
    assert!(matches!(titled("Lost"), Some(Reply::Error(e)) if e == LIBRARY_AWAY));
    let offer = json!({"name": "New.mp4", "folder": "", "size": 10});
    assert!(matches!(ask(kinds::UPLOAD, offer), Some(Reply::Error(e)) if e == LIBRARY_AWAY));
    let e = s
        .local(&json!({"op": "set", "id": id, "title": "Lost", "tags": []}))
        .unwrap_err();
    assert_eq!(idn_common::code::Refusal::from(e).code, Code::Busy);
    let e = s.import(&new, "", true).unwrap_err();
    assert!(e.to_string().contains(LIBRARY_AWAY), "{e}");
    // Read from memory, and nothing put into the empty folder.
    assert!(matches!(
        ask(kinds::ITEM, json!({"id": id})),
        Some(Reply::Ok(_))
    ));
    assert!(matches!(ask(kinds::CATALOG, json!({})), Some(Reply::Ok(_))));
    assert_eq!(s.item(&id).unwrap().title, "Before");
    let put: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(put.is_empty(), "{put:?}");

    std::fs::remove_dir(&dir).unwrap();
    std::fs::rename(&away, &dir).unwrap();
    s.rescan();
    assert!(matches!(titled("After"), Some(Reply::Ok(_))));
    assert_eq!(Index::load(&dir).unwrap().get(&id).unwrap().title, "After");

    // Gone since the last look: known from the first write that fails.
    std::fs::rename(&dir, &away).unwrap();
    std::fs::create_dir(&dir).unwrap();
    {
        let mut ix = s.index.lock_ok();
        ix.items.get_mut(&id).unwrap().title = "Not written".into();
        assert!(!s.saved_whether(&ix));
    }
    assert!(matches!(titled("Lost"), Some(Reply::Error(e)) if e == LIBRARY_AWAY));
}

/// A file being taken in when the library closes is given up at once, not read to its end:
/// the close doesn't wait for it, and nothing of it is left.
#[test]
fn an_import_ends_when_the_library_closes() {
    let base = idn_common::testing::TempDir::new("lib-close-import");
    let dir = base.join("library");
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    // (Its bytes take minutes to read, and no room on the disk.)
    let big = base.join("Big.mp4");
    std::fs::File::create(&big)
        .unwrap()
        .set_len(1 << 38)
        .unwrap();
    let import = std::thread::spawn({
        let (s, big) = (s.clone(), big.clone());
        move || s.import(&big, "", true).map(|e| e.path)
    });
    std::thread::sleep(Duration::from_millis(300));
    let from = Instant::now();
    s.close().unwrap();
    assert!(from.elapsed() < OPEN_WAIT);
    let e = import.join().unwrap().unwrap_err();
    assert!(e.to_string().contains(LIBRARY_CLOSING), "{e}");
    assert!(big.exists() && !dir.join("Big.mp4").exists());
}

/// A host's direct calls are refused as the requests are while the library's disk is away,
/// and nothing of them is kept; taken once it is back.
#[test]
fn a_hosts_direct_calls_wait_for_the_librarys_disk() {
    let base = idn_common::testing::TempDir::new("lib-disk-direct");
    let (dir, away) = (base.join("library"), base.join("away"));
    let id = library_on_a_disk(&dir);
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let peer = Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    let copy = json!({
        "items": [{"id": "1111111111111111", "path": "New.mp4", "size": 3, "mtime": 1000}],
        "sets": [{"id": "5e70000000000002", "name": "Easter", "rev": 1, "items": []}],
        "top_sets": ["5e70000000000002"],
    });
    let new = [("New.mp4".to_owned(), "New.mp4".to_owned())];
    let side = [format!("{META_DIR}/{FACTS_FILE}")];
    let trash_days = s.space()["trash_days"].clone();
    let title = s.item(&id).unwrap().title;

    std::fs::rename(&dir, &away).unwrap();
    std::fs::create_dir(&dir).unwrap();
    s.rescan();
    let who = Caller::local(&json!({}));
    let ids = std::slice::from_ref(&id);
    let put = b"{\"id\": \"x\", \"file\": \"mix.A.jsonl\"}\n{}";
    let refused = [
        ("set_info", s.set_info(&id, "Lost", &[]).err()),
        ("delete", s.delete(&id, "ann", None).err()),
        ("move_item", s.move_item(&id, "Else", None).err()),
        ("marks", s.marks("show", "add", ids).err()),
        ("add_root", s.add_root("NAS", &base).err()),
        ("remove_root", s.remove_root("NAS").err()),
        ("set_share", s.set_share("NAS", &json!({})).err()),
        ("restore", s.restore(&id).err()),
        ("set_trash_days", s.set_trash_days(3).err()),
        ("set_previews", s.set_previews(&json!({"on": true})).err()),
        (
            "set_backup_switcher_recordings",
            s.set_backup_switcher_recordings(false).err(),
        ),
        ("merge", s.merge(&who, &id, ids, "ann", None, true).err()),
        (
            "replaced_restore",
            s.replaced_restore(&who, "v", crate::merge::Rev::default(), None)
                .err(),
        ),
        ("pin", s.pin(&id, true).err()),
        ("protect", s.protect(&id, true, "ann").err()),
        ("archive", s.archive(Some(&id), None).err()),
        (
            "archive_restore",
            s.archive_restore(Some(&id), None, None).err(),
        ),
        ("archive_rule_now", s.archive_rule_now().err()),
        ("check_start", s.check_start().err()),
        ("recording_put", s.recording_put(&peer, put).err()),
        (
            "recording_hold",
            s.recording_hold(&peer, &json!({"id": "x"})).err(),
        ),
        ("put_aside", s.put_aside("Talk.mp4", "restore").err()),
        (
            "put_aside_all",
            s.put_aside_all(&[("Talk.mp4", true)], "restore")
                .remove(0)
                .and_then(Result::err),
        ),
        ("expect_back", s.expect_back(&copy, &new).err()),
        ("take_sets", s.take_sets(&copy, true).err()),
        (
            "coming_begin",
            s.coming_begin(&[("New.mp4".into(), 3)]).err(),
        ),
        ("side_files_wanted", s.side_files_wanted(&copy, &side).err()),
        ("sidecars_changed", s.sidecars_changed().err()),
    ];
    for (call, why) in refused {
        assert_eq!(why.as_deref(), Some(LIBRARY_AWAY), "{call}");
    }
    // Its last use is only noted, a restore's end only listed.
    s.note_used(&id);
    s.coming_end();
    holds_the_disks(&s, &id);
    assert_eq!(s.item(&id).unwrap().title, title);
    assert_eq!(s.space()["trash_days"], trash_days);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    std::fs::remove_dir(&dir).unwrap();
    std::fs::rename(&away, &dir).unwrap();
    s.rescan();
    s.set_trash_days(3).unwrap();
    assert_eq!(s.marks("show", "add", ids).unwrap().count, 1);
    // Ids no item has are said, the others marked all the same.
    let some = ["made-up".to_owned(), id.to_string()];
    for how in ["add", "set"] {
        let m = s.marks("show", how, &some).unwrap();
        assert_eq!((m.count, &m.unknown[..]), (1, &some[..1]), "{how}");
    }
    let m = s.marks("show", "remove", &some[..1]).unwrap();
    assert_eq!((m.count, &m.unknown[..]), (1, &some[..1]));
    let a = s.marks("nobody", "add", &some[..1]).unwrap();
    assert_eq!((a.count, a.unknown.len()), (0, 1));
    assert_eq!(s.take_sets(&copy, false), Ok(1));
    s.set_info(&id, "After", &[]).unwrap();
    assert_eq!(Index::load(&dir).unwrap().get(&id).unwrap().title, "After");
}

/// Stopped, also twice and by one that goes on holding it, the library ends a long request
/// without waiting for it; closed after that by each that holds it.
#[test]
fn a_stop_ends_a_long_request_and_the_close_follows() {
    let base = idn_common::testing::TempDir::new("lib-stop-import");
    let dir = base.join("library");
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    // (Its bytes take minutes to read, and no room on the disk.)
    let big = base.join("Big.mp4");
    std::fs::File::create(&big)
        .unwrap()
        .set_len(1 << 38)
        .unwrap();
    let import = std::thread::spawn({
        let (s, big) = (s.clone(), big.clone());
        move || {
            let r = s.import(&big, "", true).map(|e| e.path);
            // (By the request's own thread too.)
            s.stop();
            r
        }
    });
    std::thread::sleep(Duration::from_millis(300));
    s.stop();
    s.stop();
    let e = import.join().unwrap().unwrap_err();
    assert!(e.to_string().contains(LIBRARY_CLOSING), "{e}");
    let other = s.clone();
    let closes = std::thread::spawn(move || other.close());
    s.close().unwrap();
    closes.join().unwrap().unwrap();
    LibraryServer::open(&dir, "MyLibrary")
        .unwrap()
        .close()
        .unwrap();
}

/// Work that panics is begun again, and ends when it returns or the library stops.
#[test]
fn work_that_panics_is_begun_again() {
    let stop = AtomicBool::new(false);
    let mut runs = 0;
    kept_running("test", &stop, || {
        runs += 1;
        assert!(runs > 1, "the first run panics");
    });
    assert_eq!(runs, 2);
    assert_eq!(unharmed("test", || 7), Some(7));
}

/// A file moved into the trash that no index lists (a stop before the write): listed there at
/// the next open, as the item it was, and restorable.
#[test]
fn a_file_a_stop_left_in_the_trash_is_listed_there() {
    let base = idn_common::testing::TempDir::new("lib-trash-left");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let a = s.id_of("a.mp4").unwrap();
    s.close().unwrap();
    let trash = dir.join(META_DIR).join(index::TRASH_DIR);
    let unknown = "00000000000000ff";
    for id in [a.as_str(), unknown] {
        std::fs::create_dir_all(trash.join(id)).unwrap();
    }
    std::fs::rename(dir.join("a.mp4"), trash.join(&a).join("a.mp4")).unwrap();
    std::fs::write(trash.join(unknown).join("b.mp4"), b"bb").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    assert!(s.id_of("a.mp4").is_none());
    assert_eq!(s.trash()["items"].as_array().unwrap().len(), 2);
    assert_eq!(s.restore(&a).unwrap().path, "a.mp4");
    assert_eq!(s.restore(unknown).unwrap().path, "b.mp4");
    assert_eq!(std::fs::read(dir.join("a.mp4")).unwrap(), b"aaaa");
}

/// While the index can't be written: said with the space, and changes are refused; taken
/// again once it can be.
#[test]
fn a_library_that_cant_save_says_so_and_takes_no_changes() {
    let base = idn_common::testing::TempDir::new("lib-unsaved");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let a = s.id_of("a.mp4").unwrap();
    s.set_info(&a, "One", &[]).unwrap();
    assert!(s.space()["unsaved"].is_null());
    // A folder in the journal's place: it can't be written.
    let log = dir.join(META_DIR).join(index::JOURNAL_FILE);
    let aside = log.with_extension("log.aside");
    let was = {
        let _ix = s.index.lock_ok();
        let was = std::fs::rename(&log, &aside).is_ok();
        std::fs::create_dir(&log).unwrap();
        was
    };
    // (The write that fails is this one's own.)
    let _ = s.set_info(&a, "Two", &[]);
    assert!(s.space()["unsaved"].is_string());
    assert!(s.set_info(&a, "Three", &[]).is_err());
    {
        let _ix = s.index.lock_ok();
        std::fs::remove_dir(&log).unwrap();
        if was {
            std::fs::rename(&aside, &log).unwrap();
        }
    }
    s.rescan();
    s.set_info(&a, "Four", &[]).unwrap();
    let space = s.space();
    assert!(space["unsaved"].is_null() && space["away"].is_null());
}

/// `s` checks site tokens from now on: what makes them, of the library's own site or
/// (`own` false) of another's.
fn site_tokens(
    s: &LibraryServer,
) -> impl Fn(bool, idn_open_protocol::trust::token::Scope) -> String + use<> {
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims};
    let (key, other) = (KeyFile::generate().unwrap(), KeyFile::generate().unwrap());
    let site = key.fingerprint()[..16].to_owned();
    let (public, name) = (key.public, site.clone());
    s.set_admin_check(
        idn_web::TokenCheck::builder(ADMIN_ENGINE)
            .keys(move || {
                Some(idn_web::SiteKeys {
                    ca_public: public,
                    site: name.clone(),
                    machine: "lib".into(),
                    options: Default::default(),
                })
            })
            .build(),
    );
    move |own, scope| {
        let now = idn_common::epoch::secs();
        let c = Claims::new(&site, "ann", "Ann", ADMIN_ENGINE, "*", scope, now, 600).unwrap();
        token::sign(&c, if own { &key } else { &other }).unwrap()
    }
}

/// A caller's role over the site is its token's: `control` an administrator's, one that
/// only reads a viewer's; without one an operator's.
#[test]
fn a_site_tokens_scope_is_the_callers_role() {
    use idn_open_protocol::trust::token::Scope;
    let base = idn_common::testing::TempDir::new("lib-roles");
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    let token = site_tokens(&s);
    let who = |t: Option<String>| {
        let c = s.caller(&peer(), &json!({"token": t})).unwrap();
        assert_eq!(c.machine, "Presenter");
        (c.role, c.user)
    };
    let is = |role: &str, user: &str| (role.to_owned(), user.to_owned());
    assert_eq!(who(Some(token(true, Scope::Control))), is("admin", "ann"));
    assert_eq!(who(Some(token(true, Scope::Read))), is("viewer", "ann"));
    let bus = Scope::Bus("main".into());
    assert_eq!(who(Some(token(true, bus))), is("viewer", "ann"));
    assert_eq!(who(None), is("operator", ""));
}

/// A fetch is written in the listened-to log with the user of the token it carries; one with
/// none, or with one that isn't good, names nobody and is served all the same.
#[test]
fn a_fetch_names_the_user_of_its_token() {
    use crate::listened::ListenedPick;
    use crate::stream::LibraryStream;
    use idn_open_protocol::trust::token::Scope;
    let base = idn_common::testing::TempDir::new("lib-fetch-user");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.set_listened(true, 30).unwrap();
    let token = site_tokens(&s);
    let id = s.id_of("a.mp4").unwrap();
    let file = format!("{FILE_PREFIX}{id}");
    let (good, theirs) = (token(true, Scope::Read), token(false, Scope::Read));
    for t in [None, Some(theirs.as_str()), Some(good.as_str())] {
        assert!(s.file_for(&peer(), &file, t).unwrap().is_some());
    }
    // A program's own fetch sends the token it was given.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let served = Arc::downgrade(&s);
    std::thread::spawn(move || {
        for c in l.incoming() {
            let (Ok(mut c), Some(s)) = (c, served.upgrade()) else {
                return;
            };
            let _ = s.serve_stream(&peer(), &mut c);
        }
    });
    let dial = move |_bulk: bool| -> io::Result<Box<dyn LibraryStream>> {
        Ok(Box::new(std::net::TcpStream::connect(addr)?))
    };
    let lib = crate::Library::over(dial, Duration::from_secs(5)).unwrap();
    for (t, to) in [(None, "one.mp4"), (Some(good.as_str()), "two.mp4")] {
        lib.set_admin_token(t);
        lib.fetch(&id, &base.join(to), &mut |_, _| {}).unwrap();
    }
    let page = s.listened(&ListenedPick {
        to: u64::MAX,
        limit: 10,
        ..ListenedPick::default()
    });
    let users: Vec<&str> = page.entries.iter().map(|e| e.user.as_str()).collect();
    assert_eq!(users, ["", "", "ann", "", "ann"]);
    assert!(page.entries.iter().all(|e| e.how == "fetch"));
}

/// A token that isn't good (run out, revoked, another engine's or site's, none of ours) is
/// refused with why, never taken as none; so is a good one a library has nothing to check
/// with. Without one the requests pass, and an upload's own token is no site token.
#[test]
fn a_token_that_isnt_good_is_refused() {
    use idn_open_protocol::trust::pki::KeyFile;
    use idn_open_protocol::trust::token::{self, Claims, Scope};
    use idn_open_protocol::trust::{OptionScope, SiteOptions};
    let base = idn_common::testing::TempDir::new("lib-bad-tokens");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let id = s.id_of("a.mp4").unwrap();
    let (key, other) = (KeyFile::generate().unwrap(), KeyFile::generate().unwrap());
    let site = key.fingerprint()[..16].to_owned();
    let now = idn_common::epoch::secs();
    let claims = |engine: &str, at: u64| {
        Claims::new(&site, "ann", "Ann", engine, "*", Scope::Read, at, 600).unwrap()
    };
    let gone = claims(ADMIN_ENGINE, now);
    let mut options = SiteOptions::default();
    options
        .set(
            &OptionScope::Site,
            &token::revoked_key(&gone.jti),
            &(now + 600).to_string(),
            "",
        )
        .unwrap();
    let options = Arc::new(options);
    let signed = |c: &Claims, k: &KeyFile| token::sign(c, k).unwrap();
    let good = signed(&claims(ADMIN_ENGINE, now), &key);
    let refused = |kind: &str, payload: &str| {
        let r = s.request(&peer(), kind, payload.as_bytes());
        matches!(r, Some(Reply::Error(e)) if e.starts_with(LIBRARY_TOKEN))
    };
    let all = |tok: &str| {
        for (kind, v) in [
            (kinds::DELETE, json!({"id": id})),
            (kinds::UPLOAD, json!({"name": "b.mp4", "size": 10})),
            (kinds::RECORDING_HOLD, json!({"id": id, "open": ["x"]})),
            (kinds::CHANGES, json!({"since": 0})),
            (kinds::SETS, json!({})),
            (kinds::HELLO, json!({})),
            (kinds::CATALOG, json!({})),
            (kinds::ITEM, json!({"id": id})),
            (kinds::TRASH, json!({})),
            (kinds::SPACE, json!({})),
            (kinds::ROOTS, json!({})),
            (kinds::MARKS, json!({"how": "list", "holder": "show"})),
        ] {
            let mut v = v;
            v["token"] = json!(tok);
            assert!(refused(kind, &v.to_string()), "{kind}");
        }
        let head = json!({"id": id, "file": "mix.a.jsonl", "token": tok});
        assert!(refused(kinds::RECORDING_PUT, &format!("{head}\n{{}}\n")));
    };
    all(&good); // (nothing to check it with)
    let (public, name) = (key.public, site.clone());
    s.set_admin_check(
        idn_web::TokenCheck::builder(ADMIN_ENGINE)
            .keys(move || {
                Some(idn_web::SiteKeys {
                    ca_public: public,
                    site: name.clone(),
                    machine: "lib".into(),
                    options: options.clone(),
                })
            })
            .build(),
    );
    for bad in [
        signed(&claims(ADMIN_ENGINE, now - 7200), &key),
        signed(&gone, &key),
        signed(&claims("data", now), &key),
        signed(&claims(ADMIN_ENGINE, now), &other),
        "nonsense".to_owned(),
        String::new(),
    ] {
        all(&bad);
    }
    assert!(dir.join("a.mp4").is_file());
    assert!(s.inbound.uploads.lock_ok().is_empty());
    // A good one, and none.
    for v in [json!({"token": good}), json!({})] {
        let r = s.request(&peer(), kinds::CATALOG, v.to_string().as_bytes());
        assert!(matches!(r, Some(Reply::Ok(_))), "the catalog");
    }
    assert_eq!(
        s.caller(&peer(), &json!({"token": good})).unwrap().role,
        "viewer"
    );
    let v = json!({"name": "b.mp4", "size": 10});
    let Some(Reply::Ok(b)) = s.request(&peer(), kinds::UPLOAD, v.to_string().as_bytes()) else {
        panic!("an upload without a token refused")
    };
    let offer: Value = serde_json::from_slice(&b).unwrap();
    let ask = json!({"token": offer["token"]}).to_string();
    let r = s.request(&peer(), kinds::UPLOAD_STATE, ask.as_bytes());
    assert!(matches!(r, Some(Reply::Ok(_))));
    // (Another program's request is not the library's to refuse.)
    let r = s.request(&peer(), "other.kind", br#"{"token": "theirs"}"#);
    assert!(r.is_none());
}

/// Who protected an item is a machine's key and a user, not the name shown: another machine
/// of the same name doesn't unprotect it.
#[test]
fn a_machine_of_the_same_name_doesnt_unprotect() {
    let base = idn_common::testing::TempDir::new("lib-same-name");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let ask = json!({"id": s.id_of("a.mp4").unwrap()}).to_string();
    let same = Peer {
        fingerprint: "g".into(),
        ..peer()
    };
    let go = |p: &Peer, kind| matches!(s.request(p, kind, ask.as_bytes()), Some(Reply::Ok(_)));
    assert!(go(&peer(), kinds::PROTECT));
    // (Kept so through a restart too.)
    let kept = {
        let ix = s.index.lock_ok();
        ix.items.values().next().unwrap().to_json()
    };
    assert_eq!(kept["protected"]["key"], "f");
    assert!(!go(&same, kinds::UNPROTECT));
    assert!(go(&peer(), kinds::UNPROTECT));
    // One protected by the program itself: an administrator's to take off.
    s.protect(&s.id_of("a.mp4").unwrap(), true, "Presenter")
        .unwrap();
    assert!(!go(&peer(), kinds::UNPROTECT));
}

/// A protection kept with no key (a program's on this machine that named nobody) is nobody's:
/// only an administrator takes it off. Those signed in at the Site Manager are told apart by
/// their names, and have their role there.
#[test]
fn a_protection_with_no_key_is_an_administrator_s_to_take_off() {
    let base = idn_common::testing::TempDir::new("lib-no-key");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let id = s.id_of("a.mp4").unwrap();
    let ask = json!({ "id": id }).to_string();
    let go = |p: &Peer, kind| matches!(s.request(p, kind, ask.as_bytes()), Some(Reply::Ok(_)));
    let nobody = Peer {
        fingerprint: String::new(),
        name: "Site Manager".into(),
        kind: "app".into(),
    };
    let (ann, ben) = (site_user("ann", "operator"), site_user("ben", "operator"));
    let boss = site_user("cleo", "admin");
    let here = |op: &str, role: &str| {
        s.local(&json!({"op": op, "id": id, "as": {"role": role}}))
            .is_ok()
    };
    // By a program here, and over the site by a caller with no key.
    for by_program in [true, false] {
        if by_program {
            assert!(here("protect", "admin"));
        } else {
            assert!(go(&nobody, kinds::PROTECT));
        }
        for who in [&nobody, &ann, &peer(), &site_user("", "operator")] {
            assert!(!go(who, kinds::UNPROTECT), "{}", who.name);
        }
        assert!(!here("unprotect", "operator"));
        if by_program {
            assert!(here("unprotect", "admin"));
        } else {
            assert!(go(&boss, kinds::UNPROTECT));
        }
    }
    // One user's isn't another's.
    assert!(go(&ann, kinds::PROTECT));
    let by = s.item(&id).unwrap().protected.unwrap().by;
    assert_eq!(by, "Site Manager (ann)");
    assert!(!go(&ben, kinds::UNPROTECT) && !go(&nobody, kinds::UNPROTECT));
    assert!(!go(&site_user("ann", "viewer"), kinds::UNPROTECT));
    assert!(go(&ann, kinds::UNPROTECT));
    // One in the index with an empty key is nobody's too.
    assert!(go(&ann, kinds::PROTECT));
    let mut kept = s.index.lock_ok().items[&id].to_json();
    assert_eq!(kept["protected"]["key"], "user:ann");
    kept["protected"]["key"] = json!("");
    let read = index::Entry::from_json(&kept).unwrap();
    assert!(read.protected.unwrap().who.is_none());
}

/// Every request that changes something is refused to a viewer, over the site and here, but
/// those that look at the caller's rights themselves; an operator's isn't.
#[test]
fn a_viewer_changes_nothing() {
    use idn_open_protocol::trust::token::Scope;
    let base = idn_common::testing::TempDir::new("lib-viewer");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let token = site_tokens(&s);
    let (id, reader) = (s.id_of("a.mp4").unwrap(), token(true, Scope::Read));
    let refused = |r: Option<Reply>| matches!(r, Some(Reply::Error(e)) if e == LIBRARY_VIEWER);
    // (What each of those that also only tell needs to change something, all in one.)
    let v = |id: &str| {
        json!({"id": id, "folder": "Sunday", "title": "Lost", "how": "start", "add": "NAS",
            "path": "/", "trash_days": 1, "holder": "show", "ids": [id]})
    };
    let kinds: Vec<&str> = kinds::changing()
        .iter()
        .copied()
        .filter(|k| kinds::not_for_viewers(k))
        .collect();
    assert!(kinds.len() > 20 && kinds.contains(&kinds::DELETE));
    for kind in &kinds {
        let mut over = v(&id);
        over["token"] = json!(reader);
        let ask = |v: &Value| s.request(&peer(), kind, v.to_string().as_bytes());
        assert!(refused(ask(&over)), "{kind}");
        // An operator's: answered, or refused for another reason (no such item).
        assert!(!refused(ask(&v("0123456789abcdef"))), "{kind}");
        let mut here = v(&id);
        here["op"] = json!(kind.strip_prefix("idn.library.").unwrap());
        here["as"] = json!({"role": "viewer"});
        assert_eq!(s.local(&here).unwrap_err(), LIBRARY_VIEWER, "{kind}");
    }
    for mut here in [
        json!({"op": "import", "path": "x"}),
        json!({"op": "previews", "on": false}),
        json!({"op": "backup_switcher_recordings", "on": false}),
        json!({"op": "restore", "id": id, "how": "new"}),
    ] {
        here["as"] = json!({"role": "viewer"});
        assert_eq!(s.local(&here).unwrap_err(), LIBRARY_VIEWER, "{here}");
    }
    // A mix version put into a recording says who asks in its first line.
    let head = json!({"id": id, "file": "mix.a.jsonl", "token": reader});
    let r = s.request(
        &peer(),
        kinds::RECORDING_PUT,
        format!("{head}\n{{}}\n").as_bytes(),
    );
    assert!(refused(r));
    // Nothing happened, and reading is a viewer's too.
    // (Its title may be an operator's by now: one of the requests above reads it from the
    // file's name.)
    let it = s.item(&id).unwrap();
    assert_eq!(it.path.as_str(), "a.mp4");
    assert_ne!(it.title.as_str(), "Lost");
    assert!(dir.join("a.mp4").is_file());
    let reads = json!({"op": "trash", "as": {"role": "viewer"}});
    assert!(
        s.local(&reads).unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// What was deleted is listed and brought back by a program on the library's machine, who
/// it acts for said with each request.
#[test]
fn the_trash_is_listed_and_emptied_back_here() {
    let base = idn_common::testing::TempDir::new("lib-local-trash");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let id = s.id_of("a.mp4").unwrap();
    let ask = |mut v: Value| {
        v["as"] = json!({"role": "operator", "user": "ann"});
        s.local(&v)
    };
    ask(json!({"op": "delete", "id": id, "by": "ann"})).unwrap();
    assert_eq!(ask(json!({"op": "trash"})).unwrap()["items"][0]["id"], id);
    let back = ask(json!({"op": "restore", "id": id})).unwrap();
    assert_eq!((&back["id"], &back["path"]), (&json!(id), &json!("a.mp4")));
    let items = ask(json!({"op": "catalog"})).unwrap();
    assert_eq!(items["items"].as_array().unwrap().len(), 1);
    assert!(ask(json!({"op": "changes"})).is_err());
}

/// An indexed folder is taken out, or opened for writing, by the site's administrators only.
#[test]
fn only_administrators_remove_or_share_an_indexed_folder() {
    use idn_open_protocol::trust::token::Scope;
    let base = idn_common::testing::TempDir::new("lib-share-admin");
    let nas = base.join("nas");
    std::fs::create_dir_all(&nas).unwrap();
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    s.add_root("NAS", &nas).unwrap();
    let token = site_tokens(&s);
    let ask = |mut v: Value, token: Option<&str>| {
        if let Some(t) = token {
            v["token"] = json!(t);
        }
        s.request(&peer(), kinds::ROOTS, v.to_string().as_bytes())
    };
    let share = json!({"share": "NAS", "write": true});
    let remove = json!({"remove": "NAS"});
    let before = s.roots();
    let (reader, other) = (token(true, Scope::Read), token(false, Scope::Control));
    for v in [&share, &remove] {
        for t in [None, Some(reader.as_str()), Some(other.as_str())] {
            assert!(matches!(ask(v.clone(), t), Some(Reply::Error(_))), "{v}");
        }
    }
    assert_eq!(s.roots(), before);
    let admin = token(true, Scope::Control);
    assert!(matches!(ask(share, Some(&admin)), Some(Reply::Ok(_))));
    assert_eq!(s.roots()["shares"]["NAS"]["write"], true);
    assert!(matches!(ask(remove, Some(&admin)), Some(Reply::Ok(_))));
    assert!(s.roots()["roots"].as_object().unwrap().is_empty());
}

/// An upload's file is taken from the machine that offered it only, at the size offered.
#[test]
fn only_the_offering_machine_pushes_an_upload() {
    let base = idn_common::testing::TempDir::new("lib-push-whose");
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    let v = json!({"name": "Clip.mp4", "folder": "", "size": 1000});
    let Some(Reply::Ok(b)) = s.request(&peer(), kinds::UPLOAD, v.to_string().as_bytes()) else {
        panic!("an offer refused")
    };
    let v: Value = serde_json::from_slice(&b).unwrap();
    let mut info = FileInfo {
        id: v["file_id"].as_str().unwrap().to_owned(),
        name: "Clip.mp4".into(),
        size: 1000,
        version: "0".repeat(64),
    };
    let other = Peer {
        fingerprint: "g".into(),
        ..peer()
    };
    assert!(s.on_push(&other, &info).is_none());
    info.size = 999;
    assert!(s.on_push(&peer(), &info).is_none());
    info.size = 1000;
    assert!(s.on_push(&peer(), &info).is_some());
}

/// A program here has only files of the uploads folder taken in: not another file of the
/// machine, however its path is written, nor a folder.
#[test]
fn an_import_is_of_the_uploads_folder_alone() {
    let base = idn_common::testing::TempDir::new("lib-import-inside");
    let dir = base.join("library");
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let up = dir.join(META_DIR).join(UPLOADS_DIR);
    std::fs::create_dir_all(up.join("Folder.mp4")).unwrap();
    let (outside, beside) = (base.join("x.mp4"), up.parent().unwrap().join("y.mp4"));
    std::fs::write(&outside, b"another program's").unwrap();
    std::fs::write(&beside, b"the library's own").unwrap();
    let import = |p: &Path| s.local(&json!({"op": "import", "path": p, "folder": ""}));
    assert!(import(&outside).is_err());
    assert!(import(&up.join("../y.mp4")).is_err());
    assert!(import(&up.join("Folder.mp4")).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, up.join("Link.mp4")).unwrap();
        assert!(import(&up.join("Link.mp4")).is_err());
    }
    assert!(outside.is_file() && beside.is_file() && up.join("Folder.mp4").is_dir());
    std::fs::write(up.join("Clip.mp4"), b"some video bytes").unwrap();
    assert_eq!(import(&up.join("Clip.mp4")).unwrap()["path"], "Clip.mp4");
}

/// A link in the library, or in an indexed folder open for writing, that leads out of it:
/// nothing is imported, uploaded, moved or put in the trash through it, nor is a folder made.
#[cfg(unix)]
#[test]
fn nothing_is_written_through_a_link_out_of_the_library() {
    use std::os::unix::fs::symlink;
    let base = idn_common::testing::TempDir::new("lib-links-out");
    let (dir, nas, away) = (base.join("library"), base.join("nas"), base.join("away"));
    std::fs::create_dir_all(&nas).unwrap();
    std::fs::create_dir_all(&away).unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.add_root("NAS", &nas).unwrap();
    s.set_share("NAS", &json!({"write": true})).unwrap();
    let src = base.join("Clip.mp4");
    std::fs::write(&src, b"some video bytes").unwrap();
    let e = s.import(&src, "Good", true).unwrap();
    symlink(&away, dir.join("x")).unwrap();
    symlink(&away, nas.join("x")).unwrap();
    symlink(base.join("nowhere"), dir.join("y")).unwrap();
    // (Bytes the library doesn't hold yet: what it holds is answered with, not imported.)
    let new = base.join("New.mp4");
    std::fs::write(&new, b"more video bytes").unwrap();
    for folder in ["x", "x/new", "y/new"] {
        assert!(s.import(&new, folder, true).is_err(), "{folder}");
    }
    for folder in ["x", "x/new", "@NAS/x", "@NAS/x/new"] {
        assert!(s.move_item(&e.id, folder, None).is_err(), "{folder}");
        assert!(s.index.lock_ok().folder_place(folder).is_err(), "{folder}");
    }
    // A link that stays inside is a folder like another.
    symlink(dir.join("Good"), dir.join("z")).unwrap();
    assert!(s.index.lock_ok().folder_place("z").is_ok());
    // What comes in is written nowhere else either.
    let incoming = dir.join(META_DIR).join(INCOMING_DIR);
    let _ = std::fs::remove_dir_all(&incoming);
    symlink(&away, &incoming).unwrap();
    std::fs::write(&src, b"other video bytes").unwrap();
    assert!(s.import(&src, "Good", true).is_err());
    assert!(std::fs::read_dir(&away).unwrap().next().is_none());
    assert!(!base.join("nowhere").exists());
    drop(s);
    // Nor is a library opened whose own folder is one.
    let other = base.join("other");
    std::fs::create_dir_all(&other).unwrap();
    symlink(&away, other.join(META_DIR)).unwrap();
    assert!(LibraryServer::open(&other, "Lib").is_err());
    assert!(std::fs::read_dir(&away).unwrap().next().is_none());
}

/// Over the site no folder of the system, of the host's own state, or one programs keep their
/// files in is indexed or opened for writing, by an administrator's token either.
#[cfg(unix)]
#[test]
fn the_site_indexes_no_folder_of_the_system_or_the_hosts_own() {
    use idn_open_protocol::trust::token::Scope;
    let base = idn_common::testing::TempDir::new("lib-roots-kept-out");
    let (state, nas) = (base.join("host/state"), base.join("nas"));
    std::fs::create_dir_all(state.join("sites")).unwrap();
    std::fs::create_dir_all(nas.join(".app")).unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&state, &link).unwrap();
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    s.set_kept_out(vec![state.clone()]);
    let admin = site_tokens(&s)(true, Scope::Control);
    let ask = |mut v: Value| {
        v["token"] = json!(admin);
        s.request(&peer(), kinds::ROOTS, v.to_string().as_bytes())
    };
    for p in [
        PathBuf::from("/etc"),
        PathBuf::from("/"),
        state.clone(),
        state.join("sites"),
        base.join("host"),
        link,
        nas.join(".app"),
    ] {
        let Some(Reply::Error(e)) = ask(json!({"add": "No", "path": p})) else {
            panic!("{} indexed", p.display())
        };
        assert!(e.contains("can't be indexed from the site"), "{e}");
    }
    assert!(s.roots()["roots"].as_object().unwrap().is_empty());
    assert!(matches!(
        ask(json!({"add": "NAS", "path": nas})),
        Some(Reply::Ok(_))
    ));
    // One the host's own program indexed is read, not opened for writing.
    s.add_root("Own", &state).unwrap();
    assert!(matches!(
        ask(json!({"share": "Own", "write": true})),
        Some(Reply::Error(_))
    ));
    assert_ne!(s.roots()["shares"]["Own"]["write"], true);
    assert!(matches!(
        ask(json!({"share": "NAS", "write": true})),
        Some(Reply::Ok(_))
    ));
}

/// A share's index file made a pipe nobody writes into: whoever opens it waits.
#[cfg(unix)]
struct HungIndex {
    index: PathBuf,
    kept: PathBuf,
    pipe: PathBuf,
}

#[cfg(unix)]
impl HungIndex {
    /// That of the share `nas`, with `base` for the files meanwhile. `None`: no pipe can be
    /// made here.
    fn of(base: &Path, nas: &Path) -> Option<HungIndex> {
        let (kept, pipe) = (base.join("kept"), base.join("pipe"));
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        if !made.is_ok_and(|m| m.success()) {
            return None;
        }
        let index = nas.join(META_DIR).join("index.cbor");
        std::fs::rename(&index, &kept).unwrap();
        std::fs::rename(&pipe, &index).unwrap();
        Some(HungIndex { index, kept, pipe })
    }

    /// The file back, and the read under way ended.
    fn answer(self) {
        std::fs::rename(&self.index, &self.pipe).unwrap();
        std::fs::rename(&self.kept, &self.index).unwrap();
        // (Opened and closed.)
        let pipe = std::fs::OpenOptions::new().write(true).open(&self.pipe);
        drop(pipe.unwrap());
    }
}

/// The library at `dir` opened, within a few seconds.
fn opened_soon(dir: &Path) -> Arc<LibraryServer> {
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = dir.to_owned();
    std::thread::spawn(move || {
        let _ = tx.send(LibraryServer::open(&dir, "Lib"));
    });
    rx.recv_timeout(Duration::from_secs(15))
        .expect("the library opened while a share hangs")
        .unwrap()
}

/// A library with an indexed folder that hangs, every call on it, opens all the same: the
/// folder is away, changes to it are refused, the library's own items are there. Its items
/// are there, with the same ids, once it answers.
#[test]
fn a_library_opens_while_a_share_hangs() {
    use idn_common::testing::{TempDir, wait_for};
    for shared in [true, false] {
        let base = TempDir::new("lib-open-hangs");
        let (dir, nas) = (base.join("library"), base.join("nas"));
        for (d, f) in [(&dir, "own.mp4"), (&nas, "x.mp4")] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join(f), f).unwrap();
        }
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        s.add_root("NAS", &nas).unwrap();
        s.set_share("NAS", &json!({"write": true, "shared_index": shared}))
            .unwrap();
        let [own, x] = ["own.mp4", "@NAS/x.mp4"].map(|p| s.id_of(p).unwrap());
        s.set_info(&x, "Kept", &[]).unwrap();
        s.close().unwrap();

        let hung = index::reach::hang::hang(&nas);
        let s = opened_soon(&dir);
        assert_eq!(s.roots()["shares"]["NAS"]["away"], "it doesn't answer");
        assert!(s.catalog().item(&own).is_some());
        let other = json!({"shared_index": !shared});
        let why = s.set_share("NAS", &other).unwrap_err();
        assert!(why.starts_with(LIBRARY_FOLDER_AWAY), "{why}");
        assert_eq!(idn_common::code::Refusal::from(why).code, Code::Busy);

        drop(hung);
        wait_for("the share's items", Duration::from_secs(60), || {
            s.roots()["shares"]["NAS"]["away"].is_null()
                && s.item(&x).is_some_and(|i| i.title == "Kept")
        });
        assert_eq!(s.id_of("@NAS/x.mp4").as_deref(), Some(x.as_str()));
        s.close().unwrap();
    }
}

/// So does one with a share that answers, and hangs once its own index is read.
#[cfg(unix)]
#[test]
fn a_library_opens_while_a_shares_index_hangs() {
    use idn_common::testing::{TempDir, skip, wait_for};
    let base = TempDir::new("lib-open-index-hangs");
    let (dir, nas) = (base.join("library"), base.join("nas"));
    std::fs::create_dir_all(&nas).unwrap();
    std::fs::write(nas.join("x.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.add_root("NAS", &nas).unwrap();
    s.set_share("NAS", &json!({"write": true, "shared_index": true}))
        .unwrap();
    let x = s.id_of("@NAS/x.mp4").unwrap();
    wait_for("the share's index", Duration::from_secs(20), || {
        Index::load(&nas).is_ok_and(|ix| ix.get(&x).is_some())
    });
    s.close().unwrap();

    let Some(hung) = HungIndex::of(&base, &nas) else {
        skip("host", "no mkfifo to make a pipe with");
        return;
    };
    let s = opened_soon(&dir);
    assert_eq!(s.roots()["shares"]["NAS"]["away"], "it doesn't answer");
    hung.answer();
    wait_for("the share's items", Duration::from_secs(60), || {
        s.id_of("@NAS/x.mp4").as_deref() == Some(x.as_str())
    });
    s.close().unwrap();
}

/// A share that begins to hang while its index is read: every request is answered meanwhile,
/// the share is said to be away, and changes to its items are taken once it answers again.
#[cfg(unix)]
#[test]
fn a_share_that_hangs_holds_up_no_request() {
    use idn_common::testing::{TempDir, skip, wait_for};
    let base = TempDir::new("lib-share-hangs");
    let (dir, nas) = (base.join("library"), base.join("nas"));
    std::fs::create_dir_all(&nas).unwrap();
    std::fs::write(nas.join("x.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.add_root("NAS", &nas).unwrap();
    s.set_share("NAS", &json!({"write": true, "shared_index": true}))
        .unwrap();
    let x = s.id_of("@NAS/x.mp4").unwrap();
    let holds =
        |holder: &str| Index::load(&nas).is_ok_and(|ix| ix.holders(&x).iter().any(|h| h == holder));
    s.marks("first", "add", std::slice::from_ref(&x)).unwrap();
    wait_for("the share's index", Duration::from_secs(20), || {
        holds("first")
    });

    let Some(hung) = HungIndex::of(&base, &nas) else {
        skip("host", "no mkfifo to make a pipe with");
        return;
    };
    let mut longest = Duration::ZERO;
    let away = || s.roots()["shares"]["NAS"]["away"].clone();
    wait_for("the share said to be away", Duration::from_secs(30), || {
        let t = Instant::now();
        let now = away();
        longest = longest.max(t.elapsed());
        now == "it doesn't answer"
    });
    // (What would change its items is refused at once.)
    let t = Instant::now();
    let e = s
        .marks("second", "add", std::slice::from_ref(&x))
        .unwrap_err();
    assert!(e.starts_with(LIBRARY_FOLDER_AWAY), "{e}");
    longest = longest.max(t.elapsed());
    assert!(longest < Duration::from_secs(2), "{longest:?}");

    hung.answer();
    wait_for("the share back", Duration::from_secs(30), || {
        away().is_null()
    });
    s.marks("second", "add", std::slice::from_ref(&x)).unwrap();
    wait_for("the mark on the share", Duration::from_secs(30), || {
        holds("second")
    });
}

/// An indexed folder whose share is no longer mounted (an empty mount point): said to be away
/// at the first change asked of it, its items' changes refused with `busy` and nothing written
/// there; the library's own items and another folder's are changed as ever. Taken again, with
/// the same ids, once it is back.
#[test]
fn changes_wait_for_an_indexed_folder_that_is_away() {
    use idn_common::testing::{TempDir, wait_for};
    for shared in [true, false] {
        let base = TempDir::new("lib-root-away");
        let (dir, nas, disk) = (base.join("library"), base.join("nas"), base.join("disk"));
        for (d, f) in [(&dir, "own.mp4"), (&nas, "x.mp4"), (&disk, "d.mp4")] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join(f), f).unwrap();
        }
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        s.add_root("NAS", &nas).unwrap();
        s.add_root("DISK", &disk).unwrap();
        s.set_share("NAS", &json!({"write": true, "shared_index": shared}))
            .unwrap();
        let [own, x, d] = ["own.mp4", "@NAS/x.mp4", "@DISK/d.mp4"].map(|p| s.id_of(p).unwrap());
        s.set_info(&x, "Before", &[]).unwrap();
        if shared {
            wait_for("the share's index", Duration::from_secs(20), || {
                Index::load(&nas).is_ok_and(|ix| ix.get(&x).is_some_and(|e| e.title == "Before"))
            });
        }

        let away = base.join("away");
        std::fs::rename(&nas, &away).unwrap();
        std::fs::create_dir(&nas).unwrap();
        let ids = std::slice::from_ref(&x);
        let who = Caller::local(&json!({}));
        let data = json!({"op": "item_data", "id": x, "holder": "show", "data": 1});
        let other = json!({"shared_index": !shared});
        let refused = [
            ("set_info", s.set_info(&x, "Lost", &[]).err()),
            ("marks", s.marks("show", "add", ids).err()),
            ("delete", s.delete(&x, "ann", None).err()),
            ("move out", s.move_item(&x, "", None).err()),
            ("move in", s.move_item(&own, "@NAS", None).err()),
            ("protect", s.protect(&x, true, "ann").err()),
            ("item_data", s.local(&data).err()),
            (
                "merge",
                s.merge(&who, &x, std::slice::from_ref(&own), "ann", None, true)
                    .err(),
            ),
            ("set_share", s.set_share("NAS", &other).err()),
        ];
        for (call, why) in refused {
            let why = why.unwrap_or_default();
            assert!(why.starts_with(LIBRARY_FOLDER_AWAY), "{call}: {why:?}");
            assert_eq!(idn_common::code::Refusal::from(why).code, Code::Busy);
        }
        assert!(s.roots()["shares"]["NAS"]["away"].is_string());
        assert!(s.roots()["shares"]["DISK"]["away"].is_null());
        assert!(s.space()["away"].is_null());
        // The rest goes on, and what names none of its items anew.
        s.set_info(&own, "Own", &[]).unwrap();
        s.set_info(&d, "Disk", &[]).unwrap();
        let m = s.marks("show", "set", &[own.clone(), d.clone()]).unwrap();
        assert_eq!((m.count, m.unknown.len()), (2, 0));
        s.rescan();
        assert_eq!(s.item(&x).unwrap().title, "Before");
        assert_eq!(std::fs::read_dir(&nas).unwrap().count(), 0);

        std::fs::remove_dir(&nas).unwrap();
        std::fs::rename(&away, &nas).unwrap();
        s.set_info(&x, "After", &[]).unwrap();
        assert!(s.roots()["shares"]["NAS"]["away"].is_null());
        assert_eq!(s.id_of("@NAS/x.mp4").as_deref(), Some(x.as_str()));
        s.close().unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        assert_eq!(s.item(&x).unwrap().title, "After");
    }
}

/// A library with an item of its own and the item `x.mp4` of an indexed folder it may write in,
/// whose trash is on the library's own disk (or its own, its index kept on it).
struct HangingShare {
    s: Arc<LibraryServer>,
    own: String,
    x: String,
    nas: PathBuf,
    /// New bytes for the item, on the library's machine.
    new: PathBuf,
    _base: idn_common::testing::TempDir,
}

impl HangingShare {
    fn new(name: &str, shared: bool) -> HangingShare {
        let base = idn_common::testing::TempDir::new(name);
        let (dir, nas, new) = (base.join("library"), base.join("nas"), base.join("new.mp4"));
        for (d, f) in [(&dir, "own.mp4"), (&nas, "x.mp4")] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join(f), f).unwrap();
        }
        std::fs::write(&new, b"the new bytes").unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        s.add_root("NAS", &nas).unwrap();
        s.set_share("NAS", &json!({"write": true, "shared_index": shared}))
            .unwrap();
        let [own, x] = ["own.mp4", "@NAS/x.mp4"].map(|p| s.id_of(p).unwrap());
        s.set_info(&x, "Titled", &["tagged".to_owned()]).unwrap();
        HangingShare {
            s,
            own,
            x,
            nas,
            new,
            _base: base,
        }
    }

    /// The change `what` asked of the share's item.
    fn change(&self, what: &str) -> Result<(), String> {
        let (s, x) = (&self.s, &self.x);
        match what {
            "move" => s.move_item(x, "@NAS/In", None).map(drop),
            "replace" => s
                .replace_from(x, &self.new, crate::merge::Rev::default(), "ann")
                .map(drop),
            "delete" => s.delete(x, "ann", None).map(drop),
            "restore" => s.restore(x).map(drop),
            "give back" => {
                let ix = s.index.lock_ok();
                let v = ix.replaced(Some(x)).first().map(|r| r.id.clone());
                drop(ix);
                let v = json!({"op": "replaced_restore", "id": v});
                s.local(&v).map(drop)
            }
            _ => unreachable!("{what}"),
        }
    }

    /// The change `what` while steps on the share hang, as long as `hung` lasts: refused in
    /// time, the rest of the library going on meanwhile and after. Then the share answers.
    fn refused(&self, what: &str, hung: index::reach::hang::HangingSteps) {
        let most = index::reach::change_wait() + Duration::from_secs(2);
        let others = |title: &str| {
            let t = Instant::now();
            assert!(self.s.item(&self.own).is_some());
            self.s.set_info(&self.own, title, &[]).unwrap();
            t.elapsed()
        };
        std::thread::scope(|scope| {
            let asked = scope.spawn(|| {
                let t = Instant::now();
                (self.change(what), t.elapsed())
            });
            // (Some of these are asked while the change holds the index.)
            while !asked.is_finished() {
                let took = others("Meanwhile");
                assert!(took < most, "{what}: another request took {took:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
            let (r, took) = asked.join().unwrap();
            let why = r.expect_err(what);
            assert!(why.starts_with(LIBRARY_FOLDER_AWAY), "{what}: {why}");
            assert!(took < most, "{what}: refused after {took:?}");
        });
        // (The share still hangs: nothing waits for it again.)
        let took = others("After");
        assert!(took < Duration::from_secs(1), "{what}: {took:?} after it");
        let t = Instant::now();
        let why = self.change(what).unwrap_err();
        assert!(why.starts_with(LIBRARY_FOLDER_AWAY), "{what}: {why}");
        assert!(t.elapsed() < Duration::from_secs(1), "{what} asked again");

        drop(hung);
        idn_common::testing::wait_for("the share back", Duration::from_secs(30), || {
            self.s.rescan();
            self.s.roots()["shares"]["NAS"]["away"].is_null()
        });
    }

    /// The item is at library path `@NAS/REL` with the bytes `bytes`, as the disk has it.
    fn is_at(&self, rel: &str, bytes: &str) {
        let at = format!("@NAS/{rel}");
        assert_eq!(self.s.id_of(&at).as_deref(), Some(self.x.as_str()), "{at}");
        let on_disk = std::fs::read(self.nas.join(rel)).unwrap();
        assert_eq!(on_disk, bytes.as_bytes(), "{at}");
    }
}

/// A share that says it is there and stops answering in the middle of a change: the change is
/// refused in time, no other request waits longer, and once the share answers the item is as
/// it was and the same change is made. (Such a change held the library's index, and with it
/// every request, until the share answered.)
#[test]
fn a_change_whose_share_hangs_is_given_up() {
    let h = HangingShare::new("lib-step-hangs", false);
    let hang = || index::reach::hang::steps(&h.nas);

    h.refused("move", hang());
    h.is_at("x.mp4", "x.mp4");
    h.change("move").unwrap();
    h.is_at("In/x.mp4", "x.mp4");

    h.refused("replace", hang());
    h.is_at("In/x.mp4", "x.mp4");
    h.change("replace").unwrap();
    h.is_at("In/x.mp4", "the new bytes");

    h.refused("delete", hang());
    h.is_at("In/x.mp4", "the new bytes");
    h.change("delete").unwrap();
    assert!(h.s.item(&h.x).is_none());
    assert!(!h.nas.join("In/x.mp4").exists());

    h.refused("restore", hang());
    assert!(h.s.item(&h.x).is_none());
    assert!(!h.nas.join("In/x.mp4").exists());
    h.change("restore").unwrap();
    h.is_at("In/x.mp4", "the new bytes");
}

/// The same with the share hanging at the move itself, which it still makes once it answers:
/// a file moved after all is the same item at its new place, one whose place in the trash is
/// gone by then stays, and new bytes let go of by then change nothing.
#[test]
fn a_move_a_share_makes_late_is_taken_up() {
    use idn_common::testing::wait_for;
    let h = HangingShare::new("lib-move-late", false);
    let hang = || index::reach::hang::moves(&h.nas);

    h.refused("delete", hang());
    h.is_at("x.mp4", "x.mp4");

    h.refused("replace", hang());
    h.is_at("x.mp4", "x.mp4");
    h.change("replace").unwrap();
    h.is_at("x.mp4", "the new bytes");

    h.refused("move", hang());
    wait_for("the item at its new place", Duration::from_secs(30), || {
        h.s.rescan();
        h.s.id_of("@NAS/In/x.mp4").as_deref() == Some(h.x.as_str())
    });
    h.is_at("In/x.mp4", "the new bytes");
    assert!(h.s.id_of("@NAS/x.mp4").is_none());
}

/// Moves made late on a share with a trash of its own: the file of a delete that was refused is
/// in the trash then with what its item had, and is put back from there under the same id; one
/// put back is the item it was, and the trash has it no more. (The first was found gone, with
/// nothing in the trash; the second came in as a new item.)
#[test]
fn a_file_moved_late_into_the_trash_or_out_of_it_keeps_its_item() {
    let h = HangingShare::new("lib-trash-late", true);
    let hang = || index::reach::hang::moves(&h.nas);
    let trashed = || {
        let ix = h.s.index.lock_ok();
        ix.trash
            .get(&h.x)
            .map(|t| (t.entry.title.clone(), t.entry.tags.clone(), t.by.clone()))
    };
    let titled = || {
        let i = h.s.item(&h.x).unwrap();
        assert_eq!((i.title, i.tags), ("Titled".into(), vec!["tagged".into()]));
    };

    h.refused("delete", hang());
    assert!(h.s.item(&h.x).is_none());
    assert!(!h.nas.join("x.mp4").exists());
    let had = ("Titled".into(), vec!["tagged".into()], "ann".into());
    assert_eq!(trashed(), Some(had));
    h.change("restore").unwrap();
    h.is_at("x.mp4", "x.mp4");
    titled();

    h.change("delete").unwrap();
    h.refused("restore", hang());
    h.is_at("x.mp4", "x.mp4");
    titled();
    assert_eq!(trashed(), None);
    h.change("delete").unwrap();
    assert!(trashed().is_some());
}

/// A version's bytes given back while the share hangs are never left under a hidden name, which
/// is cleared away after a week: the version has them still. The bytes the item had, moved into
/// the trash late, are the item's there.
#[test]
fn a_version_given_back_late_keeps_its_bytes() {
    let h = HangingShare::new("lib-version-late", true);
    h.change("replace").unwrap();
    h.is_at("x.mp4", "the new bytes");

    h.refused("give back", index::reach::hang::moves(&h.nas));
    let hidden = std::fs::read_dir(&h.nas).unwrap().flatten();
    let hidden: Vec<_> = hidden
        .map(|f| f.file_name().to_string_lossy().into_owned())
        .filter(|f| f.ends_with(".part"))
        .collect();
    assert_eq!(hidden, Vec::<String>::new());
    assert!(h.s.item(&h.x).is_none());
    h.change("restore").unwrap();
    h.is_at("x.mp4", "the new bytes");
    h.change("give back").unwrap();
    h.is_at("x.mp4", "x.mp4");
}

/// A library that stopped between the move of a file out of the trash and the write of its
/// index: the next open has the item back, with its id, and nothing in the trash.
#[test]
fn a_file_put_back_before_a_stop_is_its_item() {
    let base = idn_common::testing::TempDir::new("lib-back-stop");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"some video bytes").unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let id = s.id_of("a.mp4").unwrap();
    s.set_info(&id, "Titled", &[]).unwrap();
    s.delete(&id, "ann", None).unwrap();
    let at = s.index.lock_ok().trashed_at("a.mp4", &id).join("a.mp4");
    s.close().unwrap();
    std::fs::rename(at, dir.join("a.mp4")).unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    assert_eq!(s.id_of("a.mp4").as_deref(), Some(id.as_str()));
    assert_eq!(s.item(&id).unwrap().title, "Titled");
    assert!(s.index.lock_ok().trash.is_empty());
}
