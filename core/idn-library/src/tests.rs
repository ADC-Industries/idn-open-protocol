use super::*;

/// The waits before an upload cut is pushed again grow and stay short.
#[test]
fn the_waits_between_pushes_grow_and_stay_short() {
    let waits: Vec<u64> = (0..6).map(|n| retry_wait(n).as_secs()).collect();
    assert_eq!(waits, [1, 2, 4, 8, 8, 8]);
    assert_eq!(retry_wait(u32::MAX), UPLOAD_RETRY_WAIT_MOST);
}

#[test]
fn file_names_made_safe() {
    assert_eq!(
        safe_file_name("../x/Easter.mp4").as_deref(),
        Some("Easter.mp4")
    );
    assert_eq!(safe_file_name("C:\\a\\b?.mp4").as_deref(), Some("b_.mp4"));
    assert_eq!(safe_file_name("take. ").as_deref(), Some("take"));
    assert_eq!(safe_file_name("con.mp4").as_deref(), Some("_con.mp4"));
    assert_eq!(safe_file_name("NUL").as_deref(), Some("_NUL"));
    for gone in ["", ".hidden", "x.mp4.part", "...", "a/"] {
        assert_eq!(safe_file_name(gone), None, "{gone}");
    }
    // At most 200 bytes, cut between characters.
    let s = safe_file_name(&"é".repeat(150)).unwrap();
    assert_eq!(s, "é".repeat(100));
    assert_eq!(safe_file_name(&"a".repeat(300)).unwrap().len(), 200);
}

/// The catalog from the index: lasting ids, titles and tags from the index, IDN
/// Data's facts by id (only for this very file); hidden files and partial downloads
/// left out; the same read beside the keeper ([`server::read_catalog`]).
#[test]
fn a_folder_becomes_a_catalog() {
    let dir = idn_common::testing::TempDir::new("library");
    std::fs::create_dir_all(dir.join("Sunday")).unwrap();
    std::fs::create_dir_all(dir.join("Empty")).unwrap();
    std::fs::write(dir.join("Sunday/Welcome.mp4"), b"video").unwrap();
    std::fs::write(dir.join("Sunday/Welcome.mp4.part"), b"half").unwrap();
    std::fs::write(dir.join("Background.png"), b"png").unwrap();
    std::fs::write(dir.join("notes.txt"), b"not media").unwrap();
    std::fs::write(dir.join(".hidden.mp4"), b"x").unwrap();
    let s = server::LibraryServer::open(&dir, "SERVER").unwrap();
    let c = s.catalog();
    assert_eq!(c.folders, ["Empty", "Sunday"]);
    let mut paths: Vec<&str> = c.items.iter().map(|i| i.path.as_str()).collect();
    paths.sort();
    // (Every file in the library's own folder is an item, of its kind.)
    assert_eq!(paths, ["Background.png", "Sunday/Welcome.mp4", "notes.txt"]);
    assert_eq!(
        c.items
            .iter()
            .find(|i| i.path == "notes.txt")
            .map(|i| i.kind.as_str()),
        Some("document")
    );
    let w = c
        .items
        .iter()
        .find(|i| i.path == "Sunday/Welcome.mp4")
        .unwrap()
        .clone();
    assert_eq!(w.id.len(), 16);
    assert_eq!(
        (w.kind.as_str(), w.folder.as_str(), w.title.as_str(), w.size),
        ("video", "Sunday", "Welcome", 5)
    );
    let b = c
        .items
        .iter()
        .find(|i| i.path == "Background.png")
        .unwrap()
        .id
        .clone();
    // IDN Data's facts for this very file are taken, by id; stale ones aren't.
    let meta = json!({"items": {
        (w.id.clone()): {"size": 5, "modified": w.modified, "duration": 12.5,
                       "width": 1920, "height": 1080, "codec": "h264", "thumb": true,
                       "proxy": {"state": "ready", "size": 3, "height": 540,
                                 "made_for": [540, 1500]}},
        (b.clone()): {"size": 999, "modified": 1, "duration": 3.0}
    }});
    std::fs::write(dir.join(".library/library.json"), meta.to_string()).unwrap();
    let it = s.set_info(&w.id, "Welcome!", &["intro".into()]).unwrap();
    assert_eq!(
        (
            it.title.as_str(),
            it.duration,
            it.width,
            it.thumb,
            it.tags.clone()
        ),
        (
            "Welcome!",
            Some(12.5),
            Some(1920),
            true,
            vec!["intro".to_string()]
        )
    );
    assert_eq!(s.item(&b).unwrap().duration, None);
    // Its preview copy as the catalog tells it (the facts' own fields left out).
    assert_eq!(
        it.proxy.as_ref().map(Proxy::to_json),
        Some(json!({"state": "ready", "size": 3, "height": 540}))
    );
    assert_eq!(s.item(&b).unwrap().proxy, None);
    // Moved: the id, title, tags and facts stay with it.
    let e = s.move_item(&w.id, "Archive", None).unwrap();
    assert_eq!(e.path, "Archive/Welcome.mp4");
    let c = s.catalog();
    let moved = c.item(&w.id).unwrap();
    assert_eq!(
        (moved.title.as_str(), moved.duration, moved.proxy.is_some()),
        ("Welcome!", Some(12.5), true)
    );
    assert_eq!(Catalog::from_json(&c.to_json()).unwrap(), c);
    let text: Value = serde_json::from_slice(&c.to_json_text()).unwrap();
    assert_eq!(text, c.to_json());
    // A program beside the keeper reads the same catalog from the index's file.
    // (Their SHA-256s may not be written yet: compared without.)
    let beside = server::read_catalog(&dir, "SERVER").unwrap();
    let named = |c: &Catalog| -> Vec<(String, String, String)> {
        c.items
            .iter()
            .map(|i| (i.id.clone(), i.path.clone(), i.title.clone()))
            .collect()
    };
    assert_eq!(named(&beside), named(&c));
    assert!(beside.folders.contains(&"Archive".to_owned()));
    // A catalog's item without a path isn't one.
    assert!(Item::from_json(&json!({"id": "0123456789abcdef"})).is_none());
}

/// A library served over loopback streams, each one a connection, as machine
/// "Remote".
fn served(lib: &Arc<server::LibraryServer>) -> impl stream::Dial {
    use std::net::{TcpListener, TcpStream};
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let lib = Arc::downgrade(lib);
    std::thread::spawn(move || {
        for s in l.incoming() {
            let (Ok(mut s), Some(lib)) = (s, lib.upgrade()) else {
                return;
            };
            std::thread::spawn(move || {
                let from = idn_open_protocol::channel::Peer {
                    fingerprint: "ab".repeat(32),
                    name: "Remote".into(),
                    kind: "app".into(),
                };
                let _ = lib.serve_stream(&from, &mut s);
            });
        }
    });
    move |_bulk: bool| -> io::Result<Box<dyn stream::LibraryStream>> {
        Ok(Box::new(TcpStream::connect(addr)?))
    }
}

/// The client's kind filter on the catalog and the changes; a kind said against an
/// older revision (refused), overwritten (what it replaced kept) and given back from
/// that version; an attachment with the same revision style; a fetch kept as the
/// item's last use.
#[test]
fn the_client_filters_by_kind_and_undoes_an_overwrite() {
    let base = idn_common::testing::TempDir::new("lib-client-kinds");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Welcome.mp4"), b"video bytes").unwrap();
    std::fs::write(dir.join("Notes.pdf"), b"%PDF notes").unwrap();
    let server = server::LibraryServer::open(&dir, "MyLibrary").unwrap();
    // (Hashed first: the background's hashing raises revisions.)
    let end = Instant::now() + Duration::from_secs(10);
    while !server.index.lock_ok().unhashed().is_empty() {
        assert!(Instant::now() < end, "never hashed");
        std::thread::sleep(Duration::from_millis(50));
    }
    let lib = Library::over(served(&server), Duration::from_secs(5)).unwrap();
    let (video, pdf) = (
        server.id_of("Welcome.mp4").unwrap(),
        server.id_of("Notes.pdf").unwrap(),
    );
    // Only the kinds asked for; none asked: all.
    let ids = |c: Catalog| -> Vec<String> {
        let mut v: Vec<String> = c.items.into_iter().map(|i| i.id).collect();
        v.sort();
        v
    };
    assert_eq!(
        ids(lib.catalog_of(&["document"]).unwrap()),
        std::slice::from_ref(&pdf)
    );
    assert_eq!(
        ids(lib.catalog_of(&["document", "video"]).unwrap()).len(),
        2
    );
    assert!(lib.catalog_of(&["font"]).unwrap().items.is_empty());
    assert_eq!(ids(lib.catalog().unwrap()).len(), 2);
    let (_, since, _) = lib.changes(0, Duration::ZERO).unwrap();
    lib.set_info(&video, "Welcome", &[]).unwrap();
    lib.set_info(&pdf, "Notes", &[]).unwrap();
    let about = |ch: &[Change]| -> Vec<String> { ch.iter().map(|c| c.id.clone()).collect() };
    let (ch, _, _) = lib
        .changes_of(since, Duration::ZERO, &["document"])
        .unwrap();
    assert_eq!(about(&ch), std::slice::from_ref(&pdf));
    let (ch, _, _) = lib.changes(since, Duration::ZERO).unwrap();
    assert_eq!(about(&ch), [video.clone(), pdf.clone()]);

    // A kind said against an older revision: refused; overwriting it: done, the kind
    // it replaced kept, and given back from there.
    let rev = lib.item(&pdf).unwrap().rev;
    let e = lib
        .set_kind(&pdf, "package", Rev::seen(rev - 1))
        .unwrap_err();
    assert!(e.to_string().starts_with(index::CHANGED_ELSEWHERE), "{e}");
    let over = Rev {
        rev: Some(rev - 1),
        overwrite: true,
    };
    assert_eq!(lib.set_kind(&pdf, "package", over).unwrap().kind, "package");
    let v = lib.replaced(Some(pdf.as_str())).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(
        (v[0].what.as_str(), v[0].of.as_str(), v[0].by.as_str()),
        ("item", pdf.as_str(), "Remote")
    );
    assert_eq!(v[0].was["kind"], "document");
    let back = Item::from_json(&lib.replaced_restore(&v[0].id).unwrap()).unwrap();
    assert_eq!(
        (back.id.as_str(), back.kind.as_str()),
        (pdf.as_str(), "document")
    );
    let v = lib.replaced(None).unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].was["kind"], "package");
    // Attached and detached with the revision seen, the same style.
    let it = lib
        .attach(&pdf, &video, "notes", Rev::seen(back.rev))
        .unwrap();
    assert_eq!(it.attached_to.as_deref(), Some(video.as_str()));
    assert!(lib.detach(&pdf, Rev::seen(back.rev)).is_err());
    assert!(
        lib.detach(&pdf, Rev::default())
            .unwrap()
            .attached_to
            .is_none()
    );

    // A fetch: the item's last use.
    assert_eq!(lib.item(&video).unwrap().used, 0);
    lib.fetch(&video, &base.join("copy.mp4"), &mut |_, _| {})
        .unwrap();
    assert!(lib.item(&video).unwrap().used > 0);
    drop(lib);
    drop(server);
}

/// A fetch stopped on its way leaves no file; the next one brings it whole.
#[test]
fn a_fetch_ends_when_told() {
    let base = idn_common::testing::TempDir::new("lib-client-stop");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Notes.pdf"), b"%PDF notes").unwrap();
    let server = server::LibraryServer::open(&dir, "MyLibrary").unwrap();
    let lib = Library::over(served(&server), Duration::from_secs(5)).unwrap();
    let id = lib.catalog().unwrap().items[0].id.clone();
    let to = base.join("copy.pdf");
    assert!(lib.fetch_until(&id, &to, &|| true, &mut |_, _| {}).is_err());
    assert!(!to.exists());
    lib.fetch_until(&id, &to, &|| false, &mut |_, _| {})
        .unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), b"%PDF notes");
}

/// A recording read from another machine: its facts, its files, one file fetched by
/// its path in it, never one outside it.
#[test]
fn a_recording_read_from_another_machine() {
    let base = idn_common::testing::TempDir::new("lib-client-recording");
    let dir = base.join("library");
    let rec = recording::fake(&dir, "Sunday", 4800);
    std::fs::write(dir.join("Notes.pdf"), b"%PDF notes").unwrap();
    let server = server::LibraryServer::open(&dir, "MyLibrary").unwrap();
    let lib = Library::over(served(&server), Duration::from_secs(5)).unwrap();
    let c = lib.catalog_of(&[recording::KIND]).unwrap();
    assert_eq!(c.items.len(), 1);
    let (id, facts) = (c.items[0].id.clone(), c.items[0].recording.clone().unwrap());
    assert_eq!(
        (facts["rate"].as_u64(), facts["format"].as_str()),
        (Some(48_000), Some("float32"))
    );
    assert_eq!(lib.item(&id).unwrap().recording, Some(facts));
    assert_eq!(
        lib.recording(&id).unwrap()["recording"]["tracks"][1]["name"],
        "Keys"
    );
    let vox = std::fs::read(rec.join("01 Vox.wav")).unwrap();
    let files = lib.recording_files(&id).unwrap();
    assert!(files.contains(&("01 Vox.wav".to_owned(), vox.len() as u64)));
    assert!(files.iter().any(|(f, _)| f == recording::SESSION));
    let to = base.join("copy/01 Vox.wav");
    lib.recording_fetch(&id, "01 Vox.wav", &to, &mut |_, _| {})
        .unwrap();
    assert_eq!(std::fs::read(&to).unwrap(), vox);
    for bad in ["../Notes.pdf", "/etc/passwd", "nothing.wav"] {
        let to = base.join("bad");
        assert!(
            lib.recording_fetch(&id, bad, &to, &mut |_, _| {}).is_err(),
            "{bad}"
        );
    }
    let pdf = server.id_of("Notes.pdf").unwrap();
    assert!(lib.recording(&pdf).is_err());
    assert!(
        lib.recording_fetch(&pdf, "x", &base.join("bad"), &mut |_, _| {})
            .is_err()
    );
    // Each file's time is said, for a reader following it.
    let v = lib.recording(&id).unwrap();
    assert!(
        v["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["mtime_ms"].as_u64().is_some_and(|t| t > 0)),
        "{v}"
    );
    // A mix version put back into it; nothing else, and only into a recording.
    let mix = b"{\"at\": 0, \"rate\": 48000, \"base\": \"moves.jsonl\", \"version\": \"follow\"}\n";
    lib.recording_put(&id, "mix.follow.jsonl", mix).unwrap();
    assert_eq!(std::fs::read(rec.join("mix.follow.jsonl")).unwrap(), mix);
    assert!(
        lib.recording_files(&id)
            .unwrap()
            .contains(&("mix.follow.jsonl".to_owned(), mix.len() as u64))
    );
    for bad in [
        "session.json",
        "../mix.a.jsonl",
        "mix.a/b.jsonl",
        "01 Vox.wav",
    ] {
        assert!(lib.recording_put(&id, bad, b"x").is_err(), "{bad}");
    }
    assert_ne!(std::fs::read(rec.join("01 Vox.wav")).unwrap(), b"x");
    assert!(lib.recording_put(&pdf, "mix.a.jsonl", b"x").is_err());
    // The library's own check, without the client's: a request that says a bad name,
    // no line end, or too many bytes is refused.
    let peer = idn_open_protocol::channel::Peer {
        fingerprint: "AB".into(),
        name: "BOOTH".into(),
        kind: "app".into(),
    };
    let put = |head: Value, body: &[u8]| {
        let mut p = head.to_string().into_bytes();
        p.push(b'\n');
        p.extend_from_slice(body);
        server.recording_put(&peer, &p)
    };
    assert!(put(json!({"id": &id, "file": "mix.b.jsonl"}), b"ok").is_ok());
    assert!(put(json!({"id": &id, "file": "markers.json"}), b"{}").is_err());
    let big = vec![b' '; recording::PUT_MAX as usize + 1];
    assert!(put(json!({"id": &id, "file": "mix.b.jsonl"}), &big).is_err());
    assert_eq!(std::fs::read(rec.join("mix.b.jsonl")).unwrap(), b"ok");
    assert!(server.recording_put(&peer, b"{\"id\": 1}").is_err());
    // An edit list open on one machine is that machine's alone: a second one is
    // told who has it, and nothing of the list is taken from it meanwhile.
    let stage = idn_open_protocol::channel::Peer {
        fingerprint: "CD".into(),
        name: "STAGE".into(),
        kind: "app".into(),
    };
    let put_from = |who: &idn_open_protocol::channel::Peer, head: Value, body: &[u8]| {
        let mut p = head.to_string().into_bytes();
        p.push(b'\n');
        p.extend_from_slice(body);
        server.recording_put(who, &p)
    };
    let cut = json!({"id": &id, "file": "edit.cut.json"});
    let v = put_from(&peer, cut.clone(), b"one").unwrap();
    let first = json!({"bytes": 3, "mtime_ms": v["mtime_ms"]});
    let hold = |who: &idn_open_protocol::channel::Peer, open: Value| {
        server
            .recording_hold(who, &json!({"id": &id, "open": open}))
            .unwrap()
    };
    let v = hold(&peer, json!(["cut"]));
    assert_eq!(
        v["held"],
        json!([{"name": "cut", "by": "BOOTH", "mine": true}])
    );
    let v = hold(&stage, json!(["cut"]));
    assert_eq!(
        v["held"],
        json!([{"name": "cut", "by": "BOOTH", "mine": false}])
    );
    assert_eq!(recording::held_by(&rec, "cut").as_deref(), Some("BOOTH"));
    let e = put_from(&stage, cut.clone(), b"stage's").unwrap_err();
    assert!(e.contains("is open on BOOTH"), "{e}");
    let mut out = cut.clone();
    out["remove"] = json!(true);
    assert!(put_from(&stage, out, b"").is_err());
    assert!(put_from(&peer, cut.clone(), b"two!").is_ok());
    // The mark is the library's own: never listed, read or put.
    assert!(
        !lib.recording_files(&id)
            .unwrap()
            .iter()
            .any(|(f, _)| f.ends_with(".held"))
    );
    assert!(put_from(&peer, json!({"id": &id, "file": "edit.cut.held"}), b"{}").is_err());
    // A desk's question to its Node is its machine's own too.
    recording::ask(&rec, "cut").unwrap();
    recording::ask(&rec, "a-b_2").unwrap();
    assert_eq!(recording::asked(&rec), ["a-b_2", "cut"]);
    assert!(recording::ask_waiting(&rec, "cut"));
    assert!(
        !lib.recording_files(&id)
            .unwrap()
            .iter()
            .any(|(f, _)| f.ends_with(".ask"))
    );
    assert!(recording::file_in(&rec, "edit.cut.ask").is_none());
    assert!(put_from(&peer, json!({"id": &id, "file": "edit.cut.ask"}), b"").is_err());
    recording::ask_done(&rec, "cut");
    recording::ask_done(&rec, "a-b_2");
    assert!(recording::asked(&rec).is_empty() && !recording::ask_waiting(&rec, "cut"));
    // Let go (named no more): free again, the mark gone.
    let v = hold(&peer, json!([]));
    assert_eq!(v["held"], json!([]));
    assert_eq!(recording::held_by(&rec, "cut"), None);
    // Two users of the Site Manager are two, and a caller with no key holds nothing.
    let ann = server::site_user("ann", "operator");
    let ben = server::site_user("ben", "operator");
    let nobody = idn_open_protocol::channel::Peer {
        fingerprint: String::new(),
        name: "Site Manager".into(),
        kind: "app".into(),
    };
    assert_eq!(hold(&nobody, json!(["cut"]))["held"], json!([]));
    assert_eq!(hold(&ann, json!(["cut"]))["held"][0]["mine"], true);
    let theirs = json!([{"name": "cut", "by": "Site Manager (ann)", "mine": false}]);
    assert_eq!(hold(&ben, json!(["cut"]))["held"], theirs);
    assert_eq!(hold(&ben, json!([]))["held"], theirs);
    assert_eq!(hold(&nobody, json!([]))["held"], theirs);
    assert!(put_from(&ben, cut.clone(), b"ben's").is_err());
    assert!(put_from(&nobody, cut.clone(), b"whose?").is_err());
    assert_eq!(hold(&ann, json!([]))["held"], json!([]));
    // A copy made from another one than the library has now is not written over it.
    let mut stale = cut.clone();
    stale["was"] = first;
    let e = put_from(&stage, stale.clone(), b"from the first").unwrap_err();
    assert!(e.contains(recording::CHANGED_SINCE), "{e}");
    stale["remove"] = json!(true);
    assert!(put_from(&stage, stale, b"").is_err());
    assert_eq!(std::fs::read(rec.join("edit.cut.json")).unwrap(), b"two!");
    let (b, ms) = recording::stamp(&rec, "edit.cut.json").unwrap();
    let mut fresh = cut.clone();
    fresh["was"] = json!({"bytes": b, "mtime_ms": ms});
    assert!(put_from(&stage, fresh, b"from the second").is_ok());
    let mut new = json!({"id": &id, "file": "edit.new.json", "was": null});
    assert!(put_from(&stage, new.clone(), b"made here").is_ok());
    assert!(put_from(&stage, new.clone(), b"made twice").is_err());
    new["file"] = json!("edit.cut.json");
    assert!(put_from(&stage, new, b"over one there").is_err());
    // A list a desk on the library's own machine has open (its lock held) is that
    // desk's; a lock a stopped desk left behind holds nothing.
    let lock = std::fs::File::create(rec.join("edit.cut.lock")).unwrap();
    assert!(recording::locked(&rec).is_empty());
    assert!(put_from(&stage, cut.clone(), b"free").is_ok());
    lock.try_lock().unwrap();
    assert_eq!(recording::locked(&rec), ["cut"]);
    assert!(put_from(&stage, cut.clone(), b"held here").is_err());
    let v = hold(&stage, json!(["cut"]));
    assert_eq!(v["held"][0]["mine"], false, "{v}");
    drop(lock);
    assert!(put_from(&stage, cut, b"free again").is_ok());
    drop(lib);
    drop(server);
}

/// The library's refusals, which come as text alone, reach a program as errors with their
/// codes, the text as it was; none is a fault of our own.
#[test]
fn a_librarys_refusal_has_its_code() {
    use idn_common::code::{Code, LIBRARY_AWAY, LIBRARY_FOLDER_AWAY, LIBRARY_VIEWER, code_of};
    for (text, code) in [
        ("changed_elsewhere {\"id\": \"a\"}", Code::Conflict),
        ("archived: 900 MB in the library's bucket", Code::Archived),
        ("restoring: 1 of 2 bytes back", Code::Busy),
        (COMING, Code::Busy),
        ("protected: kept by ann", Code::NotAllowed),
        ("in use by show", Code::InUse),
        (NO_SUCH_ITEM, Code::NotFound),
        (server::NO_DOWNLOADS, Code::Unsupported),
        (LIBRARY_AWAY, Code::Busy),
        (LIBRARY_FOLDER_AWAY, Code::Busy),
        (LIBRARY_VIEWER, Code::NotAllowed),
        ("name: a file name the library takes", Code::BadRequest),
    ] {
        let e = refusal(text);
        assert_eq!((code_of(&e), e.to_string()), (code, text.to_owned()));
    }
    let full = server::room_for(Some(0), 1).unwrap_err();
    assert_eq!(code_of(&refusal(full)), Code::NoRoom);
}

/// Items of one name in different folders are fetched to files of their own; a file there
/// with the item's size and other bytes isn't taken for it.
#[test]
fn items_of_one_name_are_fetched_beside_each_other() {
    let base = idn_common::testing::TempDir::new("lib-prefetch");
    let dir = base.join("library");
    for (folder, bytes) in [("A", b"first bytes"), ("B", b"other bytes")] {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
        std::fs::write(dir.join(folder).join("Clip.mp4"), bytes).unwrap();
    }
    let s = server::LibraryServer::open(&dir, "Lib").unwrap();
    let lib = Library::over(served(&s), Duration::from_secs(5)).unwrap();
    idn_common::testing::wait_for("their SHA-256s", Duration::from_secs(20), || {
        let c = s.catalog();
        c.items.len() == 2 && c.items.iter().all(|i| i.sha256.is_some())
    });
    let ids = ["A", "B"].map(|f| s.id_of(&format!("{f}/Clip.mp4")).unwrap());
    let to = base.join("today");
    let ahead = || -> Vec<PathBuf> {
        let r = lib.prefetch(&ids, &to, &mut |_, _, _| {});
        r.into_iter().map(|(_, p)| p.unwrap()).collect()
    };
    let paths = ahead();
    assert_eq!(paths[0], to.join("Clip.mp4"));
    assert_eq!(paths[1], to.join(format!("Clip ({}).mp4", ids[1])));
    std::fs::write(&paths[0], b"wrong bytes").unwrap();
    assert_eq!(ahead(), paths);
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"first bytes");
    assert_eq!(std::fs::read(&paths[1]).unwrap(), b"other bytes");
}
