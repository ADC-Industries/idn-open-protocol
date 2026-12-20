use super::*;
use std::time::{Duration, Instant};

/// A request as a caller of `role`.
fn ask(s: &LibraryServer, role: &str, kind: &str, v: Value) -> Result<Value, String> {
    let who = Caller {
        role: role.into(),
        ..Default::default()
    };
    request(s, &who, kind, &v).expect("one of these requests")
}

/// Waits for every item's SHA-256 (the background's hashing raises revisions).
fn hashed(s: &LibraryServer) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let left = s.index.lock_ok().unhashed().len();
        if left == 0 {
            return;
        }
        assert!(Instant::now() < end, "never hashed");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The feed's events after `since`: (kind, id).
fn events(s: &LibraryServer, since: u64) -> Vec<(&'static str, String)> {
    let (ch, _, _) = s.changes(since, Duration::ZERO);
    ch.into_iter().map(|c| (c.kind, c.id)).collect()
}

/// A small font with names and a weight, as a font file holds them (only the tables
/// a reader needs).
fn test_font(names: &[(u16, &str)], weight: u16) -> Vec<u8> {
    fn be16(v: &mut Vec<u8>, x: u16) {
        v.extend_from_slice(&x.to_be_bytes());
    }
    fn be32(v: &mut Vec<u8>, x: u32) {
        v.extend_from_slice(&x.to_be_bytes());
    }
    // OS/2, version 4: the weight at 4.
    let mut os2 = vec![0u8; 96];
    os2[0..2].copy_from_slice(&4u16.to_be_bytes());
    os2[4..6].copy_from_slice(&weight.to_be_bytes());
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[34..36].copy_from_slice(&1u16.to_be_bytes());
    let mut maxp = Vec::new();
    be32(&mut maxp, 0x0000_5000);
    be16(&mut maxp, 1);
    // The names: Windows, Unicode, English (United States).
    let mut name = Vec::new();
    let mut strings = Vec::new();
    be16(&mut name, 0);
    be16(&mut name, names.len() as u16);
    be16(&mut name, (6 + 12 * names.len()) as u16);
    for &(id, text) in names {
        let utf16: Vec<u8> = text.encode_utf16().flat_map(|c| c.to_be_bytes()).collect();
        for x in [3, 1, 0x0409, id, utf16.len() as u16, strings.len() as u16] {
            be16(&mut name, x);
        }
        strings.extend_from_slice(&utf16);
    }
    name.extend_from_slice(&strings);
    // (Sorted by tag, as a font's table of tables is.)
    let tables: [(&[u8; 4], Vec<u8>); 5] = [
        (b"OS/2", os2),
        (b"head", head),
        (b"hhea", hhea),
        (b"maxp", maxp),
        (b"name", name),
    ];
    let start = 12 + 16 * tables.len();
    let mut font = Vec::new();
    be32(&mut font, 0x0001_0000);
    be16(&mut font, tables.len() as u16);
    be16(&mut font, 64);
    be16(&mut font, 2);
    be16(&mut font, 16);
    let mut body = Vec::new();
    for (tag, data) in &tables {
        font.extend_from_slice(&tag[..]);
        be32(&mut font, 0);
        be32(&mut font, (start + body.len()) as u32);
        be32(&mut font, data.len() as u32);
        body.extend_from_slice(data);
        while body.len() % 4 != 0 {
            body.push(0);
        }
    }
    font.extend_from_slice(&body);
    font
}

#[test]
fn which_files_and_their_kinds() {
    for n in [
        ".DS_Store",
        ".hidden.mp4",
        ".~lock.Notes.odt#",
        "desktop.ini",
        "Desktop.INI",
        "Thumbs.db",
        "~$Notes.docx",
        "draft.tmp",
        "Clip.mp4.part",
        "Clip.mp4.part.version",
        "setup.crdownload",
        "video.ytdl",
        "$RECYCLE.BIN",
        "",
    ] {
        assert!(!shown_name(n), "{n}");
        assert!(!taken(n, true), "{n}");
        assert!(!upload_name_ok(n), "{n}");
    }
    for n in ["Sunday", "Notes.pdf", "Welcome.mp4", "README"] {
        assert!(shown_name(n), "{n}");
    }
    // Media always; other files only where every file is taken.
    assert!(taken("Welcome.mp4", false) && taken("Welcome.mp4", true));
    assert!(!taken("Notes.pdf", false) && taken("Notes.pdf", true));
    assert!(!taken("README", false) && taken("README", true));
    assert!(upload_name_ok("Notes.pdf") && upload_name_ok("Font.otf"));
    for (n, k) in [
        ("a.mp4", "video"),
        ("a.PNG", "picture"),
        ("a.wav", "sound"),
        ("a.ttf", "font"),
        ("a.OTF", "font"),
        ("a.ttc", "font"),
        ("a.otc", "font"),
        ("a.srt", "subtitle"),
        ("a.vtt", "subtitle"),
        ("a.ass", "subtitle"),
        ("a.lrc", "subtitle"),
        ("a.scc", "subtitle"),
        ("a.pdf", "document"),
        ("a.docx", "document"),
        ("a.key", "document"),
        ("a.pptx", "document"),
        ("a.csv", "document"),
        ("a.html", "document"),
        ("a.zip", "package"),
        ("a.7z", "package"),
        ("a.tar", "package"),
        ("a.tgz", "package"),
        ("a.exe", "other"),
        ("README", "other"),
    ] {
        assert_eq!(kind_by_name(n), k, "{n}");
        assert!(KINDS.contains(&k));
    }
    const { assert!(OWN_FOLDER_ALL_FILES) };
}

#[test]
fn kinds_attachments_and_programs_data() {
    let base = idn_common::testing::TempDir::new("lib-filekinds");
    let (dir, nas) = (base.join("library"), base.join("nas"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&nas).unwrap();
    for (f, b) in [
        ("Welcome.mp4", "video bytes"),
        ("Welcome.srt", "1\n00:00:01,000 --> 00:00:02,000\nHello\n"),
        ("Notes.pdf", "%PDF-1.4 notes"),
        (".hidden.mp4", "x"),
        ("~$Notes.docx", "x"),
        ("draft.tmp", "x"),
        ("Thumbs.db", "x"),
        ("desktop.ini", "x"),
        ("Clip.mp4.part", "x"),
    ] {
        std::fs::write(dir.join(f), b).unwrap();
    }
    std::fs::write(nas.join("Song.mp3"), b"sound").unwrap();
    std::fs::write(nas.join("Chords.pdf"), b"%PDF chords").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let mut paths: Vec<String> = s.index.lock_ok().items().map(|e| e.path.clone()).collect();
    paths.sort();
    assert_eq!(paths, ["Notes.pdf", "Welcome.mp4", "Welcome.srt"]);
    // An indexed folder: media only, every file once its switch is on.
    s.add_root("NAS", &nas).unwrap();
    assert!(s.id_of("@NAS/Song.mp3").is_some());
    assert!(s.id_of("@NAS/Chords.pdf").is_none());
    {
        let mut ix = s.index.lock_ok();
        ix.roots.get_mut("NAS").unwrap().all_files = true;
        ix.rescan();
    }
    assert_eq!(
        s.item(&s.id_of("@NAS/Chords.pdf").unwrap()).unwrap().kind,
        "document"
    );
    hashed(&s);

    let (video, srt, pdf) = (
        s.id_of("Welcome.mp4").unwrap(),
        s.id_of("Welcome.srt").unwrap(),
        s.id_of("Notes.pdf").unwrap(),
    );
    let kind = |id: &str| s.item(id).unwrap().kind;
    assert_eq!(
        (kind(&video), kind(&srt), kind(&pdf)),
        (
            "video".to_owned(),
            "subtitle".to_owned(),
            "document".to_owned()
        )
    );

    // Attached: the subtitles to the video.
    let since = s.index.lock_ok().seq();
    let op = |kind: &str, v: Value| ask(&s, "operator", kind, v);
    assert!(
        op(
            kinds::ATTACH,
            json!({"id": srt, "to": video, "role": "Sub Title"})
        )
        .is_err()
    );
    assert!(op(kinds::ATTACH, json!({"id": srt, "to": video, "role": ""})).is_err());
    assert!(
        op(
            kinds::ATTACH,
            json!({"id": srt, "to": "0123456789abcdef", "role": "subtitle"})
        )
        .is_err()
    );
    assert!(
        op(
            kinds::ATTACH,
            json!({"id": srt, "to": srt, "role": "subtitle"})
        )
        .is_err()
    );
    assert!(
        ask(
            &s,
            "viewer",
            kinds::ATTACH,
            json!({"id": srt, "to": video, "role": "subtitle"})
        )
        .is_err()
    );
    let it = op(
        kinds::ATTACH,
        json!({"id": srt, "to": video, "role": "subtitle"}),
    )
    .unwrap();
    assert_eq!(
        (it["attached_to"].as_str(), it["role"].as_str()),
        (Some(video.as_str()), Some("subtitle"))
    );
    let main = s.item(&video).unwrap();
    assert_eq!(main.attachments.len(), 1);
    assert_eq!(
        (
            main.attachments[0].id.as_str(),
            main.attachments[0].role.as_str()
        ),
        (srt.as_str(), "subtitle")
    );
    let ev = events(&s, since);
    assert!(
        ev.contains(&("changed", srt.clone())) && ev.contains(&("changed", video.clone())),
        "{ev:?}"
    );
    // Not to an attached item, and not an item with attachments of its own.
    assert!(
        op(
            kinds::ATTACH,
            json!({"id": pdf, "to": srt, "role": "notes"})
        )
        .is_err()
    );
    assert!(
        op(
            kinds::ATTACH,
            json!({"id": video, "to": pdf, "role": "notes"})
        )
        .is_err()
    );

    // Deleted with its main item, and put back with it.
    s.delete(&video, "Presenter", None).unwrap();
    {
        let ix = s.index.lock_ok();
        assert!(ix.trash.contains_key(&video) && ix.trash.contains_key(&srt));
        assert!(ix.get(&srt).is_none());
    }
    assert!(!dir.join("Welcome.srt").exists());
    s.restore(&video).unwrap();
    {
        let ix = s.index.lock_ok();
        assert!(ix.trash.is_empty());
        assert_eq!(
            ix.get(&srt).unwrap().attached_to.as_deref(),
            Some(video.as_str())
        );
    }
    assert!(dir.join("Welcome.srt").is_file() && dir.join("Welcome.mp4").is_file());
    assert_eq!(s.item(&video).unwrap().attachments.len(), 1);

    // Detached, with the revision it saw: an older one is refused with the item now.
    let rev = s.item(&srt).unwrap().rev;
    let e = op(kinds::DETACH, json!({"id": srt, "rev": rev + 7})).unwrap_err();
    let (word, now) = e.split_once(' ').unwrap();
    assert_eq!(word, index::CHANGED_ELSEWHERE);
    let now: Value = serde_json::from_str(now).unwrap();
    assert_eq!(
        (now["id"].as_str(), now["rev"].as_u64()),
        (Some(srt.as_str()), Some(rev))
    );
    let it = op(kinds::DETACH, json!({"id": srt, "rev": rev})).unwrap();
    assert!(it["attached_to"].is_null());
    assert!(it["rev"].as_u64().unwrap() > rev);
    assert!(s.item(&video).unwrap().attachments.is_empty());
    // Sent again with the older one, to overwrite: done.
    assert!(
        op(
            kinds::DETACH,
            json!({"id": srt, "rev": rev, "overwrite": true})
        )
        .is_ok()
    );

    // Programs' data: kept, limited, removed; on the feed with the holder.
    let since = s.index.lock_ok().seq();
    let it = op(
        kinds::ITEM_DATA,
        json!({"id": pdf, "holder": "show-app", "data": {"page": 3}}),
    )
    .unwrap();
    assert_eq!(it["data"]["show-app"]["page"], 3);
    assert_eq!(s.item(&pdf).unwrap().data["show-app"], json!({"page": 3}));
    let (ch, _, _) = s.changes(since, Duration::ZERO);
    let d = ch
        .iter()
        .find(|c| c.kind == "data_changed")
        .expect("data_changed");
    assert_eq!(d.id, pdf);
    assert_eq!(crate::server::event_json(d)["holder"], "show-app");
    let big = json!("x".repeat(index::MAX_DATA));
    assert!(
        op(
            kinds::ITEM_DATA,
            json!({"id": pdf, "holder": "show-app", "data": big})
        )
        .is_err()
    );
    let fits = json!("x".repeat(index::MAX_DATA - 2));
    assert!(
        op(
            kinds::ITEM_DATA,
            json!({"id": pdf, "holder": "big", "data": fits})
        )
        .is_ok()
    );
    assert!(
        op(
            kinds::ITEM_DATA,
            json!({"id": pdf, "holder": "", "data": 1})
        )
        .is_err()
    );
    let long = "h".repeat(index::MAX_HOLDER_NAME + 1);
    assert!(
        op(
            kinds::ITEM_DATA,
            json!({"id": pdf, "holder": long, "data": 1})
        )
        .is_err()
    );
    assert!(op(kinds::ITEM_DATA, json!({"id": pdf, "holder": "show-app"})).is_err());
    assert!(
        ask(
            &s,
            "viewer",
            kinds::ITEM_DATA,
            json!({"id": pdf, "holder": "x", "data": 1})
        )
        .is_err()
    );
    op(
        kinds::ITEM_DATA,
        json!({"id": pdf, "holder": "show-app", "data": null}),
    )
    .unwrap();
    op(
        kinds::ITEM_DATA,
        json!({"id": pdf, "holder": "big", "data": null}),
    )
    .unwrap();
    assert!(s.item(&pdf).unwrap().data.is_empty());

    // What it is, said by a program.
    assert!(op(kinds::KIND, json!({"id": pdf, "kind": "spreadsheet"})).is_err());
    let it = op(kinds::KIND, json!({"id": pdf, "kind": "package"})).unwrap();
    assert_eq!(it["kind"], "package");
    assert_eq!(kind(&pdf), "package");
    let rev = s.item(&pdf).unwrap().rev;
    let e = op(
        kinds::KIND,
        json!({"id": pdf, "kind": "other", "rev": rev - 1}),
    )
    .unwrap_err();
    assert!(e.starts_with(index::CHANGED_ELSEWHERE));
    assert_eq!(kind(&pdf), "package");
    // Kept through a restart.
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    assert_eq!(s.item(&pdf).unwrap().kind, "package");
    assert_eq!(s.index.lock_ok().get(&srt).unwrap().attached_to, None);
    drop(s);
}

#[test]
fn font_names_and_the_fonts_request() {
    let base = idn_common::testing::TempDir::new("lib-fonts");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    let probe = test_font(
        &[
            (1, "Probe Sans Black"),
            (2, "Regular"),
            (16, "Probe Sans"),
            (17, "Black"),
        ],
        900,
    );
    std::fs::write(dir.join("Probe.ttf"), &probe).unwrap();
    std::fs::write(dir.join("Other.otf"), b"not a font at all").unwrap();
    std::fs::write(dir.join("Junk.ttc"), b"nor this").unwrap();
    std::fs::write(dir.join("Clip.mp4"), b"video").unwrap();
    // Read from the file: the typographic names first.
    assert_eq!(
        font_names(&dir.join("Probe.ttf")),
        Some(FontNames {
            family: "Probe Sans".into(),
            style: "Black".into(),
            weight: 900,
        })
    );
    // Only the older names: those.
    let plain = base.join("plain.ttf");
    std::fs::write(&plain, test_font(&[(1, "Plain Serif"), (2, "Italic")], 400)).unwrap();
    assert_eq!(
        font_names(&plain),
        Some(FontNames {
            family: "Plain Serif".into(),
            style: "Italic".into(),
            weight: 400,
        })
    );
    assert_eq!(font_names(&dir.join("Other.otf")), None);
    assert_eq!(font_names(&dir.join("Clip.mp4")), None);
    assert_eq!(font_names(&dir.join("missing.ttf")), None);

    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let (probe_id, other, junk) = (
        s.id_of("Probe.ttf").unwrap(),
        s.id_of("Other.otf").unwrap(),
        s.id_of("Junk.ttc").unwrap(),
    );
    // (Names that can't be read from a file are not read over these.)
    s.index.lock_ok().items.get_mut(&other).unwrap().font = Some(FontNames {
        family: "Serif Text".into(),
        style: "Italic".into(),
        weight: 400,
    });
    // The background reads a font's names with its hash.
    let end = Instant::now() + Duration::from_secs(10);
    while s.item(&probe_id).unwrap().font.is_none() {
        assert!(Instant::now() < end, "font names never read");
        std::thread::sleep(Duration::from_millis(50));
    }
    let ids = |v: Value| -> Vec<String> {
        let mut ids: Vec<String> = ask(&s, "viewer", kinds::FONTS, v).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };
    let mut all = vec![probe_id.clone(), other.clone(), junk.clone()];
    all.sort();
    assert_eq!(ids(json!({})), all);
    assert_eq!(
        ids(json!({"family": "probe"})),
        std::slice::from_ref(&probe_id)
    );
    assert_eq!(
        ids(json!({"style": "ITALIC"})),
        std::slice::from_ref(&other)
    );
    assert_eq!(
        ids(json!({"family": "sans", "style": "black"})),
        std::slice::from_ref(&probe_id)
    );
    assert!(ids(json!({"family": "Gothic"})).is_empty());
    // A font said to be something else is no longer one; said to be a font again, its
    // names are read from its file.
    ask(
        &s,
        "operator",
        kinds::KIND,
        json!({"id": probe_id, "kind": "other"}),
    )
    .unwrap();
    assert!(s.item(&probe_id).unwrap().font.is_none());
    assert!(!ids(json!({})).contains(&probe_id));
    let it = ask(
        &s,
        "operator",
        kinds::KIND,
        json!({"id": probe_id, "kind": "font"}),
    )
    .unwrap();
    assert_eq!(it["font"]["family"], "Probe Sans");
    assert_eq!(it["font"]["weight"], 900);
    drop(s);
}

/// A font taken in with [`LibraryServer::import`] (its SHA-256 known at once, never
/// hashed in the background) gets its names as one found in the folder does: in its
/// entry, the item, the fonts request, and after the library is opened again.
#[test]
fn an_imported_font_gets_its_names() {
    let base = idn_common::testing::TempDir::new("lib-fonts-import");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    let file = base.join("Probe.ttf");
    std::fs::write(&file, test_font(&[(1, "Probe Sans"), (2, "Bold")], 700)).unwrap();
    let want = FontNames {
        family: "Probe Sans".into(),
        style: "Bold".into(),
        weight: 700,
    };
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let e = s.import(&file, "Fonts", true).unwrap();
    assert_eq!(e.kind, "font");
    assert_eq!(e.font.as_ref(), Some(&want));
    let check = |s: &LibraryServer| {
        assert_eq!(s.item(&e.id).unwrap().font.as_ref(), Some(&want));
        let got = ask(s, "viewer", kinds::FONTS, json!({"family": "probe"})).unwrap();
        let items = got["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], e.id.as_str());
        assert_eq!(items[0]["font"]["family"], "Probe Sans");
        assert_eq!(items[0]["font"]["style"], "Bold");
        assert_eq!(items[0]["font"]["weight"], 700);
    };
    check(&s);
    // (A look at the folder changes nothing of them.)
    s.rescan();
    check(&s);
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    check(&s);
    drop(s);
}

/// A font the index holds without names (added before they were read at once) gets
/// them from its file a little after, with nothing asked.
#[test]
fn a_font_held_without_names_gets_them() {
    let base = idn_common::testing::TempDir::new("lib-fonts-heal");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    let file = base.join("Probe.ttf");
    std::fs::write(&file, test_font(&[(1, "Probe Sans"), (2, "Bold")], 700)).unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let id = s.import(&file, "Fonts", true).unwrap().id;
    s.index.lock_ok().items.get_mut(&id).unwrap().font = None;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while s.item(&id).unwrap().font.is_none() {
        assert!(std::time::Instant::now() < until, "the names never came");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(s.item(&id).unwrap().font.unwrap().family, "Probe Sans");
    drop(s);
}

/// A font fetched by sync gets its names from its file once it arrives, though the
/// campus it came from sent none (it never read them).
#[test]
fn a_font_fetched_by_sync_gets_its_names_from_its_file() {
    let base = idn_common::testing::TempDir::new("lib-fonts-sync");
    let (la, lb, place, files) = (
        base.join("north"),
        base.join("south"),
        base.join("place"),
        base.join("files"),
    );
    for d in [&la, &lb, &place, &files] {
        std::fs::create_dir_all(d).unwrap();
    }
    let file = files.join("Probe.ttf");
    std::fs::write(&file, test_font(&[(1, "Probe Sans"), (2, "Bold")], 700)).unwrap();
    let folder = place.to_str().unwrap();
    let a = LibraryServer::open(&la, "North").unwrap();
    let b = LibraryServer::open(&lb, "South").unwrap();
    // (The disk's free room not looked at for the file fetched.)
    b.sync.set_keep_free(0);
    let f = a.import(&file, "", true).unwrap().id;
    a.index.lock_ok().items.get_mut(&f).unwrap().font = None;
    let top = a
        .local(&json!({"op": "set_make", "name": "Titles"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    a.local(&json!({"op": "set_items", "id": top, "how": "set", "ids": [f]}))
        .unwrap();
    a.sync_options(None, None, Some(folder), None).unwrap();
    b.sync_options(None, None, Some(folder), None).unwrap();
    a.sync_set(&top, "publish").unwrap();
    b.sync_set(&top, "take").unwrap();
    let round = |s: &LibraryServer| {
        s.sync.step(&s.index, &|ix| s.saved(ix)).unwrap();
        s.sync.files_step(&s.index, &|ix| s.saved(ix)).unwrap();
        s.sync.step(&s.index, &|ix| s.saved(ix)).unwrap();
    };
    round(&a);
    round(&b);
    let it = b.item(&f).unwrap();
    assert!(!it.away, "the font never arrived");
    assert_eq!(
        it.font,
        Some(FontNames {
            family: "Probe Sans".into(),
            style: "Bold".into(),
            weight: 700,
        })
    );
    drop(a);
    drop(b);
}

/// A main item put back from the trash brings back only the attachments that went in
/// with it: not one deleted on its own before (by another, or by the same a minute
/// earlier). Those come back on their own, attached again.
#[test]
fn only_attachments_deleted_with_their_item_come_back_with_it() {
    let base = idn_common::testing::TempDir::new("lib-filekinds-restore");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["Welcome.mp4", "Welcome.srt", "Welcome.lrc", "Welcome.vtt"] {
        std::fs::write(dir.join(f), format!("the bytes of {f}")).unwrap();
    }
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    let id = |p: &str| s.id_of(p).unwrap();
    let (video, srt, lrc, vtt) = (
        id("Welcome.mp4"),
        id("Welcome.srt"),
        id("Welcome.lrc"),
        id("Welcome.vtt"),
    );
    for (x, role) in [
        (&srt, "subtitle"),
        (&lrc, "lyric-timing"),
        (&vtt, "captions"),
    ] {
        ask(
            &s,
            "operator",
            kinds::ATTACH,
            json!({"id": x, "to": video, "role": role}),
        )
        .unwrap();
    }
    // One deleted on its own by another; one by the same, a minute before.
    s.delete(&lrc, "Other", None).unwrap();
    s.delete(&vtt, "Presenter", None).unwrap();
    s.index.lock_ok().trash.get_mut(&vtt).unwrap().at -= 60;
    // The video deleted: its subtitles go with it.
    s.delete(&video, "Presenter", None).unwrap();
    {
        let ix = s.index.lock_ok();
        for x in [&video, &srt, &lrc, &vtt] {
            assert!(ix.trash.contains_key(x.as_str()), "{x}");
        }
    }
    // Put back: the subtitles with it; the other two stay in the trash.
    s.restore(&video).unwrap();
    {
        let ix = s.index.lock_ok();
        assert_eq!(
            ix.get(&srt).unwrap().attached_to.as_deref(),
            Some(video.as_str())
        );
        assert!(ix.get(&lrc).is_none() && ix.get(&vtt).is_none());
        assert!(ix.trash.contains_key(&lrc) && ix.trash.contains_key(&vtt));
        assert!(!ix.trash.contains_key(&srt));
    }
    assert!(dir.join("Welcome.srt").is_file() && !dir.join("Welcome.lrc").exists());
    assert_eq!(s.item(&video).unwrap().attachments.len(), 1);
    // Each put back on its own: attached again.
    s.restore(&lrc).unwrap();
    s.restore(&vtt).unwrap();
    assert_eq!(s.item(&video).unwrap().attachments.len(), 3);
    drop(s);
}
