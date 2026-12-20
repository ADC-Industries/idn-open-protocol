use super::*;
use crate::META_DIR;
use crate::index::Set;
use crate::index::TRASH_DIR;
use std::time::Duration;

/// Every item's SHA-256 worked out now (not waiting for the background).
fn hash_all(s: &LibraryServer) {
    let mut ix = s.index.lock_ok();
    for (id, path) in ix.unhashed() {
        let f = ix.full(&path).unwrap();
        let m = std::fs::metadata(&f).unwrap();
        let sha = index::sha256_of(&f, 0).unwrap();
        ix.set_sha(&id, (m.len(), index::mtime_of(&m)), sha);
    }
}

fn admin() -> Caller {
    Caller::local(&json!({}))
}

fn ask(s: &LibraryServer, who: &Caller, kind: &str, v: Value) -> Result<Value, String> {
    request(s, who, kind, &v).expect("a merging request")
}

/// A set put in the index as the sets' requests would.
fn put_set(s: &LibraryServer, id: &str, items: &[&str]) {
    let mut ix = s.index.lock_ok();
    ix.sets.insert(
        id.to_owned(),
        Set {
            id: id.to_owned(),
            name: id.to_owned(),
            items: items.iter().map(|i| (*i).to_owned()).collect(),
            ..Default::default()
        },
    );
    ix.top_sets.push(id.to_owned());
}

fn set_items(s: &LibraryServer, id: &str) -> (Vec<String>, u64) {
    let ix = s.index.lock_ok();
    let set = &ix.sets[id];
    (set.items.clone(), set.rev)
}

fn ids(v: &Value) -> Vec<String> {
    strings(v)
}

/// Two copies of one file and one other: found as copies, the suggestion following
/// the preferred holder, then sets; a merge refused for another file and for a copy
/// held without confirm; merged, every step as said (alias, sets, marks, tags, data,
/// the trash, the feed with no `removed`); kept through a reopen; restored only as
/// one chooses, as an unmerge (its places back) and as a new item.
#[test]
fn copies_are_found_merged_and_restored() {
    let base = idn_common::testing::TempDir::new("lib-merge-copies");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("Sunday")).unwrap();
    std::fs::write(dir.join("a.mp4"), b"the same bytes").unwrap();
    std::fs::write(dir.join("Sunday/b.mp4"), b"the same bytes").unwrap();
    std::fs::write(dir.join("c.mp4"), b"other bytes").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    hash_all(&s);
    let a = s.id_of("a.mp4").unwrap();
    let b = s.id_of("Sunday/b.mp4").unwrap();
    let c = s.id_of("c.mp4").unwrap();
    put_set(&s, "5e70000000000001", &[&b, &c]);
    put_set(&s, "5e70000000000002", &[&a, &b]);
    s.marks("show", "add", std::slice::from_ref(&b)).unwrap();
    s.marks("planner", "add", std::slice::from_ref(&a)).unwrap();
    s.set_info(&a, "Welcome", &["sunday".into()]).unwrap();
    s.set_info(&b, "", &["intro".into(), "Sunday".into()])
        .unwrap();
    s.index
        .lock_ok()
        .items
        .get_mut(&b)
        .unwrap()
        .data
        .insert("show-app".into(), r#"{"cue":3}"#.into());

    // Found: one group of the two copies; in most sets first, then the preferred
    // holder's.
    let d = ask(&s, &admin(), kinds::DUPLICATES, json!({})).unwrap();
    assert_eq!(d["unhashed"], 0);
    let groups = d["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let g = &groups[0];
    assert_eq!(g["suggest"], json!(b));
    let mut found: Vec<String> = g["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();
    found.sort();
    let mut want = vec![a.clone(), b.clone()];
    want.sort();
    assert_eq!(found, want);
    let gb = g["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == json!(b))
        .unwrap();
    assert_eq!(ids(&gb["sets"]), ["5e70000000000001", "5e70000000000002"]);
    assert_eq!(ids(&gb["holders"]), ["show"]);
    assert_eq!(gb["writable"], true);
    assert_eq!(gb["kind"], "video");
    let d = ask(
        &s,
        &admin(),
        kinds::DUPLICATES,
        json!({"prefer_holder": "planner"}),
    )
    .unwrap();
    assert_eq!(d["groups"][0]["suggest"], json!(a));
    let d = ask(&s, &admin(), kinds::DUPLICATES, json!({"kinds": ["sound"]})).unwrap();
    assert!(d["groups"].as_array().unwrap().is_empty());

    // Refused: held by another holder without confirm, another file, no item, the
    // item kept; a viewer. Nothing changed.
    let r = ask(
        &s,
        &admin(),
        kinds::MERGE,
        json!({"keep": a, "drop": [b, c, "0123456789abcdef", a], "by": "Ann"}),
    )
    .unwrap();
    assert!(ids(&r["merged"]).is_empty());
    let why: Vec<(String, String)> = r["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                x["id"].as_str().unwrap().to_owned(),
                x["why"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(why.len(), 4);
    assert!(why[0].1.contains("show"), "{why:?}");
    assert!(why[1].1.contains("SHA-256"), "{why:?}");
    assert!(why[2].1.contains("no such item"), "{why:?}");
    assert!(why[3].1.contains("kept"), "{why:?}");
    let viewer = Caller {
        role: "viewer".into(),
        ..Default::default()
    };
    let r = ask(
        &s,
        &viewer,
        kinds::MERGE,
        json!({"keep": a, "drop": [b], "by": "Ann", "confirm": true}),
    )
    .unwrap();
    assert!(ids(&r["merged"]).is_empty());
    assert!(s.item(&b).unwrap().id == b && dir.join("Sunday/b.mp4").is_file());

    // Merged (its holder's own request).
    let seq = s.index.lock_ok().seq();
    let r = ask(
        &s,
        &admin(),
        kinds::MERGE,
        json!({"keep": a, "drop": [b], "by": "Ann", "holder": "show"}),
    )
    .unwrap();
    assert_eq!(ids(&r["merged"]), std::slice::from_ref(&b));
    assert!(r["refused"].as_array().unwrap().is_empty());
    // A lookup by the dropped id answers the kept item, its file too.
    let it = s.item(&b).unwrap();
    assert_eq!(it.id, a);
    assert_eq!(it.aliases, std::slice::from_ref(&b));
    assert_eq!(s.path_of(&b).unwrap(), dir.join("a.mp4"));
    // Tags added, the title kept; the data kept.
    assert_eq!(it.title, "Welcome");
    assert_eq!(it.tags, ["sunday", "intro"]);
    assert_eq!(it.data["show-app"], json!({"cue": 3}));
    // Sets: replaced, or taken out where the kept item was already; revs raised.
    assert_eq!(
        set_items(&s, "5e70000000000001"),
        (vec![a.clone(), c.clone()], 1)
    );
    assert_eq!(set_items(&s, "5e70000000000002"), (vec![a.clone()], 1));
    // Marks moved, once a holder.
    assert_eq!(s.marked("show"), std::slice::from_ref(&a));
    assert_eq!(s.marked("planner"), std::slice::from_ref(&a));
    // Its file in the trash under its id, with what it had.
    assert!(!dir.join("Sunday/b.mp4").exists());
    assert!(
        dir.join(META_DIR)
            .join(TRASH_DIR)
            .join(&b)
            .join("b.mp4")
            .is_file()
    );
    {
        let ix = s.index.lock_ok();
        let m = ix.trash[&b].merged.clone().unwrap();
        assert_eq!(m["into"], json!(a));
        assert_eq!(
            m["sets"],
            json!([["5e70000000000001", 0], ["5e70000000000002", 1]])
        );
        assert_eq!(ids(&m["holders"]), ["show"]);
    }
    // The feed: `merged` first, the sets, the kept item changed; no `removed`.
    let (ch, _, _) = s.changes(seq, Duration::ZERO);
    assert_eq!(ch[0].kind, "merged");
    assert_eq!(ch[0].id, b);
    assert_eq!(ch[0].detail, Some(json!({"into": a})));
    let sets: Vec<&index::Change> = ch.iter().filter(|c| c.kind == "set_changed").collect();
    assert_eq!(sets.len(), 2);
    assert_eq!(
        sets[0].detail,
        Some(json!({"what": "items", "rev": 1, "added": [a], "removed": [b]}))
    );
    assert_eq!(
        sets[1].detail,
        Some(json!({"what": "items", "rev": 1, "added": [], "removed": [b]}))
    );
    assert!(ch.iter().all(|c| c.kind != "removed"));
    let last = ch.last().unwrap();
    assert_eq!((last.kind, last.id.as_str()), ("changed", a.as_str()));
    // Merged already: refused.
    let r = ask(
        &s,
        &admin(),
        kinds::MERGE,
        json!({"keep": a, "drop": [b], "by": "Ann"}),
    )
    .unwrap();
    assert!(r["refused"][0]["why"].as_str().unwrap().contains("already"));
    // Looked at again and opened again: the same.
    s.rescan();
    assert_eq!(s.item(&b).unwrap().id, a);
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    assert_eq!(s.item(&b).unwrap().id, a);
    assert!(s.index.lock_ok().trash[&b].merged.is_some());

    // Restored: only as one chooses.
    let e = s.restore(&b).unwrap_err();
    assert!(e.contains("new") && e.contains("unmerge"), "{e}");
    assert!(s.restore_as(&b, Some("other")).is_err());
    // As an unmerge: its id, places and marks back; the kept item keeps its own.
    let seq = s.index.lock_ok().seq();
    let back = s.restore_as(&b, Some("unmerge")).unwrap();
    assert_eq!(
        (back.id.as_str(), back.path.as_str()),
        (b.as_str(), "Sunday/b.mp4")
    );
    assert!(dir.join("Sunday/b.mp4").is_file());
    assert_eq!(s.item(&b).unwrap().id, b);
    assert!(s.item(&a).unwrap().aliases.is_empty());
    assert_eq!(
        set_items(&s, "5e70000000000001").0,
        [b.clone(), a.clone(), c.clone()]
    );
    assert_eq!(set_items(&s, "5e70000000000002").0, [a.clone(), b.clone()]);
    let mut show = vec![a.clone(), b.clone()];
    show.sort();
    assert_eq!(s.marked("show"), show);
    assert_eq!(s.marked("planner"), std::slice::from_ref(&a));
    let (ch, _, _) = s.changes(seq, Duration::ZERO);
    assert_eq!(ch[0].kind, "unmerged");
    assert_eq!(ch[0].detail, Some(json!({"from": a})));
    assert_eq!((ch[1].kind, ch[1].id.as_str()), ("added", b.as_str()));
    // Merged again (held: confirmed), then back as a new item: the old id stays an
    // alias of the kept item.
    let r = ask(
        &s,
        &admin(),
        kinds::MERGE,
        json!({"keep": a, "drop": [b], "by": "Ann", "confirm": true}),
    )
    .unwrap();
    assert_eq!(ids(&r["merged"]), std::slice::from_ref(&b));
    let r = ask(&s, &admin(), kinds::RESTORE, json!({"id": b, "as": "new"})).unwrap();
    let new = r["id"].as_str().unwrap().to_owned();
    assert_ne!(new, b);
    assert_eq!(r["path"], "Sunday/b.mp4");
    assert_eq!(s.item(&new).unwrap().id, new);
    assert_eq!(s.item(&b).unwrap().id, a);
    assert!(s.index.lock_ok().trash.is_empty());
    drop(s);
}

/// A copy that may travel is never merged into one in the library's exports (which
/// stays on this campus: the other campuses would lose it), and is the one suggested
/// to keep; the other way round, it merges.
#[test]
fn nothing_that_may_travel_is_merged_into_an_export() {
    let base = idn_common::testing::TempDir::new("lib-merge-exports");
    let dir = base.join("library");
    std::fs::create_dir_all(dir.join("Exports/Sunday")).unwrap();
    std::fs::write(dir.join("Exports/Sunday/main.wav"), b"the same bytes").unwrap();
    std::fs::write(dir.join("main.wav"), b"the same bytes").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    hash_all(&s);
    let e = s.id_of("Exports/Sunday/main.wav").unwrap();
    let m = s.id_of("main.wav").unwrap();
    let d = ask(&s, &admin(), kinds::DUPLICATES, json!({})).unwrap();
    assert_eq!(d["groups"][0]["suggest"], json!(m));
    let r = ask(
        &s,
        &admin(),
        kinds::MERGE,
        json!({"keep": e, "drop": [m], "by": "Ann"}),
    )
    .unwrap();
    assert!(ids(&r["merged"]).is_empty());
    let why = r["refused"][0]["why"].as_str().unwrap();
    assert!(why.contains("stays on this campus"), "{why}");
    let r = ask(
        &s,
        &admin(),
        kinds::MERGE,
        json!({"keep": m, "drop": [e], "by": "Ann"}),
    )
    .unwrap();
    assert_eq!(ids(&r["merged"]), [e]);
    drop(s);
}

/// A merged copy's attachments: one with the same role and SHA-256 as one of the kept
/// item's merged into that one; another moved to the kept item (and back with an
/// unmerge).
#[test]
fn attachments_follow_a_merge() {
    let base = idn_common::testing::TempDir::new("lib-merge-attached");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    for (f, bytes) in [
        ("a.mp4", "video"),
        ("b.mp4", "video"),
        ("a-sub.mp3", "subtitle"),
        ("b-sub.mp3", "subtitle"),
        ("b-lyrics.mp3", "lyrics"),
    ] {
        std::fs::write(dir.join(f), bytes).unwrap();
    }
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    hash_all(&s);
    let id = |p: &str| s.id_of(p).unwrap();
    let (a, b) = (id("a.mp4"), id("b.mp4"));
    let (a_sub, b_sub, b_lyr) = (id("a-sub.mp3"), id("b-sub.mp3"), id("b-lyrics.mp3"));
    {
        let mut ix = s.index.lock_ok();
        for (x, to, role) in [
            (&a_sub, &a, "subtitle"),
            (&b_sub, &b, "subtitle"),
            (&b_lyr, &b, "lyric-timing"),
        ] {
            let mut e = ix.take(x).unwrap();
            e.attached_to = Some(to.clone());
            e.role = role.into();
            ix.put(e);
        }
    }
    let r = s
        .merge(&admin(), &a, std::slice::from_ref(&b), "Ann", None, false)
        .unwrap();
    assert_eq!(ids(&r["merged"]), std::slice::from_ref(&b));
    let mut atts: Vec<(String, String)> = s
        .item(&a)
        .unwrap()
        .attachments
        .iter()
        .map(|x| (x.id.clone(), x.role.clone()))
        .collect();
    atts.sort();
    let mut want = vec![
        (a_sub.clone(), "subtitle".to_owned()),
        (b_lyr.clone(), "lyric-timing".to_owned()),
    ];
    want.sort();
    assert_eq!(atts, want);
    // The same subtitle: merged into the kept item's.
    assert_eq!(s.item(&b_sub).unwrap().id, a_sub);
    assert!(!dir.join("b-sub.mp3").exists());
    // Unmerged: the lyrics back on it.
    s.restore_as(&b, Some("unmerge")).unwrap();
    assert_eq!(
        s.item(&b_lyr).unwrap().attached_to.as_deref(),
        Some(b.as_str())
    );
    drop(s);
}

/// A change sent with an older revision of the item is refused with the item as it is
/// now; the same revision, or an overwrite, goes ahead. The same for a move and a
/// delete, and from a program on the library's machine.
#[test]
fn a_change_made_against_an_older_rev_is_refused() {
    let base = idn_common::testing::TempDir::new("lib-merge-rev");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    hash_all(&s);
    let a = s.id_of("a.mp4").unwrap();
    // (Added and hashed: at least 2.)
    let rev = s.item(&a).unwrap().rev;
    assert!(rev >= 1);
    let old = Rev::seen(rev - 1);
    let e = s.set_info_rev(&a, "Title", &[], old).unwrap_err();
    let now = e
        .strip_prefix(index::CHANGED_ELSEWHERE)
        .and_then(|r| r.strip_prefix(' '))
        .unwrap_or_else(|| panic!("{e}"));
    let now: Value = serde_json::from_str(now).unwrap();
    assert_eq!(
        (now["id"].as_str(), now["rev"].as_u64()),
        (Some(a.as_str()), Some(rev))
    );
    assert_eq!(s.item(&a).unwrap().title, "a");
    // The same revision: done (and raised).
    let it = s.set_info_rev(&a, "Title", &[], Rev::seen(rev)).unwrap();
    assert_eq!(it.title, "Title");
    assert!(it.rev > rev);
    // The older one again, overwriting: done.
    let over = Rev {
        rev: Some(rev),
        overwrite: true,
    };
    assert_eq!(
        s.set_info_rev(&a, "Other", &[], over).unwrap().title,
        "Other"
    );
    // A move and a delete, from a program on the library's machine.
    let e = s
        .local(&json!({"op": "move", "id": a, "folder": "Sunday", "rev": rev}))
        .unwrap_err();
    assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
    let e = s
        .local(&json!({"op": "delete", "id": a, "by": "Ann", "rev": rev}))
        .unwrap_err();
    assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
    let e = s
        .local(&json!({"op": "set", "id": a, "title": "x", "rev": rev}))
        .unwrap_err();
    assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
    assert!(dir.join("a.mp4").is_file());
    let now = s.item(&a).unwrap().rev;
    let moved = s
        .local(&json!({"op": "move", "id": a, "folder": "Sunday", "rev": now}))
        .unwrap();
    assert_eq!(moved["path"], "Sunday/a.mp4");
    // Without a rev: the latest wins, as before.
    s.local(&json!({"op": "delete", "id": a, "by": "Ann"}))
        .unwrap();
    assert!(s.item(&a).is_none());
    drop(s);
}

/// A request from a program on the library's machine.
fn op(s: &LibraryServer, v: Value) -> Result<Value, String> {
    s.local(&v)
}

/// The versions kept (of `of` when given), as an administrator sees them.
fn versions(s: &LibraryServer, of: Option<&str>) -> Vec<Value> {
    s.replaced(&admin(), of)["versions"]
        .as_array()
        .unwrap()
        .clone()
}

/// The id of the version whose `was` has `field` `is`.
fn version_where(s: &LibraryServer, field: &str, is: &str) -> Option<String> {
    versions(s, None)
        .iter()
        .find(|r| r["was"][field] == is)
        .map(|r| r["id"].as_str().unwrap().to_owned())
}

/// An overwrite of a newer revision keeps the item as it was, as a version (a title, a
/// kind, programs' data, a move); one over the revision it saw, one refused and one
/// that changes nothing keep none. The versions survive a close and an open. One given
/// back puts back the title, tags, kind and data (not the place), keeps what it
/// replaced in turn, and is refused to a viewer, over a newer revision, and once the
/// item is in the trash.
#[test]
fn an_overwrite_keeps_what_it_replaced_and_it_comes_back() {
    let base = idn_common::testing::TempDir::new("lib-merge-replaced");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    hash_all(&s);
    let a = s.id_of("a.mp4").unwrap();
    op(
        &s,
        json!({"op": "set", "id": a, "title": "First", "tags": ["intro"]}),
    )
    .unwrap();
    op(
        &s,
        json!({"op": "item_data", "id": a, "holder": "show-app", "data": {"cue": 1}}),
    )
    .unwrap();
    let r1 = s.item(&a).unwrap().rev;
    // Over the revision it saw, or without one: nothing kept.
    op(
        &s,
        json!({"op": "set", "id": a, "title": "Second", "tags": ["intro"], "rev": r1,
                "overwrite": true}),
    )
    .unwrap();
    op(
        &s,
        json!({"op": "set", "id": a, "title": "Third", "tags": ["intro"]}),
    )
    .unwrap();
    assert!(versions(&s, None).is_empty());
    let r2 = s.item(&a).unwrap().rev;
    // Over a newer one without overwrite: refused, nothing kept.
    let e = op(&s, json!({"op": "set", "id": a, "title": "x", "rev": r1})).unwrap_err();
    assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
    assert!(versions(&s, None).is_empty());

    // Overwritten from a machine of the site: what it replaced kept, with who.
    let peer = idn_open_protocol::channel::Peer {
        fingerprint: "ab".repeat(32),
        name: "BOOTH".into(),
        kind: "app".into(),
    };
    let r = s.request(
        &peer,
        kinds::SET,
        json!({"id": a, "title": "Mine", "tags": [], "rev": r1, "overwrite": true})
            .to_string()
            .as_bytes(),
    );
    assert!(matches!(r, Some(idn_open_protocol::channel::Reply::Ok(_))));
    let v = versions(&s, Some(a.as_str()));
    assert_eq!(v.len(), 1);
    assert_eq!(
        (
            v[0]["what"].as_str(),
            v[0]["of"].as_str(),
            v[0]["by"].as_str()
        ),
        (Some("item"), Some(a.as_str()), Some("BOOTH"))
    );
    assert_eq!(v[0]["was"]["title"], "Third");
    assert_eq!(v[0]["was"]["tags"], json!(["intro"]));
    assert_eq!(v[0]["was"]["rev"], r2);

    // A kind, programs' data and a move, each over the old revision: each kept.
    let over = |mut v: Value| {
        v["rev"] = json!(r1);
        v["overwrite"] = json!(true);
        v
    };
    op(&s, over(json!({"op": "kind", "id": a, "kind": "other"}))).unwrap();
    // (The same kind again changes nothing: nothing kept.)
    op(&s, over(json!({"op": "kind", "id": a, "kind": "other"}))).unwrap();
    op(
        &s,
        over(json!({"op": "item_data", "id": a, "holder": "show-app", "data": {"cue": 2}})),
    )
    .unwrap();
    assert_eq!(versions(&s, Some(a.as_str())).len(), 3);
    // A move refused (held in use): nothing kept.
    s.marks("show", "add", std::slice::from_ref(&a)).unwrap();
    assert!(op(&s, over(json!({"op": "move", "id": a, "folder": "Sunday"}))).is_err());
    assert_eq!(versions(&s, Some(a.as_str())).len(), 3);
    s.marks("show", "remove", std::slice::from_ref(&a)).unwrap();
    let moved = op(&s, over(json!({"op": "move", "id": a, "folder": "Sunday"}))).unwrap();
    assert_eq!(moved["path"], "Sunday/a.mp4");
    assert_eq!(versions(&s, Some(a.as_str())).len(), 4);
    assert!(versions(&s, Some("0123456789abcdef")).is_empty());

    // Kept through a close and an open.
    let before = versions(&s, None);
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    assert_eq!(versions(&s, None), before);

    // Given back: refused to a viewer, over a newer revision, for no such version.
    let third = version_where(&s, "title", "Third").unwrap();
    let viewer = Caller {
        role: "viewer".into(),
        ..Default::default()
    };
    assert!(
        s.replaced_restore(&viewer, &third, Rev::default(), None)
            .is_err()
    );
    let e = s
        .replaced_restore(&admin(), &third, Rev::seen(r1), None)
        .unwrap_err();
    assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
    let e = s
        .replaced_restore(&admin(), "0123456789abcdef", Rev::default(), None)
        .unwrap_err();
    assert_eq!(e, NO_SUCH_VERSION);
    assert_eq!(versions(&s, None).len(), 4);
    // Its title, tags, kind and data back; not its place.
    let seq = s.index.lock_ok().seq();
    let it = op(&s, json!({"op": "replaced_restore", "id": third})).unwrap();
    assert_eq!(
        (
            it["title"].as_str(),
            it["kind"].as_str(),
            it["path"].as_str()
        ),
        (Some("Third"), Some("video"), Some("Sunday/a.mp4"))
    );
    assert_eq!(it["tags"], json!(["intro"]));
    assert_eq!(it["data"]["show-app"], json!({"cue": 1}));
    let (ch, _, _) = s.changes(seq, Duration::ZERO);
    assert!(
        ch.iter()
            .any(|c| (c.kind, c.id.as_str()) == ("changed", a.as_str()))
    );
    assert!(ch.iter().any(|c| c.kind == "data_changed"
        && c.id == a
        && c.detail == Some(json!({"holder": "show-app"}))));
    // What it replaced kept in turn; the version given back no longer kept.
    let v = versions(&s, None);
    assert_eq!(v.len(), 4);
    assert!(v.iter().all(|r| r["id"] != json!(third)));
    // That one given back too: the overwrite as it was.
    let undo = version_where(&s, "path", "Sunday/a.mp4").unwrap();
    let it = s
        .replaced_restore(&admin(), &undo, Rev::default(), None)
        .unwrap();
    assert_eq!(
        (it["title"].as_str(), it["kind"].as_str()),
        (Some("Mine"), Some("other"))
    );
    assert_eq!(it["data"]["show-app"], json!({"cue": 2}));
    // The item in the trash: refused.
    op(&s, json!({"op": "delete", "id": a, "by": "Ann"})).unwrap();
    let any = versions(&s, None)[0]["id"].as_str().unwrap().to_owned();
    let e = s
        .replaced_restore(&admin(), &any, Rev::default(), None)
        .unwrap_err();
    assert!(e.contains("trash"), "{e}");
    drop(s);
}

/// A fetch keeps when the item was last used, written at most hourly, without a
/// change on the feed or a new revision; `duplicates` says it of each copy; kept
/// through a close and an open.
#[test]
fn the_last_use_is_kept_to_the_hour() {
    let base = idn_common::testing::TempDir::new("lib-merge-used");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"the same bytes").unwrap();
    std::fs::write(dir.join("b.mp4"), b"the same bytes").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    hash_all(&s);
    let (a, b) = (s.id_of("a.mp4").unwrap(), s.id_of("b.mp4").unwrap());
    let file = |id: &str| format!("{}{id}", crate::FILE_PREFIX);
    assert_eq!(s.item(&a).unwrap().used, 0);
    let (rev, seq) = (s.item(&a).unwrap().rev, s.index.lock_ok().seq());
    assert_eq!(s.file(&file(&a)), Some(dir.join("a.mp4")));
    let used = s.item(&a).unwrap().used;
    assert!(used > 0);
    assert_eq!(s.item(&a).unwrap().rev, rev);
    assert_eq!(s.index.lock_ok().seq(), seq);
    // Used again within the hour: not written again.
    s.index.lock_ok().items.get_mut(&a).unwrap().used = used - 1800;
    assert!(s.file(&file(&a)).is_some());
    assert_eq!(s.item(&a).unwrap().used, used - 1800);
    // Over an hour since: now.
    s.index.lock_ok().items.get_mut(&a).unwrap().used = used - 7200;
    s.note_used(&a);
    let now = s.item(&a).unwrap().used;
    assert!(now >= used);
    assert!(s.file(&file("0123456789abcdef")).is_none());
    // Each copy's last use among the copies (0: not known).
    let d = s.duplicates(None, None);
    let items = d["groups"][0]["items"].as_array().unwrap();
    let used_of = |id: &str| items.iter().find(|i| i["id"] == json!(id)).unwrap()["used"].clone();
    assert_eq!(used_of(&a), json!(now));
    assert_eq!(used_of(&b), json!(0));
    // Kept through a close and an open.
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    assert_eq!(s.item(&a).unwrap().used, now);
    drop(s);
}

/// An item that is a set entry's content: named in its `sets` among the copies; merged,
/// the entry's item is the kept one and the dropped one's place in a folder of the set
/// is the kept one's; unmerged, both come back (the entry's item and the folder).
#[test]
fn a_set_entrys_item_follows_a_merge_and_an_unmerge() {
    let base = idn_common::testing::TempDir::new("lib-merge-entries");
    let dir = base.join("library");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.mp4"), b"the same bytes").unwrap();
    std::fs::write(dir.join("b.mp4"), b"the same bytes").unwrap();
    let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
    hash_all(&s);
    let a = s.id_of("a.mp4").unwrap();
    let b = s.id_of("b.mp4").unwrap();
    let sets = |kind: &str, v: Value| {
        crate::sets::request(&s, &admin(), kind, &v)
            .expect("a sets request")
            .unwrap()
    };
    let set = sets(kinds::SET_MAKE, json!({"name": "Service"}))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let f = sets(kinds::SET_FOLDER_MAKE, json!({"set": set, "name": "Songs"}))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    sets(
        kinds::SET_ITEMS,
        json!({"id": set, "how": "add", "ids": [b], "folder": f}),
    );
    let e = sets(
        kinds::SET_ENTRY_MAKE,
        json!({"set": set, "kind": "show", "name": "Welcome", "item": b, "folder": f}),
    )["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let other = sets(kinds::SET_MAKE, json!({"name": "Other"}))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    sets(
        kinds::SET_ENTRY_MAKE,
        json!({"set": other, "kind": "show", "name": "Intro", "item": a}),
    );
    // Its sets: those it is in, and those where it is an entry's content.
    let d = ask(&s, &admin(), kinds::DUPLICATES, json!({})).unwrap();
    let sets_of = |id: &str| {
        d["groups"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == json!(id))
            .map(|i| ids(&i["sets"]))
            .unwrap()
    };
    assert_eq!(sets_of(&a), std::slice::from_ref(&other));
    assert_eq!(sets_of(&b), std::slice::from_ref(&set));

    let r = ask(
        &s,
        &admin(),
        kinds::MERGE,
        json!({"keep": a, "drop": [b], "by": "Ann"}),
    )
    .unwrap();
    assert_eq!(ids(&r["merged"]), std::slice::from_ref(&b));
    let now = sets(kinds::SETS, json!({ "id": set }));
    assert_eq!(now["entries"][0]["item"], json!(a));
    assert_eq!(now["layout"][f.as_str()], json!([a, e]));
    assert_eq!(ids(&now["items"]), std::slice::from_ref(&a));
    {
        let ix = s.index.lock_ok();
        let m = ix.trash[&b].merged.clone().unwrap();
        assert_eq!(m["sets"], json!([[set, 0, f]]));
        assert_eq!(m["entries"], json!([[set, e]]));
        assert_eq!(ix.sets[&set].entries[&e].item.as_deref(), Some(a.as_str()));
    }
    let told = |s: &LibraryServer| -> Vec<Value> {
        s.index
            .lock_ok()
            .changes(0)
            .0
            .iter()
            .filter(|c| c.kind == "set_changed" && c.id == set)
            .map(crate::server::event_json)
            .collect()
    };
    // (The entries an event says changed: `[{"id", "rev"}]`.)
    let changed = |v: &Value| -> Vec<String> {
        v["changed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["id"].as_str().map(str::to_owned))
            .collect()
    };
    let last = told(&s).last().unwrap().clone();
    assert_eq!(
        (&last["what"], changed(&last)),
        (&json!("entries"), vec![e.clone()])
    );

    // Unmerged: its folder and its entry back.
    s.restore_as(&b, Some("unmerge")).unwrap();
    let now = sets(kinds::SETS, json!({ "id": set }));
    assert_eq!(now["entries"][0]["item"], json!(b));
    assert_eq!(now["layout"][f.as_str()], json!([b, e, a]));
    assert_eq!(ids(&now["items"]), [b.clone(), a.clone()]);
    let last = told(&s).last().unwrap().clone();
    assert_eq!(
        (&last["what"], changed(&last)),
        (&json!("entries"), vec![e.clone()])
    );
    drop(s);
}
