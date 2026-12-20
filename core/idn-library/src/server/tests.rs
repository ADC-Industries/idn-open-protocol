use super::*;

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
    // The sync's size limit: administrators only over the site, the program beside the
    // keeper too; refused out of bounds, and not changed by a request refused in part;
    // shown in the space.
    for bad in [
        json!({"sync_max_mb": 5}),
        json!({"sync_max_mb": index::SYNC_MAX_MB_MOST + 1, "token": admin}),
        json!({"sync_max_mb": 5, "trash_days": 0, "token": admin}),
    ] {
        assert!(matches!(ask(kinds::SETTINGS, bad), Some(Reply::Error(_))));
    }
    assert_eq!(s.space()["sync_max_mb"], index::SYNC_MAX_MB);
    let Some(Reply::Ok(b)) = ask(kinds::SETTINGS, json!({"sync_max_mb": 0, "token": admin})) else {
        panic!("sync_max_mb refused")
    };
    let sp: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(sp["sync_max_mb"], 0);
    assert_eq!(
        s.local(&json!({"op": "sync_max_mb", "mb": 5})).unwrap(),
        json!({"sync_max_mb": 5})
    );
    assert!(s.local(&json!({"op": "sync_max_mb", "mb": -1})).is_err());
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
    // Here only as an entry and over the sync's size limit (5 MB by now): too big.
    let ix = s.index.lock_ok();
    let mut en = ix.get(&e.id).unwrap().clone();
    (en.away, en.size) = (true, 6 << 20);
    let (meta, facts) = (BTreeMap::new(), BTreeMap::new());
    let it = entry_item(&ix, &en, &meta, &facts).unwrap();
    assert!(it.too_big && it.to_json()["too_big"] == true);
    en.size = 5 << 20;
    assert!(!entry_item(&ix, &en, &meta, &facts).unwrap().too_big);
    (en.away, en.size) = (false, 6 << 20);
    assert!(!entry_item(&ix, &en, &meta, &facts).unwrap().too_big);
    drop(ix);
    drop(s);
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

/// An upload offered and never sent ends after UPLOAD_IDLE without a byte, its place
/// among the uploads (and its room) given back; one whose bytes keep coming stays.
#[test]
fn an_upload_never_sent_ends_once_idle() {
    let base = idn_common::testing::TempDir::new("lib-upload-idle");
    let s = LibraryServer::open(&base.join("library"), "MyLibrary").unwrap();
    let peer = Peer {
        fingerprint: "f".into(),
        name: "Presenter".into(),
        kind: "app".into(),
    };
    let v = json!({"name": "Clip.mp4", "folder": "", "size": 1000});
    let offer = || s.request(&peer, kinds::UPLOAD, v.to_string().as_bytes());
    let mut tokens = Vec::new();
    for _ in 0..256 {
        let Some(Reply::Ok(b)) = offer() else {
            panic!("an offer refused")
        };
        let a: Value = serde_json::from_slice(&b).unwrap();
        tokens.push(a["token"].as_str().unwrap().to_owned());
    }
    assert!(matches!(offer(), Some(Reply::Error(e)) if e.contains("too many")));
    // One arriving: a byte more since it was last looked at.
    {
        let mut ups = s.uploads.lock_ok();
        let u = ups.get_mut(&tokens[0]).unwrap();
        u.state = "receiving";
        u.done.store(1, Ordering::Relaxed);
    }
    s.end_old_uploads(Instant::now() + UPLOAD_IDLE + Duration::from_secs(1));
    let left: Vec<String> = s.uploads.lock_ok().keys().cloned().collect();
    assert_eq!(left, [tokens[0].clone()]);
    assert!(matches!(offer(), Some(Reply::Ok(_))));
    drop(s);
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
        let mut ups = s.uploads.lock_ok();
        let u = ups.get_mut(&token).unwrap();
        *u.stirred.lock_ok() = Instant::now()
            .checked_sub(UPLOAD_STALLED + Duration::from_secs(1))
            .unwrap();
    }
    assert_eq!(offer(&a, 1000), token);
    assert_eq!(at(), ("waiting".to_owned(), Some(500)));

    // The library's own side failing (no room): failed, not cut.
    let full = || own_side(io::Error::from(io::ErrorKind::StorageFull));
    assert!(!is_cut(&full()));
    assert!(is_cut(&io::Error::other("a QUIC stream reset")));
    s.on_received(&info, Err(full()));
    assert_eq!(state()["state"], "failed");
    // A file that isn't the one offered isn't a cut either.
    assert!(!is_cut(&io::Error::from(io::ErrorKind::InvalidData)));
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
/// asked for. `cargo test -p idn-open-protocol --release -- --ignored large_library
/// --nocapture`
#[test]
#[ignore]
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
    s.stop.store(true, Ordering::Relaxed);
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
        s.facts.lock_ok().insert(id, (1, 1, Value::Null));
    }
    s.drop_stale_facts();
    let mut want = vec![a, b];
    want.sort();
    let kept: Vec<String> = s.facts.lock_ok().keys().cloned().collect();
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

/// A stand-in for ffmpeg: writes "copy", or fails as told, or (`hold`) waits until it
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
    s.copies
        .get_or_init(|| Arc::new(Copies::new(&s.dir, s.stop.clone())))
        .set_maker(maker);
    si
}

/// Waits until the prober has read every item's facts.
fn probed_all(s: &LibraryServer) {
    assert!(
        idn_common::testing::wait_until(Duration::from_secs(10), || {
            let facts = s.facts.lock_ok();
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
        s.facts.lock_ok()[&talk].2["proxy"]["state"],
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
    let p = s.facts.lock_ok()[&long].2["proxy"].clone();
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
    s.facts.lock_ok().get_mut(&long).unwrap().2["proxy"]["retry_at"] = json!(1);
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

/// Without ffmpeg on this machine: turning copies on says which program is missing,
/// and so do the settings; none is attempted. (Nothing to check where ffmpeg is.)
#[test]
fn a_missing_ffmpeg_is_named_when_copies_are_turned_on() {
    if idn_common::paths::find_program("ffmpeg", true).is_some() {
        return;
    }
    let base = idn_common::testing::TempDir::new("lib-host-copies-noff");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Talk.mp4"), b"a long talk").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    s.set_prober(test_prober());
    let e = s.make_previews(true).unwrap_err();
    assert!(e.starts_with("no ffmpeg in IDN's programs folder"), "{e}");
    assert_eq!(s.preview_maker(), Some(Err(e.clone())));
    let p = s.space()["previews"].clone();
    assert_eq!(
        (p["made_here"].as_bool(), p["error"].as_str()),
        (Some(true), Some(e.as_str()))
    );
    probed_all(&s);
    std::thread::sleep(Duration::from_millis(1500));
    let id = s.id_of("Talk.mp4").unwrap();
    assert!(proxy_of(&s, &id).is_null());
    // Thumbnails the same: the program named, and none attempted.
    let e = s.make_thumbnails(true).unwrap_err();
    assert!(e.starts_with("no ffmpeg in IDN's programs folder"), "{e}");
    assert_eq!(s.thumbnail_maker(), Some(Err(e.clone())));
    assert_eq!(
        s.space()["thumbnails"],
        json!({"made_here": true, "error": e})
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!s.item(&id).unwrap().thumb);
    assert!(s.facts.lock_ok()[&id].2["thumb"].is_null());
}

/// A stand-in for ffmpeg's thumbnails: writes "jpeg"; counts its runs.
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
    *s.thumb_maker.lock_ok() = Some(maker);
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
        || s.facts.lock_ok().contains_key(&talk) && slow_asks.load(Ordering::SeqCst) == 1
    ));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(slow_asks.load(Ordering::SeqCst), 1, "asked again at once");
    assert!(!s.facts.lock_ok().contains_key(&slow));
    assert_eq!(s.item(&talk).unwrap().duration, Some(60.0));
    assert_eq!(s.item(&slow).unwrap().duration, None);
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

/// Both kinds of sync step, as the library's threads run them (those may run one
/// meanwhile: each kind runs one at a time).
fn sync_round(s: &LibraryServer) {
    s.sync.step(&s.index, &|ix| s.saved(ix)).unwrap();
    s.sync.files_step(&s.index, &|ix| s.saved(ix)).unwrap();
    s.sync.step(&s.index, &|ix| s.saved(ix)).unwrap();
}

/// A delete asked for every campus goes through the requests: taken where it is
/// accepted, kept where it is refused.
#[test]
fn a_delete_for_every_campus_by_request() {
    let base = idn_common::testing::TempDir::new("lib-everywhere");
    let (la, lb, place) = (base.join("north"), base.join("south"), base.join("place"));
    for d in [&la, &lb, &place] {
        std::fs::create_dir_all(d).unwrap();
    }
    let folder = place.to_str().unwrap();
    let a = LibraryServer::open(&la, "North").unwrap();
    let b = LibraryServer::open(&lb, "South").unwrap();
    let top = a
        .local(&json!({"op": "set_make", "name": "Easter"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let make = |name: &str| {
        a.local(&json!({"op": "set_entry_make", "set": top, "kind": "song", "name": name}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (one, two, three) = (make("One"), make("Two"), make("Three"));
    a.local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
        .unwrap();
    b.local(&json!({"op": "sync", "name": "South campus", "folder": folder}))
        .unwrap();
    a.local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    sync_round(&a);
    let st = b
        .local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    assert_eq!(st["sets"][0]["deletes"], "local");
    assert_eq!(st["sets"][0]["everywhere"], "accept");
    sync_round(&b);
    sync_round(&a);
    let has = |s: &LibraryServer, id: &str| s.index.lock_ok().sets[&top].entries.contains_key(id);
    assert!(has(&b, &one) && has(&b, &two) && has(&b, &three));

    // Deleted here alone: kept there. For every campus: gone there too.
    a.local(&json!({"op": "set_entry_delete", "set": top, "ids": [one]}))
        .unwrap();
    a.local(&json!({"op": "set_entry_delete", "set": top, "ids": [two],
            "everywhere": true}))
        .unwrap();
    sync_round(&a);
    sync_round(&b);
    assert!(has(&b, &one), "a delete that stays local crossed");
    assert!(!has(&b, &two), "a delete for every campus did not cross");

    // Refused there: the next one stays.
    assert!(
        b.local(&json!({"op": "sync", "set": top, "everywhere": "sometimes"}))
            .is_err()
    );
    let st = b
        .local(&json!({"op": "sync", "set": top, "everywhere": "refuse"}))
        .unwrap();
    assert_eq!(st["sets"][0]["everywhere"], "refuse");
    assert_eq!(st["sets"][0]["mode"], "both");
    a.local(
        &json!({"op": "set_entry_delete", "set": top, "ids": [three],
            "everywhere": true}),
    )
    .unwrap();
    sync_round(&a);
    sync_round(&b);
    assert!(has(&b, &three), "a refused delete was taken");
    assert!(!has(&a, &three));
}

/// Two libraries syncing a set through a folder, opened in `base`: the set's id.
fn two_syncing(base: &Path) -> (Arc<LibraryServer>, Arc<LibraryServer>, String) {
    let (la, lb, place) = (base.join("north"), base.join("south"), base.join("place"));
    for d in [&la, &lb, &place] {
        std::fs::create_dir_all(d).unwrap();
    }
    let folder = place.to_str().unwrap();
    let a = LibraryServer::open(&la, "North").unwrap();
    let b = LibraryServer::open(&lb, "South").unwrap();
    assert!(
        a.local(&json!({"op": "sync_now"})).is_err(),
        "no place to sync through yet"
    );
    let top = a
        .local(&json!({"op": "set_make", "name": "Easter"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
        .unwrap();
    b.local(&json!({"op": "sync", "name": "South campus", "folder": folder}))
        .unwrap();
    a.local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    (a, b, top)
}

/// Asks each campus in turn for a pass until, twice running, neither has anything to
/// send nor anything on its way in. How many turns it took.
fn settle(a: &LibraryServer, b: &LibraryServer) -> usize {
    let busy = |s: &Value| {
        s["sets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["to_send"] == true || x["fetching"] != 0)
    };
    let mut quiet = 0;
    for turn in 1..=12 {
        let sa = a.sync_now(Duration::from_secs(20)).unwrap();
        let sb = b.sync_now(Duration::from_secs(20)).unwrap();
        quiet = if busy(&sa) || busy(&sb) { 0 } else { quiet + 1 };
        if quiet == 2 {
            return turn;
        }
    }
    panic!("the two campuses never settled");
}

/// `sync_now` runs a pass of each kind at once and answers the sync's state after it;
/// `to_send`, `pending` and `passes` move with the passes; two campuses settle by
/// asking in turn. Refused without a place, and to a viewer.
#[test]
fn sync_now_runs_a_pass_and_reports() {
    let base = idn_common::testing::TempDir::new("lib-sync-now");
    let (a, b, top) = two_syncing(&base);
    let st = a.local(&json!({"op": "sync_now", "wait_s": 20})).unwrap();
    let set = &st["sets"][0];
    assert!(set["passes"].as_u64().unwrap() >= 1, "{set}");
    assert_eq!(set["to_send"], false, "{set}");
    assert_eq!(set["pending"], 0, "{set}");
    let passes = set["passes"].as_u64().unwrap();

    // A change here: pending until a pass sends it.
    a.local(&json!({"op": "set_entry_make", "set": top, "kind": "song", "name": "One"}))
        .unwrap();
    let set = a.sync_status()["sets"][0].clone();
    assert_eq!(set["to_send"], true, "{set}");
    assert!(set["pending"].as_u64().unwrap() >= 1, "{set}");
    let set = a.sync_now(Duration::from_secs(20)).unwrap()["sets"][0].clone();
    assert_eq!(set["to_send"], false, "{set}");
    assert!(set["passes"].as_u64().unwrap() > passes, "{set}");

    // The other campus takes the set; both settle.
    b.local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    settle(&a, &b);
    assert_eq!(b.index.lock_ok().sets[&top].entries.len(), 1);

    // An operator may; a viewer may not.
    let as_role = |role: &str| json!({"op": "sync_now", "as": {"role": role, "user": "desk"}});
    assert!(a.local(&as_role("operator")).is_ok());
    assert!(a.local(&as_role("viewer")).is_err());
}

/// `set_change` refuses the moves the sync can't carry, changing nothing: a synced
/// top-level set under another set, a set of a synced tree out of it. A move inside
/// the tree, and one into it from outside, travel. Its sync stopped, the top moves.
#[test]
fn set_change_refuses_moves_the_sync_cant_carry() {
    let base = idn_common::testing::TempDir::new("lib-sync-moves");
    let (a, b, top) = two_syncing(&base);
    let make = |name: &str, parent: Option<&str>| {
        a.local(&json!({"op": "set_make", "name": name, "parent": parent}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (sub, inner, other) = (
        make("Sub", Some(top.as_str())),
        make("Inner", Some(top.as_str())),
        make("Elsewhere", None),
    );
    let mv =
        |id: &str, parent: Value| a.local(&json!({"op": "set_change", "id": id, "parent": parent}));
    let e = mv(&top, json!(other)).unwrap_err();
    assert!(
        e.contains(
            "\"Easter\" is synced with other campuses as a top-level set; it can't be \
                 moved under another set (stop its sync first)"
        ),
        "{e}"
    );
    let e = mv(&inner, Value::Null).unwrap_err();
    assert!(
        e.contains(
            "\"Inner\" is part of the synced set \"Easter\"; it can only be moved inside it"
        ),
        "{e}"
    );
    assert!(mv(&inner, json!(other)).is_err());
    {
        let ix = a.index.lock_ok();
        assert_eq!(ix.sets[&top].parent, None);
        assert_eq!(ix.sets[&inner].parent.as_deref(), Some(top.as_str()));
        assert!(ix.sets[&top].children.contains(&inner));
    }
    // Inside the tree; into it from outside.
    mv(&inner, json!(sub)).unwrap();
    mv(&other, json!(sub)).unwrap();
    b.local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    settle(&a, &b);
    {
        let ix = b.index.lock_ok();
        assert_eq!(ix.sets[&inner].parent.as_deref(), Some(sub.as_str()));
        assert_eq!(ix.sets[&other].parent.as_deref(), Some(sub.as_str()));
        assert_eq!(ix.sets[&sub].children, vec![inner.clone(), other.clone()]);
        assert_eq!(ix.sets[&top].children, vec![sub.clone()]);
    }
    // Its sync stopped here, the top set moves like any other.
    a.local(&json!({"op": "sync", "set": top, "mode": "off"}))
        .unwrap();
    let shelf = make("Shelf", None);
    mv(&top, json!(shelf)).unwrap();
    assert_eq!(
        a.index.lock_ok().sets[&top].parent.as_deref(),
        Some(shelf.as_str())
    );
}

/// A media item taken out of a synced set with `set_items` is out at this campus
/// only where deletes stay local; with `"everywhere": true` it leaves the set at
/// every campus. `sync_left` lists the first, and `rejoin` takes it back.
#[test]
fn set_items_remove_is_here_only_unless_for_every_campus() {
    let base = idn_common::testing::TempDir::new("lib-out-here");
    let (la, lb, place, files) = (
        base.join("north"),
        base.join("south"),
        base.join("place"),
        base.join("files"),
    );
    for d in [&la, &lb, &place, &files] {
        std::fs::create_dir_all(d).unwrap();
    }
    for f in ["Welcome.mp4", "Outro.mp4"] {
        std::fs::write(files.join(f), f.as_bytes()).unwrap();
    }
    let folder = place.to_str().unwrap();
    let a = LibraryServer::open(&la, "North").unwrap();
    let b = LibraryServer::open(&lb, "South").unwrap();
    b.sync.set_keep_free(0);
    let w = a.import(&files.join("Welcome.mp4"), "", true).unwrap().id;
    let o = a.import(&files.join("Outro.mp4"), "", true).unwrap().id;
    let top = a
        .local(&json!({"op": "set_make", "name": "Easter"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.local(&json!({"op": "set_items", "id": top, "how": "set", "ids": [w, o]}))
        .unwrap();
    a.local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
        .unwrap();
    b.local(&json!({"op": "sync", "name": "South campus", "folder": folder}))
        .unwrap();
    a.local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    sync_round(&a);
    b.local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    let rounds = || {
        for _ in 0..3 {
            sync_round(&b);
            sync_round(&a);
        }
    };
    rounds();
    let items = |c: &LibraryServer| c.index.lock_ok().sets[&top].items.clone();
    assert_eq!(items(&b), vec![w.clone(), o.clone()]);

    let before = crate::sync::now_ms();
    a.local(
        &json!({"op": "set_items", "id": top, "how": "remove", "ids": [o],
            "as": {"user": "ann"}}),
    )
    .unwrap();
    let after = crate::sync::now_ms();
    std::thread::sleep(Duration::from_millis(20));
    rounds();
    assert_eq!(items(&a), vec![w.clone()]);
    assert_eq!(items(&b), vec![w.clone(), o.clone()]);
    let left = a.sync_left(&top).unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(
        (&left[0]["what"], &left[0]["set"], &left[0]["item"]),
        (&json!("set_item"), &json!(top), &json!(o))
    );
    // (Who took it out, and when: the call's, not the pass's.)
    assert_eq!(left[0]["by"], "ann", "{left:?}");
    let at = left[0]["at"].as_u64().unwrap();
    assert!((before..=after).contains(&at), "{before} {at} {after}");
    let key = left[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(a.sync_rejoin(&top, &[key]).unwrap(), 1);
    rounds();
    assert_eq!(items(&a), vec![w.clone(), o.clone()]);
    assert!(a.sync_left(&top).unwrap().is_empty());

    a.local(
        &json!({"op": "set_items", "id": top, "how": "remove", "ids": [o],
            "everywhere": true}),
    )
    .unwrap();
    rounds();
    assert_eq!(items(&a), vec![w.clone()]);
    assert_eq!(items(&b), vec![w.clone()]);
    assert!(a.sync_left(&top).unwrap().is_empty());
    assert!(b.index.lock_ok().get(&o).is_some(), "only out of the set");
    drop(a);
    drop(b);
}

/// Who deleted a thing, and whether for every campus, go with the delete: an item
/// deleted through `local` for every campus goes at the other campus too, listed in
/// `sync_left`'s `deleted` there; an entry deleted here alone stays there, saying who
/// deleted it and that its campus let it go. `everywhere` on an item in no synced set
/// is taken. An entry made or changed says when.
#[test]
fn who_deleted_goes_with_the_delete() {
    let base = idn_common::testing::TempDir::new("lib-deleted-by");
    let (la, lb, place, files) = (
        base.join("north"),
        base.join("south"),
        base.join("place"),
        base.join("files"),
    );
    for d in [&la, &lb, &place, &files] {
        std::fs::create_dir_all(d).unwrap();
    }
    for f in ["Welcome.mp4", "Outro.mp4", "Other.mp4"] {
        std::fs::write(files.join(f), f.as_bytes()).unwrap();
    }
    let folder = place.to_str().unwrap();
    let a = LibraryServer::open(&la, "North").unwrap();
    let b = LibraryServer::open(&lb, "South").unwrap();
    b.sync.set_keep_free(0);
    let w = a.import(&files.join("Welcome.mp4"), "", true).unwrap().id;
    let o = a.import(&files.join("Outro.mp4"), "", true).unwrap().id;
    let other = a.import(&files.join("Other.mp4"), "", true).unwrap().id;
    let top = a
        .local(&json!({"op": "set_make", "name": "Easter"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.local(&json!({"op": "set_items", "id": top, "how": "set", "ids": [w, o]}))
        .unwrap();
    let as_ann = |mut v: Value| {
        v["as"] = json!({"user": "ann"});
        a.local(&v)
    };
    let made =
        as_ann(json!({"op": "set_entry_make", "set": top, "kind": "song", "name": "One"})).unwrap();
    assert!(made["changed"].as_u64().is_some_and(|t| t > 0), "{made}");
    let one = made["id"].as_str().unwrap().to_owned();
    let two = as_ann(json!({"op": "set_entry_make", "set": top, "kind": "song", "name": "Two"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
        .unwrap();
    b.local(&json!({"op": "sync", "name": "South campus", "folder": folder}))
        .unwrap();
    a.local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    sync_round(&a);
    b.local(&json!({"op": "sync", "set": top, "mode": "both"}))
        .unwrap();
    sync_round(&b);
    sync_round(&a);
    assert!(b.index.lock_ok().sets[&top].entries.contains_key(&two));
    assert!(b.index.lock_ok().get(&o).is_some());

    // Changed: a later time, as listed.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let changed =
        as_ann(json!({"op": "set_entry_change", "set": top, "id": one, "name": "One again"}))
            .unwrap();
    assert!(changed["changed"].as_u64() > made["changed"].as_u64());
    let listed = a.local(&json!({"op": "set_entries", "set": top})).unwrap();
    let listed = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == one.as_str())
        .cloned()
        .unwrap();
    assert_eq!(listed["changed"], changed["changed"]);

    // For every campus through `local`; an entry here alone.
    a.local(&json!({"op": "delete", "id": o, "by": "DESK (ann)", "everywhere": true}))
        .unwrap();
    as_ann(json!({"op": "set_entry_delete", "set": top, "ids": [two]})).unwrap();
    sync_round(&a);
    sync_round(&b);
    assert!(
        b.index.lock_ok().get(&o).is_none(),
        "a delete for every campus did not cross"
    );
    let d = b.sync_deleted(&top).unwrap();
    let got = d
        .iter()
        .find(|x| x["id"] == o.as_str())
        .unwrap_or_else(|| panic!("{d:?}"));
    assert_eq!(
        (&got["what"], &got["by"], &got["everywhere"], &got["name"]),
        (
            &json!("item"),
            &json!("DESK (ann)"),
            &json!(true),
            &json!("Outro.mp4")
        )
    );
    assert_eq!(got["campus"], a.sync_status()["campus"]);
    let asked = b.local(&json!({"op": "sync_left", "set": top})).unwrap();
    assert_eq!(asked["deleted"], json!(d));
    // Kept there: who deleted it, not for every campus, its campus let it go.
    assert!(b.index.lock_ok().sets[&top].entries.contains_key(&two));
    let g = b.sync.gone_at(&two).expect("told");
    assert_eq!(
        (&g[0]["by"], &g[0]["everywhere"], &g[0]["kept"]),
        (&json!("ann"), &json!(false), &json!("let_go"))
    );
    let left = a.sync_left(&top).unwrap();
    let mine = left
        .iter()
        .find(|x| x["id"] == two.as_str())
        .unwrap_or_else(|| panic!("{left:?}"));
    assert_eq!(
        (&mine["by"], &mine["everywhere"]),
        (&json!("ann"), &json!(false))
    );

    // For every campus, an item in no synced set: taken, deleted here only.
    a.local(&json!({"op": "delete", "id": other, "by": "DESK (ann)", "everywhere": true}))
        .unwrap();
    assert!(a.index.lock_ok().get(&other).is_none());
}

/// A program hosting its own library drives its sync itself, with no site: through
/// the typed calls and through `local` alike, the campus named and a folder as the
/// place, a set synced, the state read, items pinned and fetched; an operator and a
/// viewer refused what they may not change.
#[test]
fn a_host_drives_its_own_sync() {
    let base = idn_common::testing::TempDir::new("lib-host-sync");
    let (la, lb, place, files) = (
        base.join("north"),
        base.join("south"),
        base.join("place"),
        base.join("files"),
    );
    for d in [&la, &lb, &place, &files] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(files.join("Welcome.mp4"), b"welcome").unwrap();
    std::fs::write(files.join("Outro.mp4"), b"outro").unwrap();
    let folder = place.to_str().unwrap();
    let a = LibraryServer::open(&la, "North").unwrap();
    let b = LibraryServer::open(&lb, "South").unwrap();
    // (The disk's free room not looked at for the files fetched.)
    b.sync.set_keep_free(0);
    // (Imported: hashed at once.)
    let w = a.import(&files.join("Welcome.mp4"), "", true).unwrap().id;
    let o = a.import(&files.join("Outro.mp4"), "", true).unwrap().id;
    let top = a
        .local(&json!({"op": "set_make", "name": "Easter"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.local(&json!({"op": "set_items", "id": top, "how": "set", "ids": [w, o]}))
        .unwrap();

    // The campus named and the folder as the place: through `local` at one, the
    // typed call at the other (on demand there: entries only until asked for).
    let st = a
        .local(&json!({"op": "sync", "name": "North campus", "folder": folder}))
        .unwrap();
    assert_eq!(st["name"], "North campus");
    assert_eq!(st["folder"], folder);
    assert_eq!(st["place"], true);
    let st = b
        .sync_options(Some("South campus"), None, Some(folder), Some(true))
        .unwrap();
    assert_eq!(st["name"], "South campus");
    assert_eq!(st["place"], true);
    assert!(
        b.sync_options(None, None, Some("not/a/full/path"), None)
            .is_err()
    );

    // The set synced: published by the typed call, taken through `local`.
    let st = a.sync_set(&top, "publish").unwrap();
    assert_eq!(st["sets"][0]["set"], top.as_str());
    assert_eq!(st["sets"][0]["mode"], "publish");
    assert!(a.sync_set(&top, "sideways").is_err());
    let st = b
        .local(&json!({"op": "sync", "set": top, "mode": "take"}))
        .unwrap();
    assert_eq!(st["sets"][0]["mode"], "take");
    sync_round(&a);
    sync_round(&b);
    let st = b.local(&json!({"op": "sync"})).unwrap();
    assert_eq!(st["sets"][0]["campuses"][0]["name"], "North campus");
    assert_eq!(b.sync_status()["sets"][0]["set"], top.as_str());
    assert!(b.item(&w).unwrap().away && b.item(&o).unwrap().away);
    assert!(b.item_state(&w).is_none());
    // The place's sets, to choose one to take.
    let p = b.local(&json!({"op": "sync_place"})).unwrap();
    assert_eq!(p["place"], true);
    assert_eq!(p["sets"][0]["set"], top.as_str());
    assert_eq!(p["sets"][0]["name"], "Easter");
    // Each campus in it by name, this one said to be here.
    let campuses = p["sets"][0]["campuses"].as_array().unwrap().clone();
    assert_eq!(campuses.len(), 2, "{campuses:?}");
    let here: Vec<&Value> = campuses.iter().filter(|c| c["here"] == true).collect();
    assert_eq!(here.len(), 1, "{campuses:?}");
    assert_eq!(here[0]["name"], "South campus");
    assert!(
        campuses
            .iter()
            .any(|c| c["name"] == "North campus" && c["here"].is_null()),
        "{campuses:?}"
    );
    assert_eq!(b.sync_in_place().unwrap(), p);

    // Reading is open to all; a viewer changes nothing kept here, an operator not the
    // sets synced nor the options.
    let as_role = |role: &str, mut v: Value| {
        v["as"] = json!({"role": role, "user": "desk"});
        b.local(&v)
    };
    assert_eq!(
        as_role("viewer", json!({"op": "sync"})).unwrap()["sets"][0]["mode"],
        "take"
    );
    assert!(as_role("viewer", json!({"op": "sync_place"})).is_ok());
    let pin = json!({"op": "pins", "holder": "show", "how": "add", "ids": [w]});
    assert_eq!(
        as_role("viewer", pin.clone()).unwrap_err(),
        "a viewer doesn't change what is kept here"
    );
    assert_eq!(
        as_role("viewer", json!({"op": "fetch", "ids": [o]})).unwrap_err(),
        "a viewer doesn't change what is kept here"
    );
    assert_eq!(
        as_role("viewer", json!({"op": "sync_let_go", "set": top})).unwrap_err(),
        "a viewer doesn't change what is kept here"
    );
    assert_eq!(
        as_role("viewer", json!({"op": "choose", "id": w, "take": "mine"})).unwrap_err(),
        "a viewer doesn't change items"
    );
    for role in ["viewer", "operator"] {
        let off = json!({"op": "sync", "set": top, "mode": "off"});
        assert_eq!(as_role(role, off).unwrap_err(), LOCAL_ADMIN_ONLY);
        let opt = json!({"op": "sync", "on_demand": false});
        assert_eq!(as_role(role, opt).unwrap_err(), LOCAL_ADMIN_ONLY);
    }
    let st = b.sync_status();
    assert_eq!(st["sets"][0]["mode"], "take");
    assert_eq!(st["name"], "South campus");

    // An operator pins one item and asks for another: both fetched.
    assert_eq!(as_role("operator", pin).unwrap()["count"], 1);
    assert!(b.pins("show", "nope", &[], &[], &BTreeMap::new()).is_err());
    assert_eq!(
        as_role("operator", json!({"op": "fetch", "ids": [o]})).unwrap()["fetching"],
        1
    );
    sync_round(&b);
    assert!(!b.item(&w).unwrap().away && !b.item(&o).unwrap().away);
    assert!(b.item_state(&w).is_none() && b.item_state(&o).is_none());
    assert_eq!(
        std::fs::read(lb.join("Easter/Welcome.mp4")).unwrap(),
        b"welcome"
    );
    // The typed calls: nothing left to fetch; a pin let go of; no choice waiting.
    assert_eq!(b.fetch_here(std::slice::from_ref(&w)), 0);
    assert_eq!(
        b.pins(
            "show",
            "remove",
            std::slice::from_ref(&w),
            &[],
            &BTreeMap::new()
        )
        .unwrap(),
        0
    );
    assert!(b.choose(&w, true).is_err());
    assert_eq!(
        b.local(&json!({"op": "choose", "id": w, "take": "both"}))
            .unwrap_err(),
        "take: theirs or mine"
    );

    // Let go of on request, by an operator: both files, still listed; a set not
    // synced refused, and a library keeping a full copy lets go of nothing.
    let gone = as_role("operator", json!({"op": "sync_let_go", "set": top})).unwrap();
    assert_eq!(gone, json!({"files": 2, "bytes": 12, "kept": 0}));
    assert!(b.item(&w).unwrap().away && b.item(&o).unwrap().away);
    assert!(!lb.join("Easter/Welcome.mp4").exists());
    assert!(b.sync_let_go(&[], Some("0000000000000000")).is_err());
    assert_eq!(
        a.sync_let_go(&[], None).unwrap_err(),
        "the library keeps a full copy"
    );

    // Stopped: its state forgotten, its items stay.
    let st = b.sync_set(&top, "off").unwrap();
    assert!(st["sets"].as_array().unwrap().is_empty());
    assert!(b.item(&w).is_some());
    assert!(
        b.local(&json!({"op": "nothing"}))
            .unwrap_err()
            .contains("sync, sync_place, sync_now, pins, fetch, choose")
    );
    drop(a);
    drop(b);
}
